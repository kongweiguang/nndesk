//! 桌面内嵌被控端 Plane 1 Datagram 接收泵、250ms 双向剪贴板轮询泵与静止感知 ABR 循环（`host_pumps` 辅助子模块）。
//!
//! @author kongweiguang

#[path = "host_pumps_audio.rs"]
mod audio;

pub(crate) use audio::spawn_audio_tx_task;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::Receiver;
use nndesk_application::{
    AppError, ControlMessage, HostSessionOrchestrator, InputUipiBlockTracker,
    SessionTopologySyncState, SystemControlKind,
    ports::{
        media::{AudioFrame, AudioPlayer, DisplayInfo, EncodedFrame, EncoderConfig, InputInjector},
        system::ClipboardPort,
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, SessionId, TransportPathKind};
use nndesk_media::{
    CaptureFactory, HostMediaRunner, STREAM_AUDIO_SAMPLE_RATE,
    capture::is_display_resolution_drifted,
};
use nndesk_protocol::DatagramPacket;
use nndesk_protocol::DisplayDescriptor;
use nndesk_transport::{
    AbrAdjustmentReason, AbrController, CongestionLevel, IrohPeerTransport, RelayCapPolicy,
};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::super::{
    PendingRecoveryNegotiation,
    host_cursor::{CursorPublisher, CursorTransport},
};
use crate::{host_ext_handlers::WebRtcSessionSlot, shared_peer::now_unix_us};

/// 启动会话唯一的光标 FIFO 消费者，生产者只有预留槽位成功才提交状态回执。
pub(crate) fn spawn_cursor_publisher(
    peer: Arc<IrohPeerTransport>,
    slot: WebRtcSessionSlot,
    cancel: CancellationToken,
) -> (CursorPublisher, JoinHandle<()>) {
    let transport: CursorTransport = Arc::new(move |message| {
        let peer = Arc::clone(&peer);
        let slot = slot.clone();
        Box::pin(async move { slot.send_control_prefer_p2p(&peer, &message).await.is_ok() })
    });
    CursorPublisher::spawn(transport, 64, cancel)
}

/// Plane 1（及 WebRTC `nndesk-media`）Datagram 接收泵装配参数包。
pub(crate) struct DatagramRxArgs {
    pub peer_dgram: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub webrtc_dgram_rx: mpsc::Receiver<DatagramPacket>,
    pub injector_dgram: Arc<Mutex<Box<dyn InputInjector>>>,
    pub runner_dgram: Arc<Mutex<Option<HostMediaRunner>>>,
    pub mic_enabled_dgram: Arc<AtomicBool>,
    pub intercom_enabled_dgram: Arc<AtomicBool>,
    pub mic_player_dgram: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub input_uipi_blocked: Arc<InputUipiBlockTracker>,
    pub granted_mode: AccessMode,
    pub cancel_dgram: CancellationToken,
}

/// 主屏 Plane 2 视频桥接核心循环；独立为泛型发送闭包以便确定性验证热切换与断连恢复竞态。
///
/// 设计约束与取舍：
/// - 通道返回 `Disconnected` 时绝不 `break` 退出整条会话生命周期唯一的桥接线程；
/// - 立即重新读取槽位代次：代次已推进则零休眠 `continue` 抢接新运行器帧流，
///   代次未变则短休眠 10ms 后重查取消令牌与槽位，给恢复监控任务留出重建安装窗口；
/// - 仅在 `video_bridge_cancel` 取消或底层发送端明确返回错误时退出。
fn run_primary_video_bridge_loop<F>(
    encoded_slot_bridge: Arc<Mutex<(Receiver<EncodedFrame>, u64)>>,
    video_bridge_cancel: CancellationToken,
    mut send_frame: F,
) where
    F: FnMut(EncodedFrame, u64) -> Result<(), AppError>,
{
    while !video_bridge_cancel.is_cancelled() {
        let (rx, runner_generation) = encoded_slot_bridge
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(frame) => {
                // `recv_timeout` 等待期间可能已取消，送出前立即复查避免发出旧流尾帧。
                if video_bridge_cancel.is_cancelled() {
                    break;
                }
                // recv_timeout 等待时可能已切换运行器。只在锁内核对来源，发送回调不得占用槽位锁。
                let current = encoded_slot_bridge
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if current.1 != runner_generation || !current.0.same_channel(&rx) {
                    continue;
                }
                drop(current);
                if video_bridge_cancel.is_cancelled() {
                    break;
                }
                if let Err(err) = send_frame(frame, runner_generation) {
                    debug!("被控端发送视频帧结束：{err}");
                    break;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                let current_gen = encoded_slot_bridge
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .1;
                if current_gen != runner_generation {
                    continue;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// 生成桌面被控端主屏 Plane 2 零拷贝视频入队泵；光标由共享邮箱泵独立驱动。
pub(crate) fn spawn_primary_video_bridge(
    peer: &Arc<IrohPeerTransport>,
    subordinate_runners: &super::SubordinateDisplayMap,
    encoded_rx_slot: &Arc<Mutex<(Receiver<EncodedFrame>, u64)>>,
    session_cancel: &CancellationToken,
    tasks: &mut Vec<JoinHandle<()>>,
) {
    let video_bridge_cancel = session_cancel.clone();
    let encoded_slot_bridge = Arc::clone(encoded_rx_slot);
    let peer_video = Arc::clone(peer);
    let seq_video = subordinate_runners.clone();
    tasks.push(tokio::task::spawn_blocking(move || {
        run_primary_video_bridge_loop(
            encoded_slot_bridge,
            video_bridge_cancel,
            |frame, runner_generation| {
                seq_video.send_sequenced_video_frame_owned(
                    &peer_video,
                    frame.header,
                    frame.payload,
                    runner_generation,
                )
            },
        );
    }));
}

/// 生成单会话 Plane 1 Datagram 接收泵（回传真实 `host_encode_us`，兼容 WebRTC `nndesk-media` 升级后入站包）。
pub(crate) fn spawn_datagram_rx_task(mut args: DatagramRxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = args.cancel_dgram.cancelled() => break,
                maybe_p2p = args.webrtc_dgram_rx.recv() => match maybe_p2p {
                    Some(pkt) => pkt,
                    None => match args.peer_dgram.recv_datagram().await {
                        Ok(Some(pkt)) => pkt,
                        Ok(None) | Err(_) => break,
                    },
                },
                received = args.peer_dgram.recv_datagram() => match received {
                    Ok(Some(pkt)) => pkt,
                    Ok(None) | Err(_) => break,
                }
            };
            match pkt {
                DatagramPacket::MouseMove {
                    display_id,
                    x_norm,
                    y_norm,
                    ..
                } if args.granted_mode == AccessMode::FullControl => {
                    let (attempt_seq, res) = {
                        let mut inj = args
                            .injector_dgram
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        let attempt_seq = args.input_uipi_blocked.begin_attempt();
                        let res = inj.inject_mouse_move(display_id, x_norm, y_norm);
                        let _ = inj.take_last_input_dispatched();
                        (attempt_seq, res)
                    };
                    sync_uipi_blocked_edge(
                        &args.peer_dgram,
                        &args.webrtc_slot,
                        &args.input_uipi_blocked,
                        attempt_seq,
                        res,
                    );
                }
                DatagramPacket::MouseRelative { dx, dy, .. }
                    if args.granted_mode == AccessMode::FullControl =>
                {
                    let (attempt_seq, res) = {
                        let mut inj = args
                            .injector_dgram
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        let attempt_seq = args.input_uipi_blocked.begin_attempt();
                        let res = inj.inject_mouse_relative(dx, dy);
                        let _ = inj.take_last_input_dispatched();
                        (attempt_seq, res)
                    };
                    sync_uipi_blocked_edge(
                        &args.peer_dgram,
                        &args.webrtc_slot,
                        &args.input_uipi_blocked,
                        attempt_seq,
                        res,
                    );
                }
                DatagramPacket::MicAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } if args.granted_mode == AccessMode::FullControl
                    && (args.mic_enabled_dgram.load(Ordering::Relaxed)
                        || args.intercom_enabled_dgram.load(Ordering::Relaxed)) =>
                {
                    let frame = AudioFrame {
                        seq,
                        timestamp_us,
                        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                        channels,
                        frame_ms,
                        payload,
                    };
                    let mut guard = args
                        .mic_player_dgram
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if let Some(player) = guard.as_mut() {
                        let _ = player.play(&frame);
                    }
                }
                DatagramPacket::TelemetryPing { seq, client_ts_us } => {
                    let host_encode_us = args
                        .runner_dgram
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .map_or(0, |r| r.stats().last_encode_time_us);
                    let pong = DatagramPacket::TelemetryPong {
                        seq,
                        client_ts_us,
                        host_rx_us: now_unix_us(),
                        host_encode_us,
                    };
                    let _ = args
                        .webrtc_slot
                        .send_datagram_prefer_p2p(&args.peer_dgram, &pong)
                        .await;
                }
                _ => {}
            }
        }
    })
}

/// 非阻塞保序上报被控端高频指针输入命中的 UIPI 提权拦截上升沿：
/// 鼠标移动/相对位移的 `Ok(())` 绝不清除阻断态，避免光标滑过普通像素或 `Skip` 造成顶缘横幅闪烁。
fn sync_uipi_blocked_edge(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    uipi_blocked: &InputUipiBlockTracker,
    attempt_seq: u64,
    result: Result<(), AppError>,
) {
    if let Err(AppError::PermissionDenied(reason)) = result
        && uipi_blocked.record_blocked(attempt_seq)
    {
        let _ = webrtc_slot.try_enqueue_or_p2p(
            peer,
            ControlMessage::SystemControlAck {
                action: SystemControlKind::InputElevationRequired,
                accepted: false,
                detail: Some(reason),
            },
        );
    }
}

/// 被控端剪贴板变化轮询发送泵参数包。
pub(crate) struct ClipboardTxArgs {
    pub clipboard: Arc<dyn ClipboardPort>,
    pub system_clipboard: Option<Arc<nndesk_infrastructure::SystemClipboardPort>>,
    pub file_guard: Arc<nndesk_infrastructure::HostFileAccessGuard>,
    pub local_clip_shelf: Arc<nndesk_application::tools::VirtualClipboardShelf>,
    pub orchestrator: Arc<nndesk_application::HostSessionOrchestrator>,
    pub session_id: nndesk_domain::SessionId,
    pub allow_file_transfer: Arc<AtomicBool>,
    pub peer_clip: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub clip_enabled: Arc<AtomicBool>,
    pub clip_gate: Option<Arc<crate::host_pumps::clip_bulk::ClipGate>>,
    /// 出站剪贴板摘要去重代次：远端覆写本机剪贴板后必须作废旧摘要。
    pub clipboard_outbound: nndesk_infrastructure::ClipboardOutboundGuard,
    pub cancel_clip: CancellationToken,
}

/// 两阶段剪贴板文件准备与短提交后的单步结果。
enum HostFileOfferStep {
    Offer {
        offer_id: u64,
        message: ControlMessage,
        rollback: Option<nndesk_infrastructure::ClipboardOfferRollback>,
    },
    Legacy {
        files: Vec<nndesk_protocol::OfferedRemoteFile>,
        rollback: Option<nndesk_infrastructure::ClipboardOfferRollback>,
    },
    /// 当前文件批次仍活跃、全部被安全策略过滤，或处于回声/隐私/虚源跳过态；必须跳过文本/图像轮询。
    UnchangedActive,
    Empty,
    Skip,
}

/// 在当前启用代次内按修订号回滚失败/漂移候选的白名单提交；若代次已取消则放弃回滚，绝不复活旧授权。
fn rollback_file_guard_if_live(
    file_guard: &nndesk_infrastructure::HostFileAccessGuard,
    gate: Option<&Arc<crate::host_pumps::clip_bulk::ClipGate>>,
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

/// 复核桌面内嵌被控端当前剪贴板同步实时状态；文件供给分支额外要求 `allow_file_transfer` 仍开启。
fn desktop_host_clipboard_live(
    args: &ClipboardTxArgs,
    epoch: Option<&CancellationToken>,
    require_file_transfer: bool,
) -> bool {
    !args.cancel_clip.is_cancelled()
        && args.clip_enabled.load(Ordering::Acquire)
        && args.orchestrator.owns_clipboard_sync(args.session_id)
        && (!require_file_transfer || args.allow_file_transfer.load(Ordering::Acquire))
        && epoch.is_none_or(|token| !token.is_cancelled())
}

/// 生成 250ms 被控端剪贴板变化轮询发送泵：
/// 对支持 `FEAT_BIDIR_VIRTUAL_FILE_TREE` 的对端走两阶段准备/短提交下发 `ClipboardVirtualFilesOffer`，
/// 对旧端走两阶段 `RemoteFilesOffered` 并共享 `last_files_seq` 候选游标与 `last_sent` 去重重置语义。
pub(crate) fn spawn_clipboard_tx_task(args: ClipboardTxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_polled_seq: Option<u64> = None;
        let mut last_files_cursor = nndesk_infrastructure::ClipboardFilesCursor::default();
        // 出站去重绑定远端覆写代次：远端写入本机剪贴板后，本地重新复制回原内容必须重发。
        let mut last_sent: Option<(u64, blake3::Hash)> = None;
        let mut next_offer_id = 1_u64;
        loop {
            tokio::select! {
                _ = args.cancel_clip.cancelled() => break,
                _ = interval.tick() => {
                    if !args.clip_enabled.load(Ordering::Acquire) {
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
                    if let Some(ref sys_clip) = args.system_clipboard
                        && args.allow_file_transfer.load(Ordering::Acquire)
                        && let Some(peer_ext) = args.orchestrator.peer_capabilities_ext(args.session_id)
                    {
                        let sys_seq_before = sys_clip.change_sequence();
                        if peer_ext.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE) {
                            let sc = Arc::clone(sys_clip);
                            let fg = Arc::clone(&args.file_guard);
                            let sh = Arc::clone(&args.local_clip_shelf);
                            let ext = peer_ext.clone();
                            let gate = args.clip_gate.clone();
                            let offer_epoch = epoch.clone();
                            let cancel_bg = args.cancel_clip.clone();
                            let sync_bg = Arc::clone(&args.clip_enabled);
                            let orch_bg = Arc::clone(&args.orchestrator);
                            let sid_bg = args.session_id;
                            let allow_ft_bg = Arc::clone(&args.allow_file_transfer);
                            let files_cursor = last_files_cursor;
                            let join = tokio::task::spawn_blocking(move || {
                                use crate::host_net_diag::{
                                    ClipboardPostReadGate, evaluate_clipboard_slow_read_gate,
                                };
                                let mut cursor = files_cursor;
                                let raw = match sc.poll_changed_files_state_since(&mut cursor) {
                                    Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(paths))
                                        if !paths.is_empty() =>
                                    {
                                        paths
                                    }
                                    Ok(nndesk_infrastructure::ClipboardFilesPoll::UnchangedActive) => {
                                        let live_ok = !cancel_bg.is_cancelled()
                                            && sync_bg.load(Ordering::Acquire)
                                            && orch_bg.owns_clipboard_sync(sid_bg)
                                            && allow_ft_bg.load(Ordering::Acquire)
                                            && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled());
                                        return if evaluate_clipboard_slow_read_gate(
                                            live_ok,
                                            sys_seq_before,
                                            sc.change_sequence(),
                                        ) == ClipboardPostReadGate::Proceed
                                        {
                                            (cursor, HostFileOfferStep::UnchangedActive)
                                        } else {
                                            (files_cursor, HostFileOfferStep::Skip)
                                        };
                                    }
                                    Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(_))
                                    | Ok(nndesk_infrastructure::ClipboardFilesPoll::Absent) => {
                                        let live_ok = !cancel_bg.is_cancelled()
                                            && sync_bg.load(Ordering::Acquire)
                                            && orch_bg.owns_clipboard_sync(sid_bg)
                                            && allow_ft_bg.load(Ordering::Acquire)
                                            && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled());
                                        return if evaluate_clipboard_slow_read_gate(
                                            live_ok,
                                            sys_seq_before,
                                            sc.change_sequence(),
                                        ) == ClipboardPostReadGate::Proceed
                                        {
                                            (cursor, HostFileOfferStep::Empty)
                                        } else {
                                            (files_cursor, HostFileOfferStep::Skip)
                                        };
                                    }
                                    Err(err) => {
                                        tracing::warn!(%err, "桌面被控端读取剪贴板文件失败，等待下一拍重试");
                                        return (files_cursor, HostFileOfferStep::Skip);
                                    }
                                };
                                // 慢速规范化、敏感黑名单过滤与 1.5s 目录树枚举全部在 `ClipGate` 锁外完成。
                                let prepared_paths = fg.prepare_clipboard_offered_files(&raw);
                                let prepared_offer = (!prepared_paths.is_empty())
                                    .then(|| sh.prepare_offer_paths(&prepared_paths));
                                let live_ok = !cancel_bg.is_cancelled()
                                    && sync_bg.load(Ordering::Acquire)
                                    && orch_bg.owns_clipboard_sync(sid_bg)
                                    && allow_ft_bg.load(Ordering::Acquire)
                                    && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled());
                                if evaluate_clipboard_slow_read_gate(
                                    live_ok,
                                    sys_seq_before,
                                    sc.change_sequence(),
                                ) != ClipboardPostReadGate::Proceed
                                {
                                    return (files_cursor, HostFileOfferStep::Skip);
                                }
                                if fg.verify_console_identity().is_err() {
                                    let clear_op = || fg.commit_clipboard_offered_files(&[]);
                                    match (&gate, &offer_epoch) {
                                        (Some(gate), Some(token)) => {
                                            let _ = gate.with_epoch(token, clear_op);
                                        }
                                        _ => clear_op(),
                                    }
                                    return (files_cursor, HostFileOfferStep::Skip);
                                }
                                let commit_op = || {
                                    if prepared_paths.is_empty() {
                                        fg.commit_clipboard_offered_files(&[]);
                                        sh.clear_and_withdraw();
                                        return HostFileOfferStep::UnchangedActive;
                                    }
                                    let rollback = fg
                                        .commit_clipboard_offered_files_with_rollback(
                                            &prepared_paths,
                                        );
                                    let Some(prep) = prepared_offer else {
                                        if let Some(rollback) = rollback {
                                            fg.rollback_clipboard_offered_files(rollback);
                                        }
                                        sh.clear_and_withdraw();
                                        return HostFileOfferStep::UnchangedActive;
                                    };
                                    let snapshot = sh.commit_prepared_offer(prep);
                                    let offer_id = snapshot.offer_id;
                                    match snapshot.to_control_message_for_peer(&ext, true) {
                                        Some(message) => HostFileOfferStep::Offer {
                                            offer_id,
                                            message,
                                            rollback,
                                        },
                                        None => {
                                            sh.revoke_offer(offer_id);
                                            if let Some(rollback) = rollback {
                                                fg.rollback_clipboard_offered_files(rollback);
                                            }
                                            sh.clear_and_withdraw();
                                            HostFileOfferStep::UnchangedActive
                                        }
                                    }
                                };
                                match (&gate, &offer_epoch) {
                                    (Some(gate), Some(token)) => match gate.with_epoch(token, commit_op) {
                                        Some(step) => (cursor, step),
                                        None => (files_cursor, HostFileOfferStep::Skip),
                                    },
                                    _ => (cursor, commit_op()),
                                }
                            })
                            .await;
                            let (cursor, step) = match join {
                                Ok(pair) => pair,
                                Err(err) => {
                                    tracing::warn!(%err, "桌面被控端剪贴板文件目录树采集任务异常退出，跳过本轮");
                                    continue;
                                }
                            };
                            match step {
                                HostFileOfferStep::Skip => continue,
                                HostFileOfferStep::Offer {
                                    offer_id,
                                    message: msg,
                                    rollback,
                                } => {
                                    let offer_guard =
                                        args.local_clip_shelf.guard_pending_offer(offer_id);
                                    if !desktop_host_clipboard_live(&args, epoch.as_ref(), true) {
                                        offer_guard.disarm();
                                        args.local_clip_shelf.clear_and_withdraw();
                                        args.file_guard.clear_clipboard_offered_files();
                                        continue;
                                    }
                                    if args.clipboard.change_sequence() != seq_before
                                        || sys_clip.change_sequence() != sys_seq_before
                                    {
                                        // 仅候选失效：精确撤销本批候选快照并回滚白名单，保留历史有效 A。
                                        offer_guard.revoke();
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
                                        .send_control_prefer_p2p(&args.peer_clip, &msg)
                                        .await
                                        .is_err()
                                    {
                                        // 发送失败撤销本批候选，避免重试占位挤出 4 槽货架中的历史有效快照。
                                        offer_guard.revoke();
                                        rollback_file_guard_if_live(
                                            &args.file_guard,
                                            args.clip_gate.as_ref(),
                                            epoch.as_ref(),
                                            rollback,
                                        );
                                        tracing::warn!("发送剪贴板文件供给失败，已撤销候选快照并保留轮询等待下一拍重试");
                                        continue;
                                    }
                                    // 已向对端发送文件供给：仅在确认货架快照成功时提交文件游标并作废旧文本/图像出站去重缓存；
                                    // 若在途发送期间被撤回/清空导致 confirm 返回 false，则放弃提交游标并按修订号回滚白名单。
                                    if !offer_guard.confirm() {
                                        rollback_file_guard_if_live(
                                            &args.file_guard,
                                            args.clip_gate.as_ref(),
                                            epoch.as_ref(),
                                            rollback,
                                        );
                                        continue;
                                    }
                                    crate::host_net_diag::commit_file_offer_sent(
                                        &mut last_files_cursor,
                                        &mut last_polled_seq,
                                        &mut last_sent,
                                        cursor,
                                        seq_before,
                                    );
                                    continue;
                                }
                                HostFileOfferStep::UnchangedActive => {
                                    if desktop_host_clipboard_live(&args, epoch.as_ref(), true)
                                        && args.clipboard.change_sequence() == seq_before
                                        && sys_clip.change_sequence() == sys_seq_before
                                    {
                                        last_files_cursor = cursor;
                                    }
                                    continue;
                                }
                                HostFileOfferStep::Empty => {
                                    if !desktop_host_clipboard_live(&args, epoch.as_ref(), true)
                                        || args.clipboard.change_sequence() != seq_before
                                        || sys_clip.change_sequence() != sys_seq_before
                                    {
                                        continue;
                                    }
                                    last_files_cursor = cursor;
                                }
                                HostFileOfferStep::Legacy { .. } => {}
                            }
                        } else if peer_ext.supports(nndesk_protocol::FEAT_REMOTE_FILE_OFFER) {
                            let sc = Arc::clone(sys_clip);
                            let fg = Arc::clone(&args.file_guard);
                            let gate = args.clip_gate.clone();
                            let offer_epoch = epoch.clone();
                            let cancel_bg = args.cancel_clip.clone();
                            let sync_bg = Arc::clone(&args.clip_enabled);
                            let orch_bg = Arc::clone(&args.orchestrator);
                            let sid_bg = args.session_id;
                            let allow_ft_bg = Arc::clone(&args.allow_file_transfer);
                            let files_cursor = last_files_cursor;
                            let join = tokio::task::spawn_blocking(move || {
                                use crate::host_net_diag::{
                                    ClipboardPostReadGate, PreparedLegacyClipboardFilesOutcome,
                                    evaluate_clipboard_slow_read_gate,
                                    prepare_offered_clipboard_files_since,
                                };
                                let mut cursor = files_cursor;
                                let prepared = prepare_offered_clipboard_files_since(
                                    &sc,
                                    &mut cursor,
                                    Some(&fg),
                                );
                                let live_ok = !cancel_bg.is_cancelled()
                                    && sync_bg.load(Ordering::Acquire)
                                    && orch_bg.owns_clipboard_sync(sid_bg)
                                    && allow_ft_bg.load(Ordering::Acquire)
                                    && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled());
                                if evaluate_clipboard_slow_read_gate(
                                    live_ok,
                                    sys_seq_before,
                                    sc.change_sequence(),
                                ) != ClipboardPostReadGate::Proceed
                                {
                                    return (files_cursor, HostFileOfferStep::Skip);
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
                                            return (files_cursor, HostFileOfferStep::Skip);
                                        }
                                        let commit_op = || {
                                            let rollback =
                                                prep.commit_whitelist_with_rollback(Some(&fg));
                                            HostFileOfferStep::Legacy {
                                                files: prep.into_files(),
                                                rollback,
                                            }
                                        };
                                        match (&gate, &offer_epoch) {
                                            (Some(gate), Some(token)) => {
                                                match gate.with_epoch(token, commit_op) {
                                                    Some(step) => (cursor, step),
                                                    None => (files_cursor, HostFileOfferStep::Skip),
                                                }
                                            }
                                            _ => (cursor, commit_op()),
                                        }
                                    }
                                    PreparedLegacyClipboardFilesOutcome::AllFiltered => {
                                        let clear_op = || fg.commit_clipboard_offered_files(&[]);
                                        match (&gate, &offer_epoch) {
                                            (Some(gate), Some(token)) => {
                                                match gate.with_epoch(token, clear_op) {
                                                    Some(()) => (
                                                        cursor,
                                                        HostFileOfferStep::UnchangedActive,
                                                    ),
                                                    None => (files_cursor, HostFileOfferStep::Skip),
                                                }
                                            }
                                            _ => {
                                                clear_op();
                                                (cursor, HostFileOfferStep::UnchangedActive)
                                            }
                                        }
                                    }
                                    PreparedLegacyClipboardFilesOutcome::UnchangedActive => {
                                        (cursor, HostFileOfferStep::UnchangedActive)
                                    }
                                    PreparedLegacyClipboardFilesOutcome::Empty => {
                                        (cursor, HostFileOfferStep::Empty)
                                    }
                                    PreparedLegacyClipboardFilesOutcome::RetryLater => {
                                        (files_cursor, HostFileOfferStep::Skip)
                                    }
                                }
                            })
                            .await;
                            let (cursor, step) = match join {
                                Ok(pair) => pair,
                                Err(err) => {
                                    tracing::warn!(%err, "桌面被控端旧版剪贴板文件采集任务异常退出，跳过本轮");
                                    continue;
                                }
                            };
                            match step {
                                HostFileOfferStep::Skip => continue,
                                HostFileOfferStep::Legacy { files, rollback } => {
                                    if !desktop_host_clipboard_live(&args, epoch.as_ref(), true) {
                                        args.file_guard.clear_clipboard_offered_files();
                                        continue;
                                    }
                                    if args.clipboard.change_sequence() != seq_before
                                        || sys_clip.change_sequence() != sys_seq_before
                                    {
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
                                            &args.peer_clip,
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
                                        tracing::warn!("发送普通文件供给失败，已回滚候选白名单并保留轮询等待下一拍重试");
                                        continue;
                                    }
                                    crate::host_net_diag::commit_file_offer_sent(
                                        &mut last_files_cursor,
                                        &mut last_polled_seq,
                                        &mut last_sent,
                                        cursor,
                                        seq_before,
                                    );
                                    continue;
                                }
                                HostFileOfferStep::UnchangedActive => {
                                    if desktop_host_clipboard_live(&args, epoch.as_ref(), true)
                                        && args.clipboard.change_sequence() == seq_before
                                        && sys_clip.change_sequence() == sys_seq_before
                                    {
                                        last_files_cursor = cursor;
                                    }
                                    continue;
                                }
                                HostFileOfferStep::Empty => {
                                    if !desktop_host_clipboard_live(&args, epoch.as_ref(), true)
                                        || args.clipboard.change_sequence() != seq_before
                                        || sys_clip.change_sequence() != sys_seq_before
                                    {
                                        continue;
                                    }
                                    last_files_cursor = cursor;
                                }
                                HostFileOfferStep::Offer { .. } => {}
                            }
                        }
                    }
                    match args.clipboard.read().await {
                        Ok(Some(payload)) => {
                            if !desktop_host_clipboard_live(&args, epoch.as_ref(), false)
                                || args.clipboard.change_sequence() != seq_before
                            {
                                continue;
                            }
                            let clear_files = || {
                                args.file_guard.clear_clipboard_offered_files();
                                args.local_clip_shelf.clear_and_withdraw();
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
                                nndesk_application::ports::system::ClipboardPayload::Text(text) => {
                                    hasher.update(b"T:");
                                    hasher.update(text.as_bytes());
                                }
                                nndesk_application::ports::system::ClipboardPayload::ImagePng(
                                    png,
                                ) => {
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
                            if digest.is_some_and(|digest| args.clipboard_outbound.is_duplicate(last_sent, digest)) {
                                last_polled_seq = seq_before;
                                continue;
                            }
                            if args.webrtc_slot
                                .send_control_prefer_p2p(&args.peer_clip, &ControlMessage::ClipboardUpdate(payload))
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
                            if !desktop_host_clipboard_live(&args, epoch.as_ref(), false)
                                || args.clipboard.change_sequence() != seq_before
                            {
                                continue;
                            }
                            last_polled_seq = seq_before;
                        }
                        Err(_) => {
                            debug!("读取被控端剪贴板失败，等待下一轮重试");
                        }
                    }
                }
            }
        }
    })
}

