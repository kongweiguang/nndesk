//! 主控端 Plane 0 控制消息接收任务、解码器热切重建与带 WebRTC AEC3 参考旁路的音频播放工作线程子模块。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ControlMessage, IdrReason, ShutdownDeadline, StreamNegotiation,
    ports::media::{AudioFrame, AudioPlayer},
};
use nndesk_media::{
    CpalAudioPlayer, DEFAULT_FRAME_POOL_MAX_BYTES, DecoderFactory, FrameBufferPool,
    ViewerMediaRunner, audio::AudioRenderReferenceTap,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::VIEWER_DECODE_QUEUE_DEPTH;
use crate::{
    shared_peer::{is_access_denied_or_uac_reason, now_unix_us},
    viewer_session::LiveViewerSession,
};

/// 投递至独立音频播放线程的控制与音频帧指令。
pub enum ViewerAudioCommand {
    /// 播放一帧远端真 Opus / PCM 系统音频并同步最新音量。
    Frame(AudioFrame, f32),
    /// 热切换本地播放输出声卡（`None` 表示恢复跟随系统默认输出设备）。
    SelectOutputDevice(Option<String>),
}

/// Plane 0 控制接收协程共享上下文。
pub(super) struct ViewerControlRxArgs {
    pub(super) session: Arc<LiveViewerSession>,
    pub(super) transport: Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    pub(super) runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(super) secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    pub(super) active_negotiated: Arc<Mutex<StreamNegotiation>>,
    pub(super) hw_decoder: Arc<AtomicBool>,
    pub(super) reset_recovery_gate: Arc<AtomicBool>,
    pub(super) last_rtt_us: Arc<AtomicU64>,
    pub(super) clock_offset_us: Arc<AtomicI64>,
    pub(super) clock_synced: Arc<AtomicBool>,
    pub(super) generation: nndesk_domain::SessionGeneration,
    pub(super) cancel: CancellationToken,
}

/// 生成主控端 Plane 0 控制消息接收任务，完整处理剪贴板、显示器拓扑、光标形状、热切解码器与异常断线收尾。
pub(super) fn spawn_viewer_control_rx(args: ViewerControlRxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut remote_disconnect_reason: Option<String> = None;
        loop {
            let msg = tokio::select! {
                _ = args.cancel.cancelled() => break,
                res = args.transport.recv_control() => match res {
                    Ok(Some(msg)) => msg,
                    Ok(None) => {
                        remote_disconnect_reason = Some("远端主机已关闭控制通道".to_owned());
                        break;
                    }
                    Err(err) => {
                        remote_disconnect_reason = Some(format!("远端控制通道连接中断：{err}"));
                        break;
                    }
                }
            };
            match msg {
                ControlMessage::ClipboardUpdate(payload) => {
                    if args.session.clipboard_sync.load(Ordering::Relaxed)
                        && let Some(clip) = &args.session.clipboard
                    {
                        let _ = clip.write(&payload).await;
                    }
                }
                ControlMessage::HostInfo {
                    host_os,
                    capabilities,
                    ..
                } => {
                    let _ = args.session.orchestrator.update_remote_host_info(
                        args.generation,
                        host_os,
                        capabilities,
                    );
                    args.session.notify_all_session_windows();
                }
                ControlMessage::DisplayTopology(displays) => {
                    let _ = args
                        .session
                        .orchestrator
                        .update_displays(args.generation, displays);
                    args.session.notify_all_session_windows();
                }
                ControlMessage::CursorShape(shape) => {
                    args.session.record_cursor_shape(shape);
                }
                ControlMessage::DisplayModesList { display_id, modes } => {
                    args.session.update_display_modes(display_id, modes);
                    args.session.notify_all_session_windows();
                }
                ControlMessage::InstalledAppsList { apps } => {
                    args.session.update_installed_apps(apps);
                }
                ControlMessage::AudioDevicesUpdated { .. } => {
                    args.session.notify_all_session_windows();
                }
                ControlMessage::SystemControlAck {
                    action,
                    accepted,
                    detail,
                } => {
                    if action == nndesk_application::SystemControlKind::MuteHostAudio {
                        args.session.apply_host_mute_ack(accepted);
                    }
                    if action == nndesk_application::SystemControlKind::MicPassthrough {
                        if accepted && args.session.is_mic_requested() {
                            args.session.confirm_and_start_mic_capture(detail).await;
                            continue;
                        }
                        args.session.stop_mic_capture_stream();
                        if !accepted {
                            args.session.set_mic_requested(false);
                        }
                    }
                    if action == nndesk_application::SystemControlKind::HardwareCodec && accepted {
                        let prefer_hw = args.session.prefer_hardware_decoder();
                        if prefer_hw != args.hw_decoder.load(Ordering::Relaxed) {
                            let codec = args
                                .active_negotiated
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .selected_codec;
                            drain_and_stop_secondary_decoders(&args).await;
                            rebuild_viewer_decoder(&args, codec, prefer_hw).await;
                        }
                    }
                    args.session
                        .push_system_control_ack(nndesk_ui::SystemControlAck {
                            action,
                            accepted,
                            detail,
                        });
                }
                ControlMessage::NegotiateStream(next_neg) => {
                    handle_hot_stream_renegotiation(&args, next_neg).await;
                }
                ControlMessage::Pong {
                    client_ts_us,
                    host_rx_us,
                    ..
                } => {
                    let now_us = now_unix_us();
                    let rtt_us = now_us.saturating_sub(client_ts_us);
                    args.last_rtt_us.store(rtt_us, Ordering::Relaxed);
                    if host_rx_us > 0 {
                        let midpoint = client_ts_us.saturating_add(rtt_us / 2) as i64;
                        args.clock_offset_us
                            .store(host_rx_us as i64 - midpoint, Ordering::Relaxed);
                        args.clock_synced.store(true, Ordering::Relaxed);
                    }
                }
                ControlMessage::SessionClosing { reason } => {
                    info!("收到远端会话关闭通知：{reason}");
                    remote_disconnect_reason = Some(reason);
                    break;
                }
                _ => {}
            }
        }

        if let Some(reason) = remote_disconnect_reason
            && !args.cancel.is_cancelled()
        {
            args.cancel.cancel();
            args.session.stop_mic_capture_stream();
            let cleanup_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let mut runners: Vec<ViewerMediaRunner> = args
                .secondary_decoders
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .drain()
                .map(|(_, r)| r)
                .collect();
            if let Some(primary) = args
                .runner_arc
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                runners.push(primary);
            }
            for mut runner in runners {
                let remaining = cleanup_deadline.remaining();
                let stop_task = tokio::task::spawn_blocking(move || {
                    let _ = runner.shutdown(cleanup_deadline);
                });
                if !remaining.is_zero() {
                    let _ = tokio::time::timeout(remaining, stop_task).await;
                }
            }
            if args.session.orchestrator.snapshot().generation == args.generation
                && let Ok(closed_snap) = args
                    .session
                    .orchestrator
                    .disconnect(&reason, cleanup_deadline)
                    .await
            {
                let is_uac = is_access_denied_or_uac_reason(&reason);
                args.session.uac_warning.store(is_uac, Ordering::Relaxed);
                *args
                    .session
                    .remote_failure
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some((closed_snap.generation, reason));
                args.session.notify_all_session_windows();
            }
        }
    })
}

