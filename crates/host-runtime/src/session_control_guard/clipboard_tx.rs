//! 无头被控端剪贴板变化轮询发送泵与虚拟/普通文件供给协商（`session_control_guard` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    ControlMessage, ports::system::ClipboardPort, tools::VirtualClipboardShelf,
};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_protocol::ClipboardPayload;
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// 无头被控端剪贴板变化轮询发送泵参数包。
pub(crate) struct ClipboardTxArgs {
    pub peer: Arc<IrohPeerTransport>,
    pub webrtc_slot: crate::host_ext_handlers::WebRtcSessionSlot,
    pub file_guard: Arc<nndesk_infrastructure::HostFileAccessGuard>,
    pub virtual_clip_shelf: Arc<VirtualClipboardShelf>,
    pub orchestrator: Arc<nndesk_application::HostSessionOrchestrator>,
    pub session_id: nndesk_domain::SessionId,
    pub allow_file_transfer: bool,
    pub clipboard: Arc<SystemClipboardPort>,
    pub clipboard_sync_enabled: Arc<AtomicBool>,
    /// 出站剪贴板摘要去重代次：远端覆写本机剪贴板后必须作废旧摘要。
    pub clipboard_outbound: nndesk_infrastructure::ClipboardOutboundGuard,
    pub clip_gate: Option<Arc<crate::session_pumps::clip_bulk::ClipGate>>,
    pub cancel: CancellationToken,
}

/// 旧版 `FEAT_REMOTE_FILE_OFFER` 两阶段准备与提交后的单步裁决结果。
enum LegacyOfferStep {
    Offered(
        Vec<nndesk_protocol::OfferedRemoteFile>,
        Option<nndesk_infrastructure::ClipboardOfferRollback>,
    ),
    /// 剪贴板仍持有同一批文件、全部被安全策略过滤，或处于回声/隐私/虚源跳过态；必须跳过文本/图像轮询。
    UnchangedActive,
    Empty,
    RetryLater,
    Cancelled,
}

/// 在当前启用代次内按修订号回滚失败/漂移候选的白名单提交；若代次已取消则放弃回滚，绝不复活旧授权。
fn rollback_file_guard_if_live(
    file_guard: &nndesk_infrastructure::HostFileAccessGuard,
    gate: Option<&Arc<crate::session_pumps::clip_bulk::ClipGate>>,
    epoch: Option<&CancellationToken>,
    rollback: Option<nndesk_infrastructure::ClipboardOfferRollback>,
) {
    let Some(rollback) = rollback else {
        return;
    };
    match (gate, epoch) {
        (Some(gate), Some(token)) => {
            let _ = gate.with_epoch(token, || {
                file_guard.rollback_clipboard_offered_files(rollback)
            });
        }
        _ => {
            let _ = file_guard.rollback_clipboard_offered_files(rollback);
        }
    }
}

/// 复核无头被控端当前剪贴板同步实时状态；文件供给分支额外要求 `allow_file_transfer` 仍开启。
fn host_clipboard_live(
    args: &ClipboardTxArgs,
    epoch: Option<&CancellationToken>,
    require_file_transfer: bool,
) -> bool {
    !args.cancel.is_cancelled()
        && args.clipboard_sync_enabled.load(Ordering::SeqCst)
        && args.orchestrator.owns_clipboard_sync(args.session_id)
        && (!require_file_transfer || args.allow_file_transfer)
        && epoch.is_none_or(|token| !token.is_cancelled())
}

