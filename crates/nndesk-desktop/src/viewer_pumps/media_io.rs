//! 主控端 Plane 1 音频/遥测数据报接收泵与本机剪贴板出站轮询子模块。
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage,
    ports::{media::AudioFrame, system::ClipboardPort},
    tools::VirtualClipboardShelf,
};
use nndesk_protocol::DatagramPacket;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{
    shared_peer::now_unix_us,
    viewer_clock_sync::{ClockSyncFilter, EncodeTimingTracker},
    viewer_session::LiveViewerSession,
};

/// 启动 Plane 1 Opus 音频播放与 `TelemetryPong` 时钟同步接收任务。
pub(super) fn spawn_viewer_datagram_rx(
    transport: Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    session: Arc<LiveViewerSession>,
    clock_sync: Arc<ClockSyncFilter>,
    encode_timing: Arc<EncodeTimingTracker>,
    generation: nndesk_domain::SessionGeneration,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    let audio_frame_tx = if session.enable_audio_playback {
        let (tx, frame_tx) = super::ViewerAudioCommand::spawn_worker_split(
            session.selected_local_audio_output_device(),
            Arc::clone(&session.aec_reference_tap),
        );
        let frame_tx = frame_tx.with_generation(generation.0);
        *session
            .audio_cmd_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(tx);
        Some(frame_tx)
    } else {
        None
    };

    tokio::spawn(async move {
        let mut last_audio_drop_report = 0u64;
        loop {
            let pkt = tokio::select! {
                _ = cancel.cancelled() => break,
                res = transport.recv_datagram() => match res {
                    Ok(Some(pkt)) => pkt,
                    Ok(None) => break,
                    Err(AppError::Protocol(_)) => {
                        // 只有单包线缆/协议解码失败可跳过；传输终态必须交给会话重连逻辑。
                        continue;
                    }
                    Err(_) => break,
                }
            };
            match pkt {
                DatagramPacket::OpusAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } => {
                    let volume = session.audio_volume();
                    if !session.audio_enabled.load(Ordering::Relaxed) || volume <= f32::EPSILON {
                        continue;
                    }
                    if let Some(frame_tx) = &audio_frame_tx {
                        // 独立可丢弃音频帧队列：满时丢弃最旧陈旧帧保留最新帧并显式计数，不阻塞控制命令。
                        let _ = frame_tx.try_send_frame(
                            AudioFrame {
                                seq,
                                timestamp_us,
                                sample_rate: nndesk_media::STREAM_AUDIO_SAMPLE_RATE,
                                channels,
                                frame_ms,
                                payload,
                            },
                            volume,
                        );
                        let dropped_now = frame_tx.dropped_frames();
                        if dropped_now != last_audio_drop_report {
                            last_audio_drop_report = dropped_now;
                            tracing::debug!(
                                dropped_audio_frames = dropped_now,
                                "主控端音频帧队列满载，已丢弃最旧陈旧帧以保留最新音频"
                            );
                        }
                    }
                }
                DatagramPacket::TelemetryPong {
                    client_ts_us,
                    host_rx_us,
                    host_encode_us,
                    ..
                } => {
                    clock_sync.record_pong(client_ts_us, host_rx_us, now_unix_us());
                    encode_timing.on_telemetry_pong(host_encode_us);
                }
                _ => {}
            }
        }
    })
}