/// 处理远端下发的最新 `NegotiateStream`：同步权威协商参数并唤醒窗口，若编码标准变化则平滑重建主/副屏解码线程。
async fn handle_hot_stream_renegotiation(args: &ViewerControlRxArgs, next_neg: StreamNegotiation) {
    let prev_codec = {
        let mut guard = args
            .active_negotiated
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = guard.selected_codec;
        *guard = next_neg.clone();
        prev
    };
    args.session.audio_enabled.store(
        next_neg.audio_enabled && args.session.enable_audio_playback,
        Ordering::Relaxed,
    );
    if next_neg.width > 0 && next_neg.height > 0 {
        args.session
            .actual_width
            .store(next_neg.width, Ordering::Relaxed);
        args.session
            .actual_height
            .store(next_neg.height, Ordering::Relaxed);
    }
    args.session.sync_profile_from_negotiated(&next_neg);
    let _ = args
        .session
        .orchestrator
        .update_negotiated(args.generation, next_neg.clone());
    args.session.notify_all_session_windows();

    let prefer_hw = args.session.prefer_hardware_decoder();
    let hw_pref_changed = prefer_hw != args.hw_decoder.load(Ordering::Relaxed);
    if next_neg.selected_codec == prev_codec && !hw_pref_changed {
        return;
    }

    drain_and_stop_secondary_decoders(args).await;
    rebuild_viewer_decoder(args, next_neg.selected_codec, prefer_hw).await;
    info!(
        from = ?prev_codec,
        to = ?next_neg.selected_codec,
        is_hw = args.hw_decoder.load(Ordering::Relaxed),
        "主控端已随热协商平滑重建解码器"
    );
}