/// 生成 250ms 静止感知 ABR 自适应码率调节循环。
///
/// 设计约束：启动瞬间及每次码率决策落地后，同步调用 `IrohPeerTransport::set_video_target_bitrate_kbps`，
/// 使传输层发送槽位按真实目标码率动态放宽大体积 4K IDR 传输预算，避免低码率链路下 IDR 被过早判定超时而重置。
/// 将协议层 `DisplayDescriptor` 还原为注入器所需的 `DisplayInfo` 快照，供多会话同步输入边界。
fn descriptors_to_display_infos(descriptors: &[DisplayDescriptor]) -> Vec<DisplayInfo> {
    descriptors
        .iter()
        .map(|d| DisplayInfo {
            id: d.id,
            name: d.name.clone(),
            model_name: d.model_name.clone(),
            width: d.width,
            height: d.height,
            refresh_hz: d.refresh_hz,
            x: d.x,
            y: d.y,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual,
            scale_percent: d.scale_percent,
            dpi_scale_percent: d.dpi_scale_percent,
        })
        .collect()
}

/// 同一目标连续下发切屏命令的上限；达到上限后仍以实际采集 ID 为准，不再刷无效重试。
pub(super) const MAX_DISPLAY_SWITCH_RETRIES: u8 = 8;