/// 启动主控端本地剪贴板轮询任务（支持双向虚拟文件树供给与快速原始字节去重）。
pub(super) fn spawn_viewer_clipboard_poll(
    transport: Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    session: Arc<LiveViewerSession>,
    clipboard: Arc<dyn ClipboardPort>,
    local_clip_shelf: Arc<VirtualClipboardShelf>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    // 新连接启动时清空旧连接可能残留的文件供给序列号，避免误拦新会话首轮粘贴前抢同步。
    session.last_offered_file_seq.store(0, Ordering::Release);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_polled_seq: Option<u64> = None;
        let mut last_files_cursor = nndesk_infrastructure::ClipboardFilesCursor::default();
        // 出站去重必须绑定远端覆写代次：否则本地重新复制回原内容会被当成“已发送”永久静默。
        let mut last_sent: Option<(u64, blake3::Hash)> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if !session.clipboard_sync.load(Ordering::Acquire)
                        || session.closed_by_user.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    let seq_before = clipboard.change_sequence();
                    if seq_before.is_some() && seq_before == last_polled_seq {
                        continue;
                    }
                    if let Some(sys_clip) = session.system_clipboard()
                        && let Some(remote_ext) = session.orchestrator.remote_capabilities_ext()
                        && remote_ext.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE)
                    {
                        let sc = Arc::clone(&sys_clip);
                        let sh = Arc::clone(&local_clip_shelf);
                        let cancelled = cancel.clone();
                        let sess_bg = Arc::clone(&session);
                        let ext_for_msg = remote_ext.clone();
                        let sys_seq_before = sys_clip.change_sequence();
                        // 文件游标按会话独立：Desktop 与 RemoteApp 并发轮询同一剪贴板端口时不得互相吞掉文件复制（含无序列号平台）。
                        let prev_cursor = last_files_cursor;
                        let offer = tokio::task::spawn_blocking(move || {
                            use crate::host_net_diag::{
                                ClipboardPostReadGate, evaluate_clipboard_slow_read_gate,
                            };
                            let mut cursor = prev_cursor;
                            let paths = match sc.poll_changed_files_state_since(&mut cursor) {
                                Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(paths))
                                    if !paths.is_empty() =>
                                {
                                    paths
                                }
                                Ok(nndesk_infrastructure::ClipboardFilesPoll::UnchangedActive) => {
                                    let live_ok = !cancelled.is_cancelled()
                                        && sess_bg.clipboard_sync.load(Ordering::Acquire)
                                        && !sess_bg.closed_by_user.load(Ordering::Acquire);
                                    return if evaluate_clipboard_slow_read_gate(
                                        live_ok,
                                        sys_seq_before,
                                        sc.change_sequence(),
                                    ) == ClipboardPostReadGate::Proceed
                                    {
                                        ViewerFilePollStep::UnchangedActive(cursor)
                                    } else {
                                        ViewerFilePollStep::Skip
                                    };
                                }
                                Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(_))
                                | Ok(nndesk_infrastructure::ClipboardFilesPoll::Absent) => {
                                    let live_ok = !cancelled.is_cancelled()
                                        && sess_bg.clipboard_sync.load(Ordering::Acquire)
                                        && !sess_bg.closed_by_user.load(Ordering::Acquire);
                                    return if evaluate_clipboard_slow_read_gate(
                                        live_ok,
                                        sys_seq_before,
                                        sc.change_sequence(),
                                    ) == ClipboardPostReadGate::Proceed
                                    {
                                        ViewerFilePollStep::Absent(cursor)
                                    } else {
                                        ViewerFilePollStep::Skip
                                    };
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "读取主控端剪贴板文件失败，等待下一轮重试");
                                    return ViewerFilePollStep::Skip;
                                }
                            };
                            // 锁外准备目录树快照；复核实时状态与序列号通过后再提交货架，防止旧代次污染。
                            let prepared = sh.prepare_offer_paths(&paths);
                            let live_ok = !cancelled.is_cancelled()
                                && sess_bg.clipboard_sync.load(Ordering::Acquire)
                                && !sess_bg.closed_by_user.load(Ordering::Acquire);
                            if evaluate_clipboard_slow_read_gate(
                                live_ok,
                                sys_seq_before,
                                sc.change_sequence(),
                            ) != ClipboardPostReadGate::Proceed
                            {
                                return ViewerFilePollStep::Skip;
                            }
                            let snapshot = sh.commit_prepared_offer(prepared);
                            let offer_id = snapshot.offer_id;
                            match snapshot.to_control_message_for_peer(&ext_for_msg, false) {
                                Some(msg) => ViewerFilePollStep::Offer(cursor, offer_id, msg),
                                None => {
                                    sh.revoke_offer(offer_id);
                                    sh.clear_and_withdraw();
                                    ViewerFilePollStep::UnchangedActive(cursor)
                                }
                            }
                        })
                        .await;
                        let step = match offer {
                            Ok(step) => step,
                            Err(error) => {
                                tracing::warn!(%error, "主控端剪贴板文件目录树读取任务异常退出，跳过本轮");
                                continue;
                            }
                        };
                        match step {
                            ViewerFilePollStep::Skip => continue,
                            ViewerFilePollStep::UnchangedActive(cursor) => {
                                if !cancel.is_cancelled()
                                    && session.clipboard_sync.load(Ordering::Acquire)
                                    && !session.closed_by_user.load(Ordering::Acquire)
                                    && sys_clip.change_sequence() == sys_seq_before
                                    && clipboard.change_sequence() == seq_before
                                {
                                    last_files_cursor = cursor;
                                }
                                continue;
                            }
                            ViewerFilePollStep::Absent(cursor) => {
                                if cancel.is_cancelled()
                                    || !session.clipboard_sync.load(Ordering::Acquire)
                                    || session.closed_by_user.load(Ordering::Acquire)
                                    || sys_clip.change_sequence() != sys_seq_before
                                    || clipboard.change_sequence() != seq_before
                                {
                                    continue;
                                }
                                last_files_cursor = cursor;
                            }
                            ViewerFilePollStep::Offer(cursor, offer_id, offer_msg) => {
                                let offer_guard = local_clip_shelf.guard_pending_offer(offer_id);
                                let _send_guard = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => {
                                        offer_guard.revoke();
                                        break;
                                    }
                                    guard = session.clipboard_send_arbiter.lock() => guard,
                                };
                                if cancel.is_cancelled()
                                    || !session.clipboard_sync.load(Ordering::Acquire)
                                    || session.closed_by_user.load(Ordering::Acquire)
                                {
                                    offer_guard.disarm();
                                    local_clip_shelf.clear_and_withdraw();
                                    session.last_offered_file_seq.store(0, Ordering::Release);
                                    continue;
                                }
                                if sys_clip.change_sequence() != sys_seq_before
                                    || clipboard.change_sequence() != seq_before
                                {
                                    // 仅候选失效：精确撤销本批候选快照，保留货架中仍在拉流的历史快照。
                                    offer_guard.revoke();
                                    continue;
                                }
                                tracing::debug!("主控端检测到本地剪贴板文件，正在下发 ClipboardVirtualFilesOffer");
                                match send_clipboard_control(&transport, &cancel, "clipboard_offer", &offer_msg).await {
                                    nndesk_application::ClipboardDelivery::Sent => {
                                        // 仅在真正发送成功且候选仍未被撤回时才确认货架快照、提交文件游标与作废旧文本/图像出站去重缓存，失败或撤回保留旧游标等待重试。
                                        if !offer_guard.confirm() {
                                            continue;
                                        }
                                        last_files_cursor = cursor;
                                        last_sent = None;
                                        last_polled_seq = seq_before;
                                        if let Some(seq) = seq_before {
                                            session.last_synced_clipboard_seq.store(seq, Ordering::Release);
                                        }
                                        session.last_offered_file_seq.store(
                                            sys_seq_before
                                                .or(seq_before)
                                                .filter(|&seq| seq != 0)
                                                .unwrap_or(0),
                                            Ordering::Release,
                                        );
                                        continue;
                                    }
                                    nndesk_application::ClipboardDelivery::Failed => {
                                        offer_guard.revoke();
                                        continue;
                                    }
                                    nndesk_application::ClipboardDelivery::Cancelled => {
                                        offer_guard.revoke();
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    match clipboard.read().await {
                        Ok(Some(payload)) => {
                            if cancel.is_cancelled()
                                || !session.clipboard_sync.load(Ordering::Acquire)
                                || session.closed_by_user.load(Ordering::Acquire)
                                || clipboard.change_sequence() != seq_before
                            {
                                continue;
                            }
                            local_clip_shelf.clear_and_withdraw();
                            session.last_offered_file_seq.store(0, Ordering::Release);
                            if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload) {
                                // 超限载荷必须在入队前拦截：让异步组帧失败会把整条轮询链路打死。
                                tracing::warn!(
                                    bytes = nndesk_application::clipboard_payload_len(&payload),
                                    "主控端剪贴板载荷超过单帧预算，本轮跳过同步"
                                );
                                last_polled_seq = seq_before;
                                continue;
                            }
                            let digest = fast_clipboard_payload_hash(&payload);
                            if session.clipboard_outbound.is_duplicate(last_sent, digest) {
                                last_polled_seq = seq_before;
                                if let Some(seq) = seq_before {
                                    session.last_synced_clipboard_seq.store(seq, Ordering::Release);
                                }
                                continue;
                            }
                            match send_clipboard_control(
                                &transport,
                                &cancel,
                                "clipboard_update",
                                &ControlMessage::ClipboardUpdate(payload),
                            )
                            .await
                            {
                                nndesk_application::ClipboardDelivery::Sent => {
                                    last_sent = Some((session.clipboard_outbound.generation(), digest));
                                    last_polled_seq = seq_before;
                                    if let Some(seq) = seq_before {
                                        session.last_synced_clipboard_seq.store(seq, Ordering::Release);
                                    }
                                }
                                nndesk_application::ClipboardDelivery::Failed => {}
                                nndesk_application::ClipboardDelivery::Cancelled => break,
                            }
                        }
                        Ok(None) => {
                            if cancel.is_cancelled()
                                || !session.clipboard_sync.load(Ordering::Acquire)
                                || session.closed_by_user.load(Ordering::Acquire)
                                || clipboard.change_sequence() != seq_before
                            {
                                continue;
                            }
                            last_polled_seq = seq_before;
                            if let Some(seq) = seq_before {
                                session.last_synced_clipboard_seq.store(seq, Ordering::Release);
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "读取主控端剪贴板失败，等待下一轮重试");
                        }
                    }
                }
            }
        }
    })
}