/// 编码标准或软硬解偏好切换时清空全部从属副屏解码器，使其在收到新编码首帧时按最新参数懒重建。
async fn drain_and_stop_secondary_decoders(args: &ViewerControlRxArgs) {
    let stale_secondaries: Vec<ViewerMediaRunner> = args
        .secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .drain()
        .map(|(_, r)| r)
        .collect();
    for mut runner in stale_secondaries {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
}

/// 在专用阻塞线程中平滑重建主控端主解码运行器，重置参考链守卫并主动请求 IDR。
async fn rebuild_viewer_decoder(
    args: &ViewerControlRxArgs,
    codec: nndesk_domain::VideoCodecKind,
    prefer_hw: bool,
) {
    let old_runner = args
        .runner_arc
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(mut runner) = old_runner {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
    if args.cancel.is_cancelled() {
        return;
    }

    let rebuilt = tokio::task::spawn_blocking(move || {
        let (backend, decoder) = DecoderFactory::create(codec, prefer_hw)?;
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let runner = ViewerMediaRunner::spawn(decoder, VIEWER_DECODE_QUEUE_DEPTH, Some(pool))?;
        Ok::<_, AppError>((backend.is_hardware(), runner))
    })
    .await;

    match rebuilt {
        Ok(Ok((is_hw, mut new_runner))) => {
            if args.cancel.is_cancelled() {
                let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = new_runner.shutdown(stop_deadline);
                })
                .await;
                return;
            }
            let new_slot = new_runner.latest_frame_slot();
            super::telemetry::bind_decoder_idr_callback(&new_runner, &args.session, None);
            args.session.bind_latest_slot(new_slot);
            *args.runner_arc.lock().unwrap_or_else(|p| p.into_inner()) = Some(new_runner);
            args.hw_decoder.store(is_hw, Ordering::Relaxed);
            args.reset_recovery_gate.store(true, Ordering::Release);
            let _ = args
                .session
                .orchestrator
                .request_idr(IdrReason::DecoderReset)
                .await;
            for did in args.session.detached_display_ids() {
                let _ = args
                    .session
                    .orchestrator
                    .request_idr_for_display(did, IdrReason::DecoderReset)
                    .await;
            }
        }
        Ok(Err(err)) => warn!(?codec, "主控端热重建解码器失败：{err}"),
        Err(err) => warn!(?codec, "主控端热重建解码器任务异常：{err}"),
    }
}

/// 启动独立的非 Tokio 有界音频播放线程：绑定会话专属 WebRTC AEC3 参考音频句柄（`AudioRenderReferenceTap`）
/// 与 `AdaptiveJitterBuffer`，支持设备打开失败 2s 退避及运行期输出声卡热切换。
pub(super) fn spawn_viewer_audio_worker(
    initial_device: Option<String>,
    aec_tap: Arc<AudioRenderReferenceTap>,
) -> crossbeam_channel::Sender<ViewerAudioCommand> {
    const AUDIO_REOPEN_BACKOFF: Duration = Duration::from_secs(2);
    let (tx, rx) = crossbeam_channel::bounded::<ViewerAudioCommand>(32);
    let _ = std::thread::Builder::new()
        .name("nndesk-viewer-audio".to_owned())
        .spawn(move || {
            let mut selected_device = initial_device;
            let mut player: Option<CpalAudioPlayer> = None;
            let mut last_open_attempt: Option<Instant> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    ViewerAudioCommand::SelectOutputDevice(next_dev) => {
                        selected_device = next_dev;
                        if let Some(p) = player.as_mut() {
                            if let Err(err) = p.select_device(selected_device.as_deref()) {
                                warn!("热切换本地播放输出声卡失败，将在下包重建：{err}");
                                player = None;
                                last_open_attempt = None;
                            }
                        } else {
                            last_open_attempt = None;
                        }
                    }
                    ViewerAudioCommand::Frame(frame, volume) => {
                        if player.is_none()
                            && last_open_attempt
                                .is_none_or(|prev| prev.elapsed() >= AUDIO_REOPEN_BACKOFF)
                        {
                            last_open_attempt = Some(Instant::now());
                            player = CpalAudioPlayer::new_with_reference_tap(
                                selected_device.as_deref(),
                                Some(Arc::clone(&aec_tap)),
                            )
                            .ok();
                        }
                        if let Some(p) = player.as_mut() {
                            p.set_volume(volume);
                            if p.play(&frame).is_err() {
                                player = None;
                                last_open_attempt = Some(Instant::now());
                            }
                        }
                    }
                }
            }
        });
    tx
}