/// 切屏待办的单步决策，将“已确认”“可重发”和“停止无效重试”显式分开。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DisplaySwitchAction {
    Send,
    Confirmed,
    Exhausted,
}

/// 优先确认实际采集 ID；只有尚未达到目标且重试未耗尽时才允许继续下发命令。
pub(super) const fn display_switch_action(
    active_display_id: u16,
    target_display_id: u16,
    retries: u8,
) -> DisplaySwitchAction {
    if active_display_id == target_display_id {
        DisplaySwitchAction::Confirmed
    } else if retries >= MAX_DISPLAY_SWITCH_RETRIES {
        DisplaySwitchAction::Exhausted
    } else {
        DisplaySwitchAction::Send
    }
}

/// 收敛切屏决策：确认只清待办而不补满预算，真实帧纠偏可继续使用剩余额度；耗尽状态保持锁存。
pub(super) fn settle_display_switch(
    action: DisplaySwitchAction,
    pending_display_switch: &mut Option<u16>,
    _display_switch_retries: &mut u8,
) {
    if action != DisplaySwitchAction::Send {
        *pending_display_switch = None;
    }
}

/// 将 pending 切屏状态绑定到当前 runner 实例；新实例获得独立重试预算，同实例耗尽不会被重置。
/// runner 缺失时只清除待办，保留实例身份和耗尽锁存，避免同一实例短暂离开后重新获得预算。
pub(super) fn sync_runner_switch_state(
    last_runner_instance_id: &mut Option<u64>,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
    current_runner: Option<(u64, u16)>,
    desired_display_id: Option<u16>,
) {
    match current_runner {
        Some((instance_id, active_display_id)) if *last_runner_instance_id != Some(instance_id) => {
            *last_runner_instance_id = Some(instance_id);
            *display_switch_retries = 0;
            *pending_display_switch =
                desired_display_id.filter(|target| *target != active_display_id);
        }
        Some((_, active_display_id)) => {
            if *display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                && let Some(target) = desired_display_id
                && (active_display_id != target || pending_display_switch.is_some())
            {
                *pending_display_switch = Some(target);
            }
        }
        None => {
            *pending_display_switch = None;
        }
    }
}

