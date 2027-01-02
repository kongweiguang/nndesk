//! 桌面内嵌被控端 Plane 1 Datagram 接收泵、250ms 双向剪贴板轮询泵与静止感知 ABR 循环（`host_pumps` 辅助子模块）。
//!
//! @author kongweiguang

#[path = "host_pumps_abr.rs"]
mod abr;
#[path = "host_pumps_clipboard.rs"]
mod clipboard;
#[path = "host_pumps_recovery.rs"]
mod recovery;
#[path = "host_pumps_switch.rs"]
mod switch;

pub(crate) use abr::{AbrLoopArgs, spawn_abr_loop_task};
pub(crate) use clipboard::{ClipboardTxArgs, spawn_clipboard_tx_task};
use recovery::{
    DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, descriptors_to_display_infos,
    display_switch_action, effective_primary_display_id, settle_display_switch,
    sync_runner_switch_state,
};
pub(crate) use recovery::{
    RuntimeDisplayRecoveryReconcileArgs, run_locked_runtime_display_recovery_reconcile,
};
pub(crate) use switch::{
    AbrSwitchConfirmArgs, apply_abr_exhausted_settlement, run_locked_abr_display_switch_confirm,
    run_locked_abr_display_switch_confirmed, run_locked_abr_display_switch_exhausted,
};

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
use nndesk_media::{
    CaptureFactory, HostMediaRunner, STREAM_AUDIO_SAMPLE_RATE,
    capture::is_display_resolution_drifted,
};
use nndesk_net::{
    AbrAdjustmentReason, AbrController, CongestionLevel, IrohPeerTransport, RelayCapPolicy,
};
use nndesk_proto::DatagramPacket;
use nndesk_proto::{AccessMode, SessionId, TransportPathKind};
use nndesk_session_core::{
    AppError, ControlMessage, HostSessionOrchestrator, InputUipiBlockTracker,
    SessionTopologySyncState, SystemControlKind,
    ports::{
        media::{AudioFrame, AudioPlayer, EncodedFrame, EncoderConfig, InputInjector},
        system::ClipboardPort,
        transport::PeerTransport,
    },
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
    /// 编排器与会话身份：已获接受的前台指针交互才能转移剪贴板归属。
    pub orchestrator: Arc<nndesk_session_core::HostSessionOrchestrator>,
    pub session_id: nndesk_proto::SessionId,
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
        // 高频指针移动只在首次与周期性复核时转移剪贴板归属，避免每帧抢编排器全局状态锁。
        let mut claimed = false;
        let mut moves_since_claim = 0_u32;
        let mut webrtc_open = true;
        loop {
            let pkt = tokio::select! {
                _ = args.cancel_dgram.cancelled() => break,
                maybe_p2p = args.webrtc_dgram_rx.recv(), if webrtc_open => match maybe_p2p {
                    Some(pkt) => pkt,
                    None => {
                        webrtc_open = false;
                        continue;
                    }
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
                    if res.is_ok() {
                        moves_since_claim = moves_since_claim.wrapping_add(1);
                        if !claimed || moves_since_claim >= 32 {
                            moves_since_claim = 0;
                            claimed = args.orchestrator.set_clipboard_owner(args.session_id);
                        }
                    }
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
                    if res.is_ok() {
                        moves_since_claim = moves_since_claim.wrapping_add(1);
                        if !claimed || moves_since_claim >= 32 {
                            moves_since_claim = 0;
                            claimed = args.orchestrator.set_clipboard_owner(args.session_id);
                        }
                    }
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
/// 仅当通知成功入队时才锁存阻断状态，防止背压丢包后永不再提示；鼠标移动 `Ok(())` 绝不清除阻断态。
fn sync_uipi_blocked_edge(
    peer: &IrohPeerTransport,
    webrtc_slot: &WebRtcSessionSlot,
    uipi_blocked: &InputUipiBlockTracker,
    attempt_seq: u64,
    result: Result<(), AppError>,
) {
    if let Err(AppError::PermissionDenied(reason)) = result
        && !uipi_blocked.is_blocked()
        && webrtc_slot.try_enqueue_or_p2p(
            peer,
            ControlMessage::SystemControlAck {
                action: SystemControlKind::InputElevationRequired,
                accepted: false,
                detail: Some(reason),
            },
        )
    {
        let _ = uipi_blocked.record_blocked(attempt_seq);
    }
}

#[cfg(test)]
#[path = "../tests/suites/primary_video_bridge.rs"]
mod primary_video_bridge_tests;
