//! 单应用剪贴板粘贴前抢同步与后台轮询子模块。
//! @author kongweiguang

use super::send_clipboard_control;
use nndesk_application::{
    ControlMessage,
    ports::{system::ClipboardPayload, transport::PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_protocol::{FEAT_BIDIR_VIRTUAL_FILE_TREE, PeerCapabilitiesExtInfo};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 执行单应用粘贴前抢同步：异步读取后持发送仲裁锁复核序列号与 `last_offered_file_seq`，
/// 避免读取期间并发完成的文件供给被同序列混合文本撤回对端挂载。
pub(super) async fn paste_sync_with_clipboard(
    clipboard: &Arc<nndesk_infrastructure::SystemClipboardPort>,
    transport: &Arc<dyn PeerTransport>,
    last_offered_file_seq: &AtomicU64,
    clipboard_send_arbiter: &tokio::sync::Mutex<()>,
    cancel: &CancellationToken,
) {
    use nndesk_infrastructure::platform::clipboard_privacy::PRE_PASTE_SYNC_BUDGET;

    let seq_before_read = clipboard.change_sequence();
    let offered_file_seq = last_offered_file_seq.load(Ordering::Acquire);
    if crate::host_net_diag::should_skip_pre_paste_for_offered_files(
        seq_before_read,
        offered_file_seq,
    ) {
        return;
    }
    let deadline = tokio::time::Instant::now() + PRE_PASTE_SYNC_BUDGET;
    if seq_before_read.is_none() {
        let sc_bg = Arc::clone(clipboard);
        let has_active_files = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            result = tokio::time::timeout_at(
                deadline,
                tokio::task::spawn_blocking(move || sc_bg.has_active_local_files_for_pre_paste()),
            ) => result.map_or(true, |joined| joined.unwrap_or(true)),
        };
        if has_active_files {
            return;
        }
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return;
    }
    // 不传历史游标：本会话可能因非剪贴板归属被宿主丢弃，粘贴时必须重新读取并重发。
    let read = clipboard.sync_before_paste(None, remaining);
    let payload = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        result = read => result.ok().flatten(),
    };
    let Some(payload) = payload else {
        return;
    };
    if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload) {
        tracing::warn!(
            bytes = nndesk_application::clipboard_payload_len(&payload),
            "单应用粘贴前剪贴板载荷超过单帧预算，本轮不同步"
        );
        return;
    }
    let _send_guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        result = tokio::time::timeout_at(deadline, clipboard_send_arbiter.lock()) => match result {
            Ok(guard) => guard,
            Err(_) => {
                tracing::warn!("单应用粘贴前剪贴板同步等待发送仲裁超时，本轮按键继续转发");
                return;
            }
        },
    };
    let current_seq = clipboard.change_sequence();
    let current_offered_file_seq = last_offered_file_seq.load(Ordering::Acquire);
    if current_seq != seq_before_read
        || crate::host_net_diag::should_skip_pre_paste_for_offered_files(
            current_seq,
            current_offered_file_seq,
        )
    {
        return;
    }
    let message = ControlMessage::ClipboardUpdate(payload);
    let sent = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        result = tokio::time::timeout_at(
            deadline,
            super::super::send_control(transport, &message),
        ) => result,
    };
    match sent {
        Ok(Ok(())) => {
            if let Some(seq) = current_seq
                && current_offered_file_seq != 0
                && current_offered_file_seq != seq
            {
                let _ = last_offered_file_seq.compare_exchange(
                    current_offered_file_seq,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "单应用粘贴前剪贴板同步发送失败，本轮按键继续转发");
        }
        Err(_) => tracing::warn!("单应用粘贴前剪贴板同步超时，本轮按键继续转发"),
    }
}

/// 单应用剪贴板轮询任务启动参数，收敛依赖字段以避免长参数列表。
pub(super) struct ClipboardPollArgs {
    pub(super) clipboard: Arc<nndesk_infrastructure::SystemClipboardPort>,
    pub(super) transport: Arc<dyn PeerTransport>,
    pub(super) shelf: Arc<VirtualClipboardShelf>,
    pub(super) features: Arc<AtomicU64>,
    pub(super) last_offered_file_seq: Arc<AtomicU64>,
    pub(super) clipboard_send_arbiter: Arc<tokio::sync::Mutex<()>>,
    pub(super) outbound: nndesk_infrastructure::ClipboardOutboundGuard,
    pub(super) cancel: CancellationToken,
}