/// 读取权威主屏 ID：有 runner 时只信采集线程确认值；fallback 惰性求值，仅无 runner 时读取编排器。
pub(super) fn effective_primary_display_id(
    runner: &Mutex<Option<HostMediaRunner>>,
    fallback: impl FnOnce() -> Option<u16>,
) -> u16 {
    runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or_else(
            || fallback().unwrap_or(0),
            HostMediaRunner::active_display_id,
        )
}

/// 运行期按设备名透明恢复产生合法重编号后，在 ABR 发纠偏切屏前完成拓扑、注入器、编排器、光标路由与观看端协商对账的参数包。
pub(crate) struct RuntimeDisplayRecoveryReconcileArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a HostSessionOrchestrator,
    pub(crate) session_id: SessionId,
    pub(crate) media_runner: &'a Mutex<Option<HostMediaRunner>>,
    pub(crate) streams: &'a super::SubordinateDisplayMap,
    pub(crate) webrtc_slot: &'a WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<IrohPeerTransport>,
    pub(crate) sync_state: &'a mut SessionTopologySyncState,
    pub(crate) injector: &'a Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) allow_live_enumerate: bool,
    pub(crate) cancel: &'a CancellationToken,
    pub(crate) pending_recovery_negotiation: &'a mut Option<PendingRecoveryNegotiation>,
}

/// 校验显示拓扑中是否已包含与恢复事件设备名及新显示 ID 同时匹配的条目。
fn topology_matches_recovered_device(
    displays: &[DisplayDescriptor],
    recovered_display_id: u16,
    device_name: &str,
) -> bool {
    let expected = device_name.trim();
    if expected.is_empty() {
        return false;
    }
    displays
        .iter()
        .any(|d| d.id == recovered_display_id && d.name.trim().eq_ignore_ascii_case(expected))
}

/// 在短锁内按匹配代次清空待对账恢复事件，防止误删并发新到达的下一代恢复事件；
/// 返回 `true` 表示确实消费了 `expected_generation`。
fn clear_recovery_event_if_generation(
    media_runner: &Mutex<Option<HostMediaRunner>>,
    expected_generation: u64,
) -> bool {
    let guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
    guard.as_ref().is_some_and(|runner| {
        runner.clear_runtime_display_recovery_if_generation(expected_generation)
    })
}

/// 在异步枚举、拓扑发送或副屏退订返回后复核运行器仍持有同一恢复代次与恢复目标 ID，
/// 避免迟到的旧协程误确认或误清后来推进的新恢复代次。
fn runner_matches_recovery_event(
    media_runner: &Mutex<Option<HostMediaRunner>>,
    event: &nndesk_media::pipeline::RuntimeDisplayRecoveryEvent,
) -> bool {
    let guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
    let Some(runner) = guard.as_ref() else {
        return false;
    };
    let (live_event, live_gen, live_active_id) = runner.snapshot_runtime_display_recovery();
    runner.instance_id() == event.runner_instance_id
        && live_gen == event.recovery_generation
        && live_active_id == event.recovered_display_id
        && live_event
            .as_ref()
            .is_some_and(|e| e.recovery_generation == event.recovery_generation)
}