/// 主控端剪贴板文件轮询单步裁决，显式区分仍活跃跳过与真正无文件回落文本通道。
enum ViewerFilePollStep {
    Offer(
        nndesk_infrastructure::ClipboardFilesCursor,
        u64,
        ControlMessage,
    ),
    UnchangedActive(nndesk_infrastructure::ClipboardFilesCursor),
    Absent(nndesk_infrastructure::ClipboardFilesCursor),
    Skip,
}

/// 计算剪贴板载荷的快速原始字节 `blake3` 哈希（不触发二次 PNG 解码，配合 `ClipboardPort::poll_changed` 零冗余去重）。
fn fast_clipboard_payload_hash(
    payload: &nndesk_application::ports::system::ClipboardPayload,
) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    match payload {
        nndesk_application::ports::system::ClipboardPayload::Text(text) => {
            hasher.update(b"T:");
            hasher.update(text.as_bytes());
        }
        nndesk_application::ports::system::ClipboardPayload::ImagePng(png) => {
            hasher.update(b"I:");
            hasher.update(png);
        }
    }
    hasher.finalize()
}

/// 投递一帧剪贴板控制消息并结构化记录可恢复失败：只有会话取消才允许停止轮询任务。
async fn send_clipboard_control(
    transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    cancel: &CancellationToken,
    action: &'static str,
    message: &ControlMessage,
) -> nndesk_application::ClipboardDelivery {
    let (outcome, error) =
        nndesk_application::deliver_clipboard_control(transport.as_ref(), cancel, message).await;
    if let Some(error) = error {
        tracing::warn!(%error, action, "剪贴板控制帧投递失败，保留轮询等待下一拍重试");
    }
    outcome
}