/// 生成 250ms 周期的被控端本地剪贴板增量轮询发送泵：
/// - 对端声明 `FEAT_BIDIR_VIRTUAL_FILE_TREE` 时复用 `collect_virtual_clipboard_tree_offer_since` 下发目录树供给；
/// - 旧对端仅声明 `FEAT_REMOTE_FILE_OFFER` 时走两阶段准备/提交的 `RemoteFilesOffered` 兼容路径并共享 `last_files_seq` 游标。
pub(crate) fn spawn_clipboard_tx_task(args: ClipboardTxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CLIPBOARD_POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        let mut last_polled_seq: Option<u64> = None;
        let mut last_files_cursor = nndesk_infrastructure::ClipboardFilesCursor::default();
        // 出站去重绑定远端覆写代次：`A → B → A` 的第二次 `A` 必须重新发送。
        let mut last_sent: Option<(u64, blake3::Hash)> = None;
        let mut next_offer_id = 1_u64;

        loop {
            tokio::select! {
                _ = args.cancel.cancelled() => break,
                _ = interval.tick() => {
                    if !args.clipboard_sync_enabled.load(Ordering::SeqCst) {
                        continue;
                    }
                    if !args.orchestrator.owns_clipboard_sync(args.session_id) {
                        continue;
                    }
                    let epoch = args.clip_gate.as_ref().and_then(|gate| gate.token());
                    if args.clip_gate.is_some() && epoch.is_none() { continue; }
                    let seq_before = args.clipboard.change_sequence();
                    if seq_before.is_some() && seq_before == last_polled_seq {
                        continue;
                    }
                    if args.allow_file_transfer
                        && let Some(peer_caps) = args.orchestrator.peer_capabilities_ext(args.session_id)
                    {
                        if peer_caps.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE) {
                            let sc = Arc::clone(&args.clipboard);
                            let fg = Arc::clone(&args.file_guard);
                            let shelf = Arc::clone(&args.virtual_clip_shelf);
                            let caps = peer_caps.clone();
                            let gate = args.clip_gate.clone();
                            let offer_epoch = epoch.clone();
                            let cancel_bg = args.cancel.clone();
                            let sync_bg = Arc::clone(&args.clipboard_sync_enabled);
                            let orch_bg = Arc::clone(&args.orchestrator);
                            let sid_bg = args.session_id;
                            let allow_ft_bg = args.allow_file_transfer;
                            let files_cursor = last_files_cursor;
                            let join = tokio::task::spawn_blocking(move || {
                                use crate::session_vclip_bridge::{
                                    VirtualClipboardCollectContext,
                                    collect_virtual_clipboard_tree_offer_since_with_rollback,
                                };
                                let mut cursor = files_cursor;
                                let ctx = VirtualClipboardCollectContext {
                                    clipboard: &sc,
                                    file_guard: &fg,
                                    shelf: &shelf,
                                    peer_caps: &caps,
                                    expected_seq: seq_before,
                                };
                                let can_commit = || {
                                    !cancel_bg.is_cancelled()
                                        && sync_bg.load(Ordering::SeqCst)
                                        && orch_bg.owns_clipboard_sync(sid_bg)
                                        && allow_ft_bg
                                        && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled())
                                };
                                let (outcome, offer_id, rollback) =
                                    collect_virtual_clipboard_tree_offer_since_with_rollback(
                                        &ctx,
                                        &mut cursor,
                                        can_commit,
                                        |commit_op| match (&gate, &offer_epoch) {
                                            (Some(gate), Some(token)) => {
                                                gate.with_epoch(token, commit_op)
                                            }
                                            _ => Some(commit_op()),
                                        },
                                    );
                                (cursor, outcome, offer_id, rollback)
                            })
                            .await;
                            match join {
                                Ok((
                                    cursor,
                                    crate::session_vclip_bridge::VirtualClipboardCollectOutcome::Offer(
                                        offer_msg,
                                    ),
                                    offer_id,
                                    rollback,
                                )) => {
                                    let offer_guard = offer_id
                                        .map(|id| args.virtual_clip_shelf.guard_pending_offer(id));
                                    if !host_clipboard_live(&args, epoch.as_ref(), true) {
                                        if let Some(guard) = offer_guard {
                                            guard.disarm();
                                        }
                                        args.virtual_clip_shelf.clear_and_withdraw();
                                        args.file_guard.clear_clipboard_offered_files();
                                        continue;
                                    }
                                    if args.clipboard.change_sequence() != seq_before {
                                        if let Some(guard) = offer_guard {
                                            guard.revoke();
                                        }
                                        rollback_file_guard_if_live(
                                            &args.file_guard,
                                            args.clip_gate.as_ref(),
                                            epoch.as_ref(),
                                            rollback,
                                        );
                                        continue;
                                    }
                                    if args
                                        .webrtc_slot
                                        .send_control_prefer_p2p(&args.peer, &offer_msg)
                                        .await
                                        .is_err()
                                    {
                                        // 发送失败仅撤销本次候选，避免重试占用 4 槽货架挤出历史有效快照。
                                        if let Some(guard) = offer_guard {
                                            guard.revoke();
                                        }
                                        rollback_file_guard_if_live(
                                            &args.file_guard,
                                            args.clip_gate.as_ref(),
                                            epoch.as_ref(),
                                            rollback,
                                        );
                                        tracing::warn!("发送被控端剪贴板文件供给失败，已撤销候选快照并保留轮询等待下一拍重试");
                                        continue;
                                    }
                                    // 仅在控制帧成功发出且候选仍有效时才晋升至 committed 并提交游标；
                                    // 若在途发送期间被撤回/清空导致 confirm 返回 false，则放弃提交游标并按修订号回滚白名单。
                                    if !offer_guard.is_some_and(|guard| guard.confirm()) {
                                        rollback_file_guard_if_live(
                                            &args.file_guard,
                                            args.clip_gate.as_ref(),
                                            epoch.as_ref(),
                                            rollback,
                                        );
                                        continue;
                                    }
                                    crate::session_vclip_bridge::commit_file_offer_sent(
                                        &mut last_files_cursor,
                                        &mut last_polled_seq,
                                        &mut last_sent,
                                        cursor,
                                        seq_before,
                                    );
                                    continue;
                                }
                                Ok((_, crate::session_vclip_bridge::VirtualClipboardCollectOutcome::RetryLater | crate::session_vclip_bridge::VirtualClipboardCollectOutcome::Cancelled, _, _)) => {
                                    // 瞬时剪贴板锁冲突或代次已取消：不推进两级游标，也不落入文本分支。
                                    continue;
                                }
                                Ok((cursor, crate::session_vclip_bridge::VirtualClipboardCollectOutcome::UnchangedActive, _, _)) => {
                                    if host_clipboard_live(&args, epoch.as_ref(), true)
                                        && args.clipboard.change_sequence() == seq_before
                                    {
                                        last_files_cursor = cursor;
                                    }
                                    continue;
                                }
                                Ok((cursor, crate::session_vclip_bridge::VirtualClipboardCollectOutcome::Empty, _, _)) => {
                                    if !host_clipboard_live(&args, epoch.as_ref(), true)
                                        || args.clipboard.change_sequence() != seq_before
                                    {
                                        continue;
                                    }
                                    last_files_cursor = cursor;
                                }
                                Err(err) => {
                                    tracing::warn!(%err, "无头被控端剪贴板文件目录树采集任务异常退出，跳过本轮");
                                    continue;
                                }
                            }
                        } else if peer_caps.supports(nndesk_protocol::FEAT_REMOTE_FILE_OFFER) {
                            let sc = Arc::clone(&args.clipboard);
                            let fg = Arc::clone(&args.file_guard);
                            let gate = args.clip_gate.clone();
                            let offer_epoch = epoch.clone();
                            let cancel_bg = args.cancel.clone();
                            let sync_bg = Arc::clone(&args.clipboard_sync_enabled);
                            let orch_bg = Arc::clone(&args.orchestrator);
                            let sid_bg = args.session_id;
                            let allow_ft_bg = args.allow_file_transfer;
                            let files_cursor = last_files_cursor;
                            let join = tokio::task::spawn_blocking(move || {
                                use crate::host_net_diag::{
                                    PreparedLegacyClipboardFilesOutcome,
                                    prepare_offered_clipboard_files_since,
                                };
                                let mut cursor = files_cursor;
                                let prepared = prepare_offered_clipboard_files_since(
                                    &sc,
                                    &mut cursor,
                                    Some(&fg),
                                );
                                let live_ok = !cancel_bg.is_cancelled()
                                    && sync_bg.load(Ordering::SeqCst)
                                    && orch_bg.owns_clipboard_sync(sid_bg)
                                    && allow_ft_bg
                                    && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled());
                                if !live_ok {
                                    return (files_cursor, LegacyOfferStep::Cancelled);
                                }
                                if sc.change_sequence() != seq_before {
                                    return (files_cursor, LegacyOfferStep::RetryLater);
                                }
                                match prepared {
                                    PreparedLegacyClipboardFilesOutcome::Prepared(prep) => {
                                        if fg.verify_console_identity().is_err() {
                                            let clear_op = || fg.commit_clipboard_offered_files(&[]);
                                            match (&gate, &offer_epoch) {
                                                (Some(gate), Some(token)) => {
                                                    let _ = gate.with_epoch(token, clear_op);
                                                }
                                                _ => clear_op(),
                                            }
                                            return (files_cursor, LegacyOfferStep::Cancelled);
                                        }
                                        let commit_op = || {
                                            let rollback =
                                                prep.commit_whitelist_with_rollback(Some(&fg));
                                            (prep.into_files(), rollback)
                                        };
                                        let committed = match (&gate, &offer_epoch) {
                                            (Some(gate), Some(token)) => {
                                                gate.with_epoch(token, commit_op)
                                            }
                                            _ => Some(commit_op()),
                                        };
                                        match committed {
                                            Some((files, rollback)) => {
                                                (cursor, LegacyOfferStep::Offered(files, rollback))
                                            }
                                            None => (files_cursor, LegacyOfferStep::Cancelled),
                                        }
                                    }
                                    PreparedLegacyClipboardFilesOutcome::AllFiltered => {
                                        let clear_op = || fg.commit_clipboard_offered_files(&[]);
                                        let cleared = match (&gate, &offer_epoch) {
                                            (Some(gate), Some(token)) => {
                                                gate.with_epoch(token, clear_op)
                                            }
                                            _ => {
                                                clear_op();
                                                Some(())
                                            }
                                        };
                                        match cleared {
                                            Some(()) => (cursor, LegacyOfferStep::UnchangedActive),
                                            None => (files_cursor, LegacyOfferStep::Cancelled),
                                        }
                                    }
                                    PreparedLegacyClipboardFilesOutcome::UnchangedActive => {
                                        (cursor, LegacyOfferStep::UnchangedActive)
                                    }
                                    PreparedLegacyClipboardFilesOutcome::Empty => {
                                        (cursor, LegacyOfferStep::Empty)
                                    }
                                    PreparedLegacyClipboardFilesOutcome::RetryLater => {
                                        (files_cursor, LegacyOfferStep::RetryLater)
                                    }
                                }
                            })
                            .await;
                            match join {
                                Ok((cursor, LegacyOfferStep::Offered(files, rollback))) => {
                                    if !host_clipboard_live(&args, epoch.as_ref(), true) {
                                        args.file_guard.clear_clipboard_offered_files();
                                        continue;
                                    }
                                    if args.clipboard.change_sequence() != seq_before {
                                        rollback_file_guard_if_live(
                                            &args.file_guard,
                                            args.clip_gate.as_ref(),
                                            epoch.as_ref(),
                                            rollback,
                                        );
                                        continue;
                                    }
                                    let offer_id = next_offer_id;
                                    next_offer_id = next_offer_id.saturating_add(1);
                                    if args
                                        .webrtc_slot
                                        .send_control_prefer_p2p(
                                            &args.peer,
                                            &ControlMessage::RemoteFilesOffered { offer_id, files },
                                        )
                                        .await
                                        .is_err()
                                    {
                                        rollback_file_guard_if_live(
                                            &args.file_guard,
                                            args.clip_gate.as_ref(),
                                            epoch.as_ref(),
                                            rollback,
                                        );
                                        tracing::warn!("发送被控端普通文件供给失败，已回滚候选白名单并保留轮询等待下一拍重试");
                                        continue;
                                    }
                                    crate::session_vclip_bridge::commit_file_offer_sent(
                                        &mut last_files_cursor,
                                        &mut last_polled_seq,
                                        &mut last_sent,
                                        cursor,
                                        seq_before,
                                    );
                                    continue;
                                }
                                Ok((_, LegacyOfferStep::RetryLater | LegacyOfferStep::Cancelled)) => {
                                    continue;
                                }
                                Ok((cursor, LegacyOfferStep::UnchangedActive)) => {
                                    if host_clipboard_live(&args, epoch.as_ref(), true)
                                        && args.clipboard.change_sequence() == seq_before
                                    {
                                        last_files_cursor = cursor;
                                    }
                                    continue;
                                }
                                Ok((cursor, LegacyOfferStep::Empty)) => {
                                    if !host_clipboard_live(&args, epoch.as_ref(), true)
                                        || args.clipboard.change_sequence() != seq_before
                                    {
                                        continue;
                                    }
                                    last_files_cursor = cursor;
                                }
                                Err(err) => {
                                    tracing::warn!(%err, "无头被控端旧版剪贴板文件采集任务异常退出，跳过本轮");
                                    continue;
                                }
                            }
                        }
                    }
                    match args.clipboard.read().await {
                        Ok(Some(payload)) => {
                            if !host_clipboard_live(&args, epoch.as_ref(), false)
                                || args.clipboard.change_sequence() != seq_before
                            {
                                continue;
                            }
                            let clear_files = || {
                                args.file_guard.clear_clipboard_offered_files();
                                let _ = args.virtual_clip_shelf.clear_and_withdraw();
                            };
                            if let (Some(gate), Some(token)) = (&args.clip_gate, &epoch) {
                                if gate.with_epoch(token, clear_files).is_none() {
                                    continue;
                                }
                            } else {
                                clear_files();
                            }
                            let mut hasher = blake3::Hasher::new();
                            match &payload {
                                ClipboardPayload::Text(text) => {
                                    hasher.update(b"T:");
                                    hasher.update(text.as_bytes());
                                }
                                ClipboardPayload::ImagePng(png) => {
                                    hasher.update(b"I:");
                                    hasher.update(png);
                                }
                            }
                            let digest = Some(hasher.finalize());
                            if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload)
                            {
                                tracing::warn!(
                                    bytes = nndesk_application::clipboard_payload_len(&payload),
                                    "被控端剪贴板载荷超过单帧预算，本轮跳过同步"
                                );
                                last_polled_seq = seq_before;
                                continue;
                            }
                            if digest.is_some_and(|digest| {
                                args.clipboard_outbound.is_duplicate(last_sent, digest)
                            }) {
                                last_polled_seq = seq_before;
                                continue;
                            }
                            if args.webrtc_slot
                                .send_control_prefer_p2p(&args.peer, &ControlMessage::ClipboardUpdate(payload))
                                .await
                                .is_err()
                            {
                                tracing::warn!("发送被控端剪贴板更新失败，保留轮询等待下一拍重试");
                                continue;
                            }
                            if let Some(digest) = digest {
                                last_sent = Some((args.clipboard_outbound.generation(), digest));
                            }
                            last_polled_seq = seq_before;
                        }
                        Ok(None) => {
                            if !host_clipboard_live(&args, epoch.as_ref(), false)
                                || args.clipboard.change_sequence() != seq_before
                            {
                                continue;
                            }
                            last_polled_seq = seq_before;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    })
}