/// 在 `sync_runner_switch_state` 之前消费待对账的运行期按设备名恢复重编号事件，
/// 并在发送失败时于后续 ABR tick 自动重试 `NegotiateStream`。
///
/// 设计约束：
/// - 快速路径仅短锁 peek，无事件且无待重试协商时不争用 `runner_op_lock`；
/// - 持锁后以 `snapshot_runtime_display_recovery` 单锁一致读取 `(event, recovery_generation, active_display_id)`：
///   先判定实例一致性，再在 `live_active_display_id != event.recovered_display_id` 时用
///   `accepts_previous_display_id` 区分发布进行中（保留）与过期（清理），以兼容 `0 → 1 → 0` 回弹；
/// - 必须在 `confirm_runtime_display_recovery` 前刷新、校验并记录匹配设备身份的最新拓扑代际、
///   同步注入器并完成同槽位副屏退订；
/// - 任何 `.await` 返回后必须复核 `runner_matches_recovery_event`，并只在最后一次 `.await` 之后
///   以 `confirm_runtime_display_recovery` 与 `clear_recovery_event_if_generation` 无 await 原子收口，
///   才允许更新光标路由与发送 `NegotiateStream`；
/// - 不持有任何 `std::sync::MutexGuard` 跨越 `.await`。
pub(crate) async fn run_locked_runtime_display_recovery_reconcile(
    args: RuntimeDisplayRecoveryReconcileArgs<'_>,
    last_active_display: &mut Option<u16>,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
) -> bool {
    let has_event = args
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(HostMediaRunner::peek_runtime_display_recovery)
        .is_some();
    if !has_event && args.pending_recovery_negotiation.is_none() {
        return false;
    }
    let _runner_guard = args.runner_op_lock.lock().await;
    let (event, runner_info) = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(runner) => {
                let (event, live_recovery_gen, live_active_display_id) =
                    runner.snapshot_runtime_display_recovery();
                let runner_info = (
                    runner.instance_id(),
                    live_active_display_id,
                    runner.capture_backend_label().unwrap_or(""),
                    live_recovery_gen,
                );
                (event, Some(runner_info))
            }
            None => (None, None),
        }
    };
    let Some(event) = event else {
        if let Some(mut pending) = args.pending_recovery_negotiation.clone() {
            let Some((live_instance_id, live_active_display_id, _, live_gen)) = runner_info else {
                *args.pending_recovery_negotiation = None;
                return false;
            };
            if (live_instance_id, live_gen, live_active_display_id)
                != (
                    pending.runner_instance_id,
                    pending.recovery_generation,
                    pending.display_id,
                )
            {
                *args.pending_recovery_negotiation = None;
                return false;
            }
            match args.orchestrator.validated_runtime_recovery_negotiation(
                args.session_id,
                pending.display_id,
                &pending.device_name,
                pending.explicit_selection_revision,
                pending.validated_topology_gen,
            ) {
                nndesk_application::RuntimeRecoveryNegotiationOutcome::Ready {
                    topology_generation,
                    negotiation,
                } => {
                    let msg = ControlMessage::NegotiateStream(negotiation);
                    match args
                        .webrtc_slot
                        .send_control_prefer_p2p(args.peer, &msg)
                        .await
                    {
                        Ok(()) => {
                            *args.pending_recovery_negotiation = None;
                        }
                        Err(err) => {
                            pending.validated_topology_gen = topology_generation;
                            *args.pending_recovery_negotiation = Some(pending.clone());
                            tracing::warn!(
                                session_id = %args.session_id,
                                runner_instance_id = pending.runner_instance_id,
                                display_id = pending.display_id,
                                device_name = %pending.device_name,
                                recovery_generation = pending.recovery_generation,
                                topology_generation,
                                error = %err,
                                "桌面被控端重试发送运行期显示恢复协商失败，保留待重试状态"
                            );
                        }
                    }
                }
                nndesk_application::RuntimeRecoveryNegotiationOutcome::DeferTopologyMismatch => {
                    tracing::warn!(
                        session_id = %args.session_id,
                        runner_instance_id = pending.runner_instance_id,
                        display_id = pending.display_id,
                        device_name = %pending.device_name,
                        recovery_generation = pending.recovery_generation,
                        "桌面被控端待重试恢复协商的目标显示 ID 当前绑定了其他设备身份，暂缓发送并保留待重试状态"
                    );
                }
                nndesk_application::RuntimeRecoveryNegotiationOutcome::Superseded => {
                    *args.pending_recovery_negotiation = None;
                }
            }
        }
        return false;
    };
    let Some((runner_instance_id, live_active_display_id, backend_label, _live_recovery_gen)) =
        runner_info
    else {
        return false;
    };
    if runner_instance_id != event.runner_instance_id {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            event_instance_id = event.runner_instance_id,
            live_instance_id = runner_instance_id,
            event_recovered_id = event.recovered_display_id,
            live_active_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            "桌面被控端跳过过期的运行期显示恢复重编号事件（运行器实例已切换）"
        );
        return false;
    }
    if live_active_display_id != event.recovered_display_id {
        if event.accepts_previous_display_id(live_active_display_id) {
            debug!(
                session_id = %args.session_id,
                runner_instance_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?event.prior_display_ids,
                live_active_display_id,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "桌面被控端运行期显示恢复事件发布进行中（活跃显示 ID 仍处于前驱集合），保留事件等待下一拍对账"
            );
            return false;
        }
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            event_instance_id = event.runner_instance_id,
            live_instance_id = runner_instance_id,
            event_recovered_id = event.recovered_display_id,
            live_active_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            "桌面被控端跳过过期的运行期显示恢复重编号事件"
        );
        return false;
    }
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        return false;
    };
    if baseline.has_pending_explicit_selection {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            previous_display_id = event.previous_display_id,
            prior_display_ids = ?event.prior_display_ids,
            recovered_display_id = event.recovered_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            explicit_selection_revision = baseline.explicit_selection_revision,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "桌面被控端运行期显示恢复重编号事件已被更新显式切屏取代，保留当前目标"
        );
        return false;
    }
    let exhausted_fallback_target = pending_display_switch.filter(|&id| {
        *display_switch_retries >= MAX_DISPLAY_SWITCH_RETRIES && id == baseline.active_display_id
    });
    if !event.accepts_previous_display_id(baseline.active_display_id)
        && exhausted_fallback_target.is_none()
    {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            previous_display_id = event.previous_display_id,
            prior_display_ids = ?event.prior_display_ids,
            recovered_display_id = event.recovered_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            explicit_selection_revision = baseline.explicit_selection_revision,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "桌面被控端运行期显示恢复重编号事件已被更新显式切屏取代，保留当前目标"
        );
        return false;
    }
    let mut expected_prior_ids = event.prior_display_ids.clone();
    if let Some(exhausted_id) = exhausted_fallback_target
        && !expected_prior_ids.contains(&exhausted_id)
    {
        expected_prior_ids.push(exhausted_id);
    }
    let expected_explicit_rev = baseline.explicit_selection_revision;
    if args.cancel.is_cancelled() {
        return false;
    }
    // 在 confirm_runtime_display_recovery 之前刷新、校验并记录匹配设备身份的拓扑代际，
    // 确保重新计算出的 NegotiateStream、注入器映射与原子提交引用同一拓扑快照。
    let has_enumerator =
        args.orchestrator.display_enumerator().is_some() || args.allow_live_enumerate;
    let validated_topology_gen: u64;
    if has_enumerator {
        let (base_gen, _) = args.orchestrator.displays_with_generation();
        let refreshed = if let Some(enumerate) = args.orchestrator.display_enumerator() {
            tokio::task::spawn_blocking(move || enumerate())
                .await
                .unwrap_or_default()
        } else {
            tokio::task::spawn_blocking(|| CaptureFactory::enumerate_displays().unwrap_or_default())
                .await
                .unwrap_or_default()
        };
        if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, &event) {
            return false;
        }
        let descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
        if descriptors.is_empty()
            || !topology_matches_recovered_device(
                &descriptors,
                event.recovered_display_id,
                &event.device_name,
            )
        {
            let (latest_gen, latest_cached) = args.orchestrator.displays_with_generation();
            if !topology_matches_recovered_device(
                &latest_cached,
                event.recovered_display_id,
                &event.device_name,
            ) {
                tracing::warn!(
                    session_id = %args.session_id,
                    recovered_display_id = event.recovered_display_id,
                    device_name = %event.device_name,
                    recovery_generation = event.recovery_generation,
                    "桌面被控端运行期显示恢复尚未获得匹配的刷新拓扑，保留事件等待下一拍重试"
                );
                return false;
            }
            validated_topology_gen = latest_gen;
        } else if let Some(committed_gen) =
            args.sync_state
                .commit_probe(args.orchestrator, args.session_id, base_gen, descriptors)
        {
            validated_topology_gen = committed_gen;
        } else {
            let (latest_gen, latest_cached) = args.orchestrator.displays_with_generation();
            if !topology_matches_recovered_device(
                &latest_cached,
                event.recovered_display_id,
                &event.device_name,
            ) {
                tracing::warn!(
                    session_id = %args.session_id,
                    recovered_display_id = event.recovered_display_id,
                    device_name = %event.device_name,
                    recovery_generation = event.recovery_generation,
                    "桌面被控端运行期显示恢复提交拓扑发生代次冲突且最新缓存仍不匹配，保留事件等待下一拍重试"
                );
                return false;
            }
            validated_topology_gen = latest_gen;
        }
        if let Some(pending) = args
            .sync_state
            .pending_delivery(args.orchestrator, args.session_id)
        {
            let cur_gen = pending.generation;
            if cur_gen != validated_topology_gen {
                tracing::warn!(
                    session_id = %args.session_id,
                    pending_generation = cur_gen,
                    validated_topology_gen,
                    recovered_display_id = event.recovered_display_id,
                    device_name = %event.device_name,
                    recovery_generation = event.recovery_generation,
                    "桌面被控端运行期显示恢复待投递拓扑代际与已校验代际不一致，保留事件等待下一拍重试"
                );
                return false;
            }
            let pending_displays = pending.displays;
            if pending.sync_injector {
                let mut applied_injector = false;
                {
                    let mut injector = args.injector.lock().unwrap_or_else(|p| p.into_inner());
                    if !args.cancel.is_cancelled()
                        && args
                            .orchestrator
                            .session_has_topology(args.session_id, cur_gen)
                    {
                        let infos = descriptors_to_display_infos(&pending_displays);
                        if pending.reset_injector_topology {
                            injector.reset_display_topology(infos);
                        } else {
                            injector.update_displays(infos);
                        }
                        applied_injector = true;
                    }
                }
                if !applied_injector {
                    tracing::warn!(
                        session_id = %args.session_id,
                        generation = cur_gen,
                        recovered_display_id = event.recovered_display_id,
                        device_name = %event.device_name,
                        recovery_generation = event.recovery_generation,
                        "桌面被控端运行期显示恢复同步输入注入器拓扑未完成，保留事件等待下一拍重试"
                    );
                    return false;
                }
                if !args.cancel.is_cancelled()
                    && args
                        .orchestrator
                        .session_has_topology(args.session_id, cur_gen)
                {
                    args.sync_state.mark_injector_synced(cur_gen);
                }
            }
            if !args.cancel.is_cancelled()
                && args
                    .orchestrator
                    .session_has_topology(args.session_id, cur_gen)
            {
                let topo_msg = ControlMessage::DisplayTopology(pending_displays);
                match args
                    .webrtc_slot
                    .send_control_prefer_p2p(args.peer, &topo_msg)
                    .await
                {
                    Ok(()) => args.sync_state.mark_delivered(cur_gen),
                    Err(err) => tracing::warn!(
                        session_id = %args.session_id,
                        generation = cur_gen,
                        error = %err,
                        "桌面被控端发送运行期显示恢复刷新拓扑失败，交由后续 ABR tick 重试"
                    ),
                }
            }
        }
    } else {
        let (cached_gen, cached_displays) = args.orchestrator.displays_with_generation();
        if !topology_matches_recovered_device(
            &cached_displays,
            event.recovered_display_id,
            &event.device_name,
        ) {
            tracing::warn!(
                session_id = %args.session_id,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "桌面被控端无枚举器模式下缓存拓扑缺少与恢复事件匹配的 (id, device_name)，保留事件等待拓扑更新"
            );
            return false;
        }
        validated_topology_gen = cached_gen;
    }
    // 副屏退订包含异步关闭窗口，必须在最终原子确认前完成，避免确认后拓扑/显式切屏变化导致状态污染。
    if args
        .streams
        .contains_subordinate(event.recovered_display_id)
    {
        if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, &event) {
            return false;
        }
        let Some(pre_teardown_baseline) =
            args.orchestrator.runtime_recovery_baseline(args.session_id)
        else {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            return false;
        };
        if pre_teardown_baseline.has_pending_explicit_selection
            || pre_teardown_baseline.explicit_selection_revision != expected_explicit_rev
            || !expected_prior_ids.contains(&pre_teardown_baseline.active_display_id)
        {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            debug!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?expected_prior_ids,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                explicit_selection_revision = pre_teardown_baseline.explicit_selection_revision,
                expected_explicit_rev,
                has_pending_explicit_selection = pre_teardown_baseline.has_pending_explicit_selection,
                "桌面被控端运行期显示恢复在退订副屏前已被更新显式切屏取代，跳过退订"
            );
            return false;
        }
        if !args
            .orchestrator
            .session_has_topology(args.session_id, validated_topology_gen)
        {
            tracing::warn!(
                session_id = %args.session_id,
                validated_topology_gen,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "桌面被控端运行期显示恢复在退订副屏前拓扑已变更，保留事件等待下一拍重试"
            );
            return false;
        }
        args.streams
            .unsubscribe_display(event.recovered_display_id)
            .await;
    }
    if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, &event) {
        return false;
    }
    let _current_neg = match args.orchestrator.confirm_runtime_display_recovery(
        args.session_id,
        &expected_prior_ids,
        expected_explicit_rev,
        event.recovered_display_id,
        &event.device_name,
        validated_topology_gen,
    ) {
        nndesk_application::RuntimeDisplayRecoveryConfirmOutcome::Confirmed(neg) => neg,
        nndesk_application::RuntimeDisplayRecoveryConfirmOutcome::Superseded => {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            debug!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?expected_prior_ids,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                expected_explicit_rev,
                "桌面被控端运行期显示恢复在提交前已被更新显式切屏取代，保留当前目标"
            );
            return false;
        }
        nndesk_application::RuntimeDisplayRecoveryConfirmOutcome::StaleTopology => {
            tracing::warn!(
                session_id = %args.session_id,
                validated_topology_gen,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "桌面被控端运行期显示恢复提交前拓扑代际或设备身份已变更，保留事件等待下一拍重试"
            );
            return false;
        }
    };
    *last_active_display = Some(event.recovered_display_id);
    if pending_display_switch
        .is_some_and(|id| id == event.recovered_display_id || expected_prior_ids.contains(&id))
    {
        *pending_display_switch = None;
        // 仅在未耗尽且非延后耗尽兜底时复位重试计数，严格保持“同运行器实例耗尽锁存”不变量。
        if exhausted_fallback_target.is_none()
            && *display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
        {
            *display_switch_retries = 0;
        }
    }
    if !clear_recovery_event_if_generation(args.media_runner, event.recovery_generation) {
        return false;
    }
    let cursor_reconciled = args
        .streams
        .reconcile_primary_display_after_runtime_recovery(
            event.recovered_display_id,
            event.runner_instance_id,
            backend_label,
        );
    match args.orchestrator.validated_runtime_recovery_negotiation(
        args.session_id,
        event.recovered_display_id,
        &event.device_name,
        expected_explicit_rev,
        validated_topology_gen,
    ) {
        nndesk_application::RuntimeRecoveryNegotiationOutcome::Ready {
            topology_generation,
            negotiation,
        } => {
            let msg = ControlMessage::NegotiateStream(negotiation);
            match args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &msg)
                .await
            {
                Ok(()) => {
                    *args.pending_recovery_negotiation = None;
                    tracing::warn!(
                        session_id = %args.session_id,
                        previous_display_id = event.previous_display_id,
                        recovered_display_id = event.recovered_display_id,
                        device_name = %event.device_name,
                        recovery_generation = event.recovery_generation,
                        cursor_reconciled,
                        "桌面被控端运行期按设备名透明恢复产生合法重编号，已对账拓扑、编排器、光标路由与观看端协商，避免误切回旧数字 ID"
                    );
                }
                Err(err) => {
                    *args.pending_recovery_negotiation = Some(PendingRecoveryNegotiation {
                        runner_instance_id: event.runner_instance_id,
                        recovery_generation: event.recovery_generation,
                        display_id: event.recovered_display_id,
                        device_name: event.device_name.clone(),
                        validated_topology_gen: topology_generation,
                        explicit_selection_revision: expected_explicit_rev,
                    });
                    tracing::warn!(
                        session_id = %args.session_id,
                        previous_display_id = event.previous_display_id,
                        recovered_display_id = event.recovered_display_id,
                        device_name = %event.device_name,
                        recovery_generation = event.recovery_generation,
                        cursor_reconciled,
                        error = %err,
                        "桌面被控端运行期显示恢复发送 NegotiateStream 失败，已登记待重试协商"
                    );
                }
            }
        }
        nndesk_application::RuntimeRecoveryNegotiationOutcome::DeferTopologyMismatch => {
            *args.pending_recovery_negotiation = Some(PendingRecoveryNegotiation {
                runner_instance_id: event.runner_instance_id,
                recovery_generation: event.recovery_generation,
                display_id: event.recovered_display_id,
                device_name: event.device_name.clone(),
                validated_topology_gen,
                explicit_selection_revision: expected_explicit_rev,
            });
            tracing::warn!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                cursor_reconciled,
                "桌面被控端运行期显示恢复发布协商前拓扑身份不再匹配，暂缓发送并保留待重试状态"
            );
        }
        nndesk_application::RuntimeRecoveryNegotiationOutcome::Superseded => {
            *args.pending_recovery_negotiation = None;
        }
    }
    true
}