/// 文件读取或发送失败只停用本轮剪贴板同步，绝不取消共享 RemoteApp 会话；用户切回可重建启用周期。
pub(super) fn spawn_poll(args: ClipboardPollArgs) -> JoinHandle<()> {
    let ClipboardPollArgs {
        clipboard,
        transport,
        shelf,
        features,
        last_offered_file_seq,
        clipboard_send_arbiter,
        outbound,
        cancel,
    } = args;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        // 文件游标与轮询序列号按会话独立：防止共享端口互相吞文件（含无序列号平台），并阻断混合格式同序列文本覆写货架。
        let mut files_cursor = nndesk_infrastructure::ClipboardFilesCursor::default();
        let mut last_polled_seq: Option<u64> = None;
        let mut last_sent: Option<(u64, blake3::Hash)> = None;
        loop {
            tokio::select! { biased; _ = cancel.cancelled() => break, _ = interval.tick() => {} }
            if features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0 {
                let clipboard_bg = clipboard.clone();
                let shelf_bg = shelf.clone();
                let cancelled = cancel.clone();
                let features_bg = features.clone();
                let bits = features.load(Ordering::Acquire);
                let seq_before = clipboard.change_sequence();
                let prev_cursor = files_cursor;
                let result = tokio::task::spawn_blocking(move || {
                    use crate::host_net_diag::{
                        ClipboardPostReadGate, evaluate_clipboard_slow_read_gate,
                    };
                    let mut cursor = prev_cursor;
                    let paths = match clipboard_bg.poll_changed_files_state_since(&mut cursor) {
                        Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(paths))
                            if !paths.is_empty() =>
                        {
                            paths
                        }
                        Ok(nndesk_infrastructure::ClipboardFilesPoll::UnchangedActive) => {
                            let live_ok = !cancelled.is_cancelled()
                                && features_bg.load(Ordering::Acquire)
                                    & FEAT_BIDIR_VIRTUAL_FILE_TREE
                                    != 0;
                            return if evaluate_clipboard_slow_read_gate(
                                live_ok,
                                seq_before,
                                clipboard_bg.change_sequence(),
                            ) == ClipboardPostReadGate::Proceed
                            {
                                StandaloneFilePollStep::UnchangedActive(cursor)
                            } else {
                                StandaloneFilePollStep::Skip
                            };
                        }
                        Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(_))
                        | Ok(nndesk_infrastructure::ClipboardFilesPoll::Absent) => {
                            let live_ok = !cancelled.is_cancelled()
                                && features_bg.load(Ordering::Acquire)
                                    & FEAT_BIDIR_VIRTUAL_FILE_TREE
                                    != 0;
                            return if evaluate_clipboard_slow_read_gate(
                                live_ok,
                                seq_before,
                                clipboard_bg.change_sequence(),
                            ) == ClipboardPostReadGate::Proceed
                            {
                                StandaloneFilePollStep::Absent(cursor)
                            } else {
                                StandaloneFilePollStep::Skip
                            };
                        }
                        Err(error) => {
                            tracing::warn!(%error, "读取单应用剪贴板文件失败，等待下一拍重试");
                            return StandaloneFilePollStep::Skip;
                        }
                    };
                    // 锁外枚举目录树；复核取消令牌、对端能力位与序列号通过后再提交货架。
                    let prepared = shelf_bg.prepare_offer_paths(&paths);
                    let live_ok = !cancelled.is_cancelled()
                        && features_bg.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0;
                    if evaluate_clipboard_slow_read_gate(
                        live_ok,
                        seq_before,
                        clipboard_bg.change_sequence(),
                    ) != ClipboardPostReadGate::Proceed
                    {
                        return StandaloneFilePollStep::Skip;
                    }
                    let snapshot = shelf_bg.commit_prepared_offer(prepared);
                    let offer_id = snapshot.offer_id;
                    match snapshot.to_control_message_for_peer(
                        &PeerCapabilitiesExtInfo {
                            feature_bits: bits,
                            ..Default::default()
                        },
                        false,
                    ) {
                        Some(msg) => StandaloneFilePollStep::Offer(cursor, offer_id, msg),
                        None => {
                            shelf_bg.revoke_offer(offer_id);
                            shelf_bg.clear_and_withdraw();
                            StandaloneFilePollStep::UnchangedActive(cursor)
                        }
                    }
                })
                .await;
                match result {
                    Ok(StandaloneFilePollStep::Skip) => continue,
                    Ok(StandaloneFilePollStep::Offer(cursor, offer_id, message)) => {
                        let offer_guard = shelf.guard_pending_offer(offer_id);
                        let _send_guard = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                offer_guard.revoke();
                                break;
                            }
                            guard = clipboard_send_arbiter.lock() => guard,
                        };
                        if cancel.is_cancelled()
                            || features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE == 0
                        {
                            offer_guard.disarm();
                            shelf.clear_and_withdraw();
                            last_offered_file_seq.store(0, Ordering::Release);
                            continue;
                        }
                        if clipboard.change_sequence() != seq_before {
                            offer_guard.revoke();
                            continue;
                        }
                        // 仅在真正发送成功且候选仍未被撤回时才确认货架快照、提交文件游标、同序列防重放游标并重置旧文本/图像去重缓存。
                        if !send_clipboard_control(&transport, &message, &cancel).await {
                            offer_guard.revoke();
                            continue;
                        }
                        if !offer_guard.confirm() {
                            continue;
                        }
                        files_cursor = cursor;
                        last_polled_seq = seq_before;
                        last_offered_file_seq.store(
                            seq_before.filter(|&seq| seq != 0).unwrap_or(0),
                            Ordering::Release,
                        );
                        last_sent = None;
                        continue;
                    }
                    Ok(StandaloneFilePollStep::UnchangedActive(cursor)) => {
                        if !cancel.is_cancelled()
                            && features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0
                            && clipboard.change_sequence() == seq_before
                        {
                            files_cursor = cursor;
                        }
                        continue;
                    }
                    Ok(StandaloneFilePollStep::Absent(cursor)) => {
                        if cancel.is_cancelled()
                            || features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE == 0
                            || clipboard.change_sequence() != seq_before
                        {
                            continue;
                        }
                        files_cursor = cursor;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "单应用剪贴板文件读取任务异常退出，跳过本轮");
                        continue;
                    }
                }
            }
            let text_seq_before = clipboard.change_sequence();
            if crate::host_net_diag::should_skip_poll_for_same_seq(text_seq_before, last_polled_seq)
            {
                continue;
            }
            match clipboard.poll_changed().await {
                Ok(Some(payload)) => {
                    if cancel.is_cancelled() || clipboard.change_sequence() != text_seq_before {
                        continue;
                    }
                    shelf.clear_and_withdraw();
                    last_offered_file_seq.store(0, Ordering::Release);
                    if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload) {
                        tracing::warn!(
                            bytes = nndesk_application::clipboard_payload_len(&payload),
                            "单应用剪贴板载荷超过单帧预算，本轮跳过同步"
                        );
                        if text_seq_before.is_some_and(|seq| seq != 0) {
                            last_polled_seq = text_seq_before;
                        }
                        continue;
                    }
                    let digest = fast_payload_hash(&payload);
                    if outbound.is_duplicate(last_sent, digest) {
                        if text_seq_before.is_some_and(|seq| seq != 0) {
                            last_polled_seq = text_seq_before;
                        }
                        continue;
                    }
                    if !send_clipboard_control(
                        &transport,
                        &ControlMessage::ClipboardUpdate(payload),
                        &cancel,
                    )
                    .await
                    {
                        continue;
                    }
                    last_sent = Some((outbound.generation(), digest));
                    if text_seq_before.is_some_and(|seq| seq != 0) {
                        last_polled_seq = text_seq_before;
                    }
                }
                Ok(None) => {
                    if cancel.is_cancelled() || clipboard.change_sequence() != text_seq_before {
                        continue;
                    }
                    if let Some(seq) = text_seq_before.filter(|&seq| seq != 0) {
                        last_polled_seq = Some(seq);
                        let offered = last_offered_file_seq.load(Ordering::Acquire);
                        if offered != 0 && offered != seq {
                            let _ = last_offered_file_seq.compare_exchange(
                                offered,
                                0,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "读取单应用剪贴板失败"),
            }
        }
    })
}

/// 单应用剪贴板文件轮询单步裁决，显式区分仍活跃跳过与真正无文件回落文本通道。
pub(super) enum StandaloneFilePollStep {
    Offer(
        nndesk_infrastructure::ClipboardFilesCursor,
        u64,
        ControlMessage,
    ),
    UnchangedActive(nndesk_infrastructure::ClipboardFilesCursor),
    Absent(nndesk_infrastructure::ClipboardFilesCursor),
    Skip,
}

/// 计算剪贴板载荷快速原始字节摘要，与 Desktop 轮询保持同一去重口径。
pub(super) fn fast_payload_hash(payload: &ClipboardPayload) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    match payload {
        ClipboardPayload::Text(text) => {
            hasher.update(b"T:");
            hasher.update(text.as_bytes());
        }
        ClipboardPayload::ImagePng(png) => {
            hasher.update(b"I:");
            hasher.update(png);
        }
    }
    hasher.finalize()
}