/// 桌面被控端 ABR `switch_to_confirm` 锁定执行依赖包，供主循环与回归测试复用同一套生产锁序。
pub(crate) struct AbrSwitchConfirmArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a HostSessionOrchestrator,
    pub(crate) session_id: SessionId,
    pub(crate) media_runner: &'a Mutex<Option<HostMediaRunner>>,
    pub(crate) streams: &'a super::SubordinateDisplayMap,
    pub(crate) webrtc_slot: &'a WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<IrohPeerTransport>,
}

/// 在持有 `runner_op_lock` 下复核目标有效性及运行期显示恢复代次围栏后执行桌面被控端 ABR 确认切屏。
pub(crate) async fn run_locked_abr_display_switch_confirm(
    args: AbrSwitchConfirmArgs<'_>,
    target_display: u16,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
    observed_recovery_generation: u64,
) {
    let _runner_guard = args.runner_op_lock.lock().await;
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        if *pending_display_switch == Some(target_display) {
            *pending_display_switch = None;
            *display_switch_retries = 0;
        }
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            "桌面被控端 ABR 切屏获得 runner_op_lock 前会话已结束，跳过物理切屏"
        );
        return;
    };
    if baseline.active_display_id != target_display {
        if *pending_display_switch == Some(target_display) {
            *pending_display_switch = None;
            *display_switch_retries = 0;
        }
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            active_display_id = baseline.active_display_id,
            "桌面被控端 ABR 切屏获得 runner_op_lock 前已被取代，跳过物理切屏"
        );
        return;
    }
    if baseline.has_pending_explicit_selection {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            explicit_selection_revision = baseline.explicit_selection_revision,
            "桌面被控端 ABR 切屏检测到排队中的显式切屏请求，让出物理运行器且不触碰 pending 围栏"
        );
        return;
    }
    let (current_runner_display, live_recovery_gen, has_pending_recovery) = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(runner) => {
                let (event, live_gen, live_active_display_id) =
                    runner.snapshot_runtime_display_recovery();
                (
                    Some(live_active_display_id),
                    Some(live_gen),
                    event.is_some(),
                )
            }
            None => (None, None, false),
        }
    };
    if has_pending_recovery || live_recovery_gen != Some(observed_recovery_generation) {
        if *pending_display_switch == Some(target_display) {
            *pending_display_switch = None;
            *display_switch_retries = 0;
        }
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_recovery_generation,
            live_recovery_gen = ?live_recovery_gen,
            has_pending_recovery,
            "桌面被控端 ABR 切屏检测到运行期显示恢复事件或代次推进，跳过过期自动纠偏切屏"
        );
        return;
    }
    if current_runner_display == Some(target_display)
        && !args
            .streams
            .primary_cursor_route_needs_recovery(target_display)
    {
        settle_display_switch(
            DisplaySwitchAction::Confirmed,
            pending_display_switch,
            display_switch_retries,
        );
        if let Some(latest_neg) = args
            .orchestrator
            .confirm_abr_display_if_no_pending_explicit(
                args.session_id,
                target_display,
                target_display,
            )
        {
            let msg = ControlMessage::NegotiateStream(latest_neg);
            let _ = args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &msg)
                .await;
        }
        return;
    }
    *display_switch_retries = display_switch_retries.saturating_add(1);
    match args
        .streams
        .confirm_primary_display_switch_with_recovery_fence(
            target_display,
            "",
            Some(observed_recovery_generation),
        )
        .await
    {
        Ok(actual_display_id) => {
            settle_display_switch(
                DisplaySwitchAction::Confirmed,
                pending_display_switch,
                display_switch_retries,
            );
            if let Some(latest_neg) = args
                .orchestrator
                .confirm_abr_display_if_no_pending_explicit(
                    args.session_id,
                    target_display,
                    actual_display_id,
                )
            {
                let msg = ControlMessage::NegotiateStream(latest_neg);
                let _ = args
                    .webrtc_slot
                    .send_control_prefer_p2p(args.peer, &msg)
                    .await;
            }
        }
        Err(err) => tracing::warn!(
            session_id = %args.session_id,
            display_id = target_display,
            attempt = *display_switch_retries,
            max_retries = MAX_DISPLAY_SWITCH_RETRIES,
            "被控端确认切屏失败，保留待确认状态：{err}"
        ),
    }
}

/// 在持有 `runner_op_lock` 下复核运行器实例、运行期恢复代次、无待消费恢复事件、
/// 实时采集显示 ID 与显式切屏围栏后，才发布 ABR `Confirmed` 终态结算。
///
/// 约束：获取锁后若运行器已替换、恢复事件待消费、恢复代次已推进、实时显示 ID 已偏离或编排器已出现
/// 显式切屏排队/目标切换，立即放弃结算且不触碰编排器、恢复事件或向观看端发送过期 `NegotiateStream`。
pub(crate) async fn run_locked_abr_display_switch_confirmed(
    args: AbrSwitchConfirmArgs<'_>,
    confirmed_display: u16,
    observed_runner_instance_id: u64,
    observed_recovery_generation: u64,
) -> bool {
    let _runner_guard = args.runner_op_lock.lock().await;
    let snapshot = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        guard.as_ref().map(|runner| {
            let (event, live_gen, live_active_id) = runner.snapshot_runtime_display_recovery();
            (
                runner.instance_id(),
                event.is_some(),
                live_gen,
                live_active_id,
            )
        })
    };
    let Some((live_instance_id, has_pending_recovery, live_gen, live_active_id)) = snapshot else {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            observed_runner_instance_id,
            observed_recovery_generation,
            "桌面被控端 ABR Confirmed 终态结算获得 runner_op_lock 后运行器已缺失，跳过发布"
        );
        return false;
    };
    if live_instance_id != observed_runner_instance_id
        || has_pending_recovery
        || live_gen != observed_recovery_generation
        || live_active_id != confirmed_display
    {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            observed_runner_instance_id,
            live_instance_id,
            observed_recovery_generation,
            live_gen,
            has_pending_recovery,
            live_active_id,
            "桌面被控端 ABR Confirmed 终态结算检测到运行器实例、恢复代次或实时显示 ID 变化，跳过发布"
        );
        return false;
    }
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            "桌面被控端 ABR Confirmed 终态结算获得 runner_op_lock 前会话已结束，跳过发布"
        );
        return false;
    };
    if baseline.has_pending_explicit_selection || baseline.active_display_id != confirmed_display {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            active_display_id = baseline.active_display_id,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "桌面被控端 ABR Confirmed 终态结算受显式切屏围栏或目标变更阻断，跳过发布"
        );
        return false;
    }
    if let Some(latest_neg) = args
        .orchestrator
        .confirm_abr_display_if_no_pending_explicit(
            args.session_id,
            confirmed_display,
            confirmed_display,
        )
    {
        let msg = ControlMessage::NegotiateStream(latest_neg);
        let _ = args
            .webrtc_slot
            .send_control_prefer_p2p(args.peer, &msg)
            .await;
        true
    } else {
        false
    }
}

/// ABR `Exhausted` 终态回退结算结果：区分已完成回退、因同运行器并发恢复需延后继续、
/// 以及因运行器替换/显式切屏/会话结束已无需继续。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AbrExhaustedSettlement {
    Settled,
    DeferredForRecovery,
    SupersededOrReplaced,
}

/// 当 `Exhausted` 终态回退因同运行器并发恢复被延后时，重新保留待收敛目标而不补充重试预算，
/// 让下一拍在恢复对账或再次 `Exhausted` 时完成逻辑收敛。
pub(crate) fn apply_abr_exhausted_settlement(
    settlement: AbrExhaustedSettlement,
    target_display: u16,
    pending_display_switch: &mut Option<u16>,
) {
    if settlement == AbrExhaustedSettlement::DeferredForRecovery && pending_display_switch.is_none()
    {
        *pending_display_switch = Some(target_display);
    }
}

/// 在持有 `runner_op_lock` 下复核运行器实例、显式切屏围栏、运行期恢复代次与无待消费恢复事件后，
/// 才执行 ABR `Exhausted` 逻辑回退，避免覆盖并发推进的恢复事件。
///
/// 约束：获取锁后先核验运行器实例 ID，再先于恢复代次检查编排器基线（显式切屏排队或目标变更立即返回
/// `SupersededOrReplaced`，绝不重新武装过期回退），仅在同实例且目标仍有效而恢复推进中时返回
/// `DeferredForRecovery` 并保留恢复事件 intact。
pub(crate) async fn run_locked_abr_display_switch_exhausted(
    args: AbrSwitchConfirmArgs<'_>,
    target_display: u16,
    observed_runner_instance_id: u64,
    observed_recovery_generation: u64,
) -> AbrExhaustedSettlement {
    let _runner_guard = args.runner_op_lock.lock().await;
    let snapshot = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        guard.as_ref().map(|runner| {
            let (event, live_gen, live_active_id) = runner.snapshot_runtime_display_recovery();
            (
                runner.instance_id(),
                event.is_some(),
                live_gen,
                live_active_id,
            )
        })
    };
    let Some((live_instance_id, has_pending_recovery, live_gen, live_active_id)) = snapshot else {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_runner_instance_id,
            observed_recovery_generation,
            "桌面被控端 ABR Exhausted 终态回退获得 runner_op_lock 后运行器已缺失，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    };
    if live_instance_id != observed_runner_instance_id {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_runner_instance_id,
            live_instance_id,
            observed_recovery_generation,
            live_gen,
            has_pending_recovery,
            live_active_id,
            "桌面被控端 ABR Exhausted 终态回退检测到运行器实例已替换，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    }
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            "桌面被控端 ABR Exhausted 终态回退获得 runner_op_lock 前会话已结束，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    };
    if baseline.has_pending_explicit_selection || baseline.active_display_id != target_display {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            active_display_id = baseline.active_display_id,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "桌面被控端 ABR Exhausted 终态回退受显式切屏围栏或目标变更阻断，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    }
    if has_pending_recovery || live_gen != observed_recovery_generation {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_runner_instance_id,
            live_instance_id,
            observed_recovery_generation,
            live_gen,
            has_pending_recovery,
            live_active_id,
            "桌面被控端 ABR Exhausted 终态回退检测到同运行器并发恢复，延后至下一拍对账收敛"
        );
        return AbrExhaustedSettlement::DeferredForRecovery;
    }
    if let Some(restored_neg) = args
        .orchestrator
        .reconcile_abr_display_if_no_pending_explicit(
            args.session_id,
            target_display,
            live_active_id,
        )
    {
        if args
            .orchestrator
            .runtime_recovery_baseline(args.session_id)
            .is_some_and(|b| {
                !b.has_pending_explicit_selection && b.active_display_id == restored_neg.display_id
            })
            && let Some(latest_neg) = args
                .orchestrator
                .session_negotiated_if_active_display(args.session_id, restored_neg.display_id)
        {
            let msg = ControlMessage::NegotiateStream(latest_neg);
            let _ = args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &msg)
                .await;
        }
        tracing::warn!(
            session_id = %args.session_id,
            display_id = target_display,
            actual_display_id = live_active_id,
            max_retries = MAX_DISPLAY_SWITCH_RETRIES,
            "被控端切屏重试耗尽仍未确认，已回退逻辑目标至实际主屏并停止重发"
        );
        AbrExhaustedSettlement::Settled
    } else {
        tracing::warn!(
            session_id = %args.session_id,
            display_id = target_display,
            actual_display_id = live_active_id,
            max_retries = MAX_DISPLAY_SWITCH_RETRIES,
            "被控端切屏重试耗尽仍未确认，跳过回退（可能已被更新切屏取代）"
        );
        if target_display == live_active_id {
            AbrExhaustedSettlement::Settled
        } else {
            AbrExhaustedSettlement::SupersededOrReplaced
        }
    }
}

/// 桌面内嵌被控端 250ms ABR 循环与运行期拓扑漂移同步参数包。
pub(crate) struct AbrLoopArgs {
    pub peer_abr: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub streams: super::SubordinateDisplayMap,
    pub runner_abr: Arc<Mutex<Option<HostMediaRunner>>>,
    pub abr: Arc<Mutex<AbrController>>,
    pub relay_cap_policy_provider: Arc<dyn Fn() -> RelayCapPolicy + Send + Sync>,
    pub cfg_abr: Arc<Mutex<EncoderConfig>>,
    pub runner_op_lock: Arc<tokio::sync::Mutex<()>>,
    pub session_id: SessionId,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub cancel_abr: CancellationToken,
}

/// 250ms 静止感知 ABR 调节循环与运行期采集分辨率漂移自愈同步：
/// 保留漂移设备身份，避免旧帧阻塞拔屏后的输入恢复，拓扑消息发送失败独立重试。
///
/// 设计约束：启动、切屏及每拍重配都直接读取真实主屏，并把 `StreamBudget` 返回的
/// 同一份权威分配快照同步到传输层，避免编码端与发送端分别推算暂停集合。
/// 切屏命令入队不视为完成；只有实际 ID 确认才换白名单，同一目标最多重试 8 次。
pub(crate) fn spawn_abr_loop_task(args: AbrLoopArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let AbrLoopArgs {
            peer_abr,
            webrtc_slot,
            streams,
            runner_abr,
            abr,
            relay_cap_policy_provider,
            cfg_abr,
            runner_op_lock,
            session_id,
            orchestrator,
            injector,
            cancel_abr,
        } = args;
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        let mut last_abr_log_key: Option<(
            RelayCapPolicy,
            TransportPathKind,
            AbrAdjustmentReason,
            CongestionLevel,
        )> = None;
        let mut last_abr_log_at: Option<Instant> = None;
        let mut sync_state = SessionTopologySyncState::for_startup();
        let mut last_active_display = orchestrator.active_display_id(session_id);
        streams.bind_peer(&peer_abr);
        let initial_primary_id = effective_primary_display_id(&runner_abr, || {
            orchestrator.active_display_id(session_id)
        });
        streams.rebalance_with_peer(initial_primary_id, &peer_abr);
        let mut pending_display_switch: Option<u16> = None;
        let mut display_switch_retries = 0u8;
        let mut last_runner_instance_id: Option<u64> = None;
        let mut request_primary_idr_next_tick = false;
        let mut pending_recovery_negotiation: Option<PendingRecoveryNegotiation> = None;
        loop {
            tokio::select! {
                _ = cancel_abr.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = streams.all_idle();
                    // 先对账按设备名透明恢复产生的合法重编号事件，避免后续 ABR 同步环误将其当作漂移切回旧数字 ID。
                    let _ = run_locked_runtime_display_recovery_reconcile(
                        RuntimeDisplayRecoveryReconcileArgs {
                            runner_op_lock: &runner_op_lock,
                            orchestrator: &orchestrator,
                            session_id,
                            media_runner: &runner_abr,
                            streams: &streams,
                            webrtc_slot: &webrtc_slot,
                            peer: &peer_abr,
                            sync_state: &mut sync_state,
                            injector: &injector,
                            allow_live_enumerate: true,
                            cancel: &cancel_abr,
                            pending_recovery_negotiation: &mut pending_recovery_negotiation,
                        },
                        &mut last_active_display,
                        &mut pending_display_switch,
                        &mut display_switch_retries,
                    )
                    .await;
                    // 每拍只持有一次主运行器锁：采集统计、切屏状态转换和命令调用共用同一短作用域。
                    let current_active = orchestrator.active_display_id(session_id);
                    if current_active != last_active_display {
                        last_active_display = current_active;
                        if pending_display_switch != current_active {
                            pending_display_switch = current_active;
                        }
                    }
                    let mut switch_to_confirm = None;
                    let mut confirmed_display_to_publish = None;
                    let mut rollback_target = None;
                    let mut observed_recovery_generation = 0u64;
                    let (is_deferred_recovery, captured_dims, effective_primary_id) = {
                        let runner_guard = runner_abr.lock().unwrap_or_else(|p| p.into_inner());
                        let (current_runner, has_pending_runtime_recovery) =
                            runner_guard.as_ref().map_or((None, false), |runner| {
                                let (event, recovery_gen, live_active_display_id) =
                                    runner.snapshot_runtime_display_recovery();
                                observed_recovery_generation = recovery_gen;
                                (
                                    Some((runner.instance_id(), live_active_display_id)),
                                    event.is_some(),
                                )
                            });
                        if !has_pending_runtime_recovery {
                            sync_runner_switch_state(
                                &mut last_runner_instance_id,
                                &mut pending_display_switch,
                                &mut display_switch_retries,
                                current_runner,
                                current_active,
                            );
                            let cursor_route_diverged = current_active.is_some_and(|target| {
                                streams.primary_cursor_route_needs_recovery(target)
                            });
                            if cursor_route_diverged
                                && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                                && pending_display_switch.is_none()
                                && let Some(target) = current_active
                            {
                                pending_display_switch = Some(target);
                            }
                            if let Some(target_display) = pending_display_switch
                                && let (Some((runner_instance_id, live_active_display_id)), Some(runner)) =
                                    (current_runner, runner_guard.as_ref())
                            {
                                let action = if cursor_route_diverged
                                    && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                                {
                                    // 真实采集已到目标但光标仍绑定旧屏时必须重新确认并建立新待办，
                                    // 不能按 display_switch_action 的 Confirmed 分支只请求 IDR 后清待办。
                                    DisplaySwitchAction::Send
                                } else {
                                    display_switch_action(
                                        live_active_display_id,
                                        target_display,
                                        display_switch_retries,
                                    )
                                };
                                match action {
                                    DisplaySwitchAction::Confirmed => {
                                        runner.request_idr();
                                        confirmed_display_to_publish =
                                            Some((target_display, runner_instance_id));
                                    }
                                    DisplaySwitchAction::Exhausted => {
                                        rollback_target =
                                            Some((target_display, runner_instance_id));
                                    }
                                    DisplaySwitchAction::Send => {
                                        switch_to_confirm = Some(target_display);
                                    }
                                }
                                settle_display_switch(
                                    action,
                                    &mut pending_display_switch,
                                    &mut display_switch_retries,
                                );
                            }
                        }
                        if request_primary_idr_next_tick {
                            if let Some(runner) = runner_guard.as_ref() {
                                runner.request_idr();
                            }
                            request_primary_idr_next_tick = false;
                        }
                        let effective_primary_id = current_runner.map_or_else(
                            || current_active.unwrap_or(0),
                            |(_, live_active_display_id)| live_active_display_id,
                        );
                        let (is_deferred_recovery, captured_dims) = runner_guard
                            .as_ref()
                            .map_or((false, None), |runner| {
                                (
                                    runner.is_in_deferred_recovery(),
                                    runner.captured_display_dimensions(),
                                )
                            });
                        (is_deferred_recovery, captured_dims, effective_primary_id)
                    };
                    if let Some((confirmed_display, observed_runner_instance_id)) =
                        confirmed_display_to_publish
                    {
                        let _ = run_locked_abr_display_switch_confirmed(
                            AbrSwitchConfirmArgs {
                                runner_op_lock: &runner_op_lock,
                                orchestrator: &orchestrator,
                                session_id,
                                media_runner: &runner_abr,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer_abr,
                            },
                            confirmed_display,
                            observed_runner_instance_id,
                            observed_recovery_generation,
                        )
                        .await;
                    }
                    if let Some((target_display, observed_runner_instance_id)) = rollback_target {
                        let settlement = run_locked_abr_display_switch_exhausted(
                            AbrSwitchConfirmArgs {
                                runner_op_lock: &runner_op_lock,
                                orchestrator: &orchestrator,
                                session_id,
                                media_runner: &runner_abr,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer_abr,
                            },
                            target_display,
                            observed_runner_instance_id,
                            observed_recovery_generation,
                        )
                        .await;
                        apply_abr_exhausted_settlement(
                            settlement,
                            target_display,
                            &mut pending_display_switch,
                        );
                    }
                    if let Some(target_display) = switch_to_confirm {
                        run_locked_abr_display_switch_confirm(
                            AbrSwitchConfirmArgs {
                                runner_op_lock: &runner_op_lock,
                                orchestrator: &orchestrator,
                                session_id,
                                media_runner: &runner_abr,
                                streams: &streams,
                                webrtc_slot: &webrtc_slot,
                                peer: &peer_abr,
                            },
                            target_display,
                            &mut pending_display_switch,
                            &mut display_switch_retries,
                            observed_recovery_generation,
                        )
                        .await;
                    }
                    let resync_requested = injector
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take_topology_resync_requested();
                    let (base_gen, cached_displays) = orchestrator.displays_with_generation();
                    let drifted = captured_dims.and_then(|(cap_id, cap_w, cap_h)| {
                        cached_displays
                            .iter()
                            .find(|d| d.id == cap_id)
                            .filter(|d| is_display_resolution_drifted(d.width, d.height, cap_w, cap_h))
                            .map(|display| (display, cap_w, cap_h))
                    });
                    let now = Instant::now();
                    if sync_state.should_probe_drift(
                        now,
                        Duration::from_secs(1),
                        resync_requested,
                        drifted.is_some(),
                    ) {
                        sync_state.mark_probed(now);
                        // 与显示控制共用注入的枚举依赖，避免验收场景下的漂移探测把模拟拓扑覆写回真实桌面。
                        let injected = orchestrator.display_enumerator();
                        let refreshed = tokio::task::spawn_blocking(move || match injected {
                            Some(enumerate) => enumerate(),
                            None => CaptureFactory::enumerate_displays().unwrap_or_default(),
                        })
                        .await
                        .unwrap_or_default();
                        let descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
                        if !cancel_abr.is_cancelled() && drifted.is_none_or(|(previous, cap_w, cap_h)| {
                            sync_state.accepts_drift_probe(previous, &descriptors, |display| {
                                !is_display_resolution_drifted(display.width, display.height, cap_w, cap_h)
                            })
                        }) {
                            let _ = sync_state.commit_probe(
                                &orchestrator,
                                session_id,
                                base_gen,
                                descriptors,
                            );
                        }
                    }
                    if let Some(pending) = sync_state.pending_delivery(&orchestrator, session_id) {
                        let cur_gen = pending.generation;
                        let descriptors = pending.displays;
                        if pending.sync_injector {
                            let mut applied_injector = false;
                            {
                                let mut guard = injector.lock().unwrap_or_else(|p| p.into_inner());
                                if !cancel_abr.is_cancelled()
                                    && orchestrator.session_has_topology(session_id, cur_gen)
                                {
                                    let infos = descriptors_to_display_infos(&descriptors);
                                    if pending.reset_injector_topology {
                                        guard.reset_display_topology(infos);
                                    } else {
                                        guard.update_displays(infos);
                                    }
                                    applied_injector = true;
                                }
                            }
                            if applied_injector
                                && !cancel_abr.is_cancelled()
                                && orchestrator.session_has_topology(session_id, cur_gen)
                            {
                                sync_state.mark_injector_synced(cur_gen);
                            }
                        }
                        if !cancel_abr.is_cancelled()
                            && orchestrator.session_has_topology(session_id, cur_gen)
                            && webrtc_slot
                                .send_control_prefer_p2p(
                                    &peer_abr,
                                    &ControlMessage::DisplayTopology(descriptors),
                                )
                                .await
                                .is_ok()
                        {
                            sync_state.mark_delivered(cur_gen);
                        }
                    }
                    if is_deferred_recovery {
                        // 锁屏/息屏延迟恢复期没有真实采集帧，暂停 ABR 采样避免把过渡态零吞吐误判为拥塞降码率。
                        streams.rebalance_with_peer(effective_primary_id, &peer_abr);
                        continue;
                    }
                    let (sample, activity) = webrtc_slot.sample_abr_inputs(&peer_abr, is_keepalive);
                    let relay_cap_policy = relay_cap_policy_provider();
                    let (decision, effective_cap_kbps, smoothed_jitter_ms) = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.set_relay_cap_policy(relay_cap_policy);
                        peer_abr.set_video_relay_cap_policy(relay_cap_policy);
                        let decision = guard.observe_with_activity(&sample, activity);
                        let effective_rtt_u32 = activity
                            .rtt_ms_f32
                            .map(|ms| {
                                if ms <= 0.0 {
                                    0
                                } else {
                                    ms.ceil().max(1.0) as u32
                                }
                            })
                            .unwrap_or(sample.stats.rtt_ms);
                        let cap_kbps = guard
                            .effective_bitrate_cap_for(sample.stats.path_kind, effective_rtt_u32);
                        (decision, cap_kbps, guard.smoothed_jitter_ms())
                    };
                    let log_key = (
                        relay_cap_policy,
                        sample.stats.path_kind,
                        decision.reason,
                        decision.congestion_level,
                    );
                    let is_relay_like = matches!(
                        sample.stats.path_kind,
                        TransportPathKind::Relay | TransportPathKind::Connecting
                    );
                    let should_log = last_abr_log_key != Some(log_key)
                        || (is_relay_like
                            && last_abr_log_at
                                .is_none_or(|prev| prev.elapsed() >= Duration::from_secs(2)));
                    if should_log {
                        last_abr_log_key = Some(log_key);
                        last_abr_log_at = Some(Instant::now());
                        debug!(
                            session_id = %session_id,
                            path = ?sample.stats.path_kind,
                            relay_cap_policy = ?relay_cap_policy,
                            effective_cap_kbps,
                            target_kbps = decision.recommended_bitrate_kbps,
                            fps = decision.recommended_fps,
                            reason = ?decision.reason,
                            congestion = ?decision.congestion_level,
                            smoothed_jitter_ms,
                            dropped_frames = sample.dropped_video_frames,
                            stream_resets = activity.delta_stream_resets,
                            "ABR 调度遥测"
                        );
                    }
                    {
                        let mut cfg = cfg_abr.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        // 低码率下限由 250 降至 64 kbps，小幅上调持续累积直到跨过阈值；降码率永远立即生效。
                        let min_diff = (cfg.bitrate_kbps / 12).clamp(64, 1_500);
                        if decision.recommended_bitrate_kbps < cfg.bitrate_kbps
                            || diff >= min_diff
                            || cfg.target_fps != decision.recommended_fps
                        {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                        }
                    }
                    let trigger_idr = decision.should_request_idr
                        && last_abr_idr_at.is_none_or(|prev| {
                            prev.elapsed() >= Duration::from_millis(1_500)
                        });
                    streams.rebalance_with_peer(effective_primary_id, &peer_abr);
                    if trigger_idr {
                        last_abr_idr_at = Some(Instant::now());
                        streams.request_idr_all();
                        request_primary_idr_next_tick = true;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
#[path = "../tests/suites/primary_video_bridge.rs"]
mod primary_video_bridge_tests;
