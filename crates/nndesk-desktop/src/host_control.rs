//! 被控端单会话 Plane 0 非阻塞控制消息接收与分发执行器。
//!
//! @author kongweiguang

#[path = "host_control_dispatch.rs"]
mod dispatch;
#[path = "host_control_guard.rs"]
mod guard_ops;
#[path = "host_control_media.rs"]
pub(crate) mod media_ops;
#[path = "host_proactive_push.rs"]
mod proactive_push;

pub(crate) use dispatch::{
    TrackedSystemAckRequest, enqueue_system_control_ack, send_system_control_ack,
    send_system_control_ack_tracked,
};
use dispatch::{dispatch_authorized_side_effects, system_control_kind_for};

pub use guard_ops::HostPowerSessionGuard;
use guard_ops::try_intercept_blocking_display_msg;
pub(crate) use guard_ops::{
    build_clamped_stream_profile, enforce_software_codec_clamp, restore_power_guard_bounded,
};
use media_ops::spawn_primary_encoder_recovery_watcher;
pub use media_ops::{
    cleanup_voice_state_on_disconnect, format_voice_intercom_opened_detail,
    open_paired_virtual_mic_with,
};

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crossbeam_channel::Receiver;
use nndesk_media::HostMediaRunner;
use nndesk_net::{AbrController, IrohPeerTransport, RelayCapPolicy};
use nndesk_proto::{
    AccessMode, ChromaSubsampling, ColorDepth, PrivacyScreenMode, SessionId, VideoCodecKind,
};
use nndesk_session_core::{
    CodecCapabilities, ControlMessage, HostSessionOrchestrator, InputUipiBlockTracker,
    ShutdownDeadline, SystemControlKind, is_uipi_recovery_candidate_reliable_event,
    ports::{
        media::{AudioPlayer, EncodedFrame, EncoderConfig, InputInjector},
        system::{ClipboardPort, HostPowerControlPort},
        transport::PeerTransport,
    },
    tools::VirtualClipboardShelf,
};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    host_bulk::DropTargetDirResolver,
    host_ext_handlers::WebRtcSessionSlot,
    host_net_diag::{DiagProbeReplyArgs, reply_diag_probe_request},
    host_pumps::subordinate::SubordinateDisplayMap,
    host_service::HostRuntimeDeps,
    shared_peer::now_unix_us,
    viewer_pumps::{LatestClipboardWriter, barrier_clipboard_before_paste},
};
#[path = "host_control_ctx.rs"]
mod ctx;
pub(crate) use ctx::{ControlRxArgs, ControlRxContext};
use ctx::{
    HOST_CLIPBOARD_BEFORE_INPUT_WAIT, is_keyboard_injection_message, spawn_cursor_privacy_watch,
};

/// 生成单会话 Plane 0 非阻塞控制消息接收任务。
/// 在显示操作快速路径前按握手用途过滤，避免绕过应用层权限。
pub(crate) fn spawn_control_rx_task(mut args: ControlRxArgs) -> JoinHandle<()> {
    let mut webrtc_ctrl_rx = std::mem::replace(&mut args.webrtc_ctrl_rx, mpsc::channel(1).1);
    let primary_recovery_rx = args.primary_recovery_rx.take();
    let ctx = Arc::new(ControlRxContext::from(args));
    let cursor_privacy_guard = (!ctx.video_free).then(|| {
        nndesk_host_runtime::session_control::AbortOnDrop(spawn_cursor_privacy_watch(Arc::clone(
            &ctx,
        )))
    });
    let push_mailbox = ctx.proactive_push_mailbox.clone();
    let push_worker = proactive_push::spawn_proactive_security_push_worker(
        Arc::clone(&ctx),
        push_mailbox.clone(),
    );
    let push_mailbox_cb = push_mailbox.clone();
    let push_guard =
        nndesk_platform::platform::PrivacyStatePushRegistration::new(Arc::new(move || {
            push_mailbox_cb.request_sample()
        }));
    if let Some(rx) = primary_recovery_rx {
        let handle = spawn_primary_encoder_recovery_watcher(
            Arc::clone(&ctx),
            rx,
            ctx.primary_runner_generation
                .load(std::sync::atomic::Ordering::Acquire),
        );
        *ctx.recovery_watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner()) =
            Some(nndesk_host_runtime::session_control::AbortOnDrop(handle));
    }
    tokio::spawn(async move {
        let _push_guard = push_guard;
        let _push_worker = push_worker;
        let cursor_privacy_guard = cursor_privacy_guard;
        let mut clip_writer = if ctx.app.is_none() {
            ctx.clipboard.clone().map(|clip| {
                let token = ctx.cancel_ctrl.child_token();
                let writer = LatestClipboardWriter::default();
                let handle = writer.spawn_worker(clip, token.clone());
                (
                    writer,
                    nndesk_host_runtime::session_control::ClipWriterTaskGuard { handle, token },
                )
            })
        } else {
            None
        };
        // 独立单所有权 QUIC Plane 0 读取任务：将非取消安全的 `recv_control()` (`read_exact`) 隔离出 `select!`，
        // 防止 WebRTC 控制帧到达打断半帧读取而永久破坏 QUIC 流帧边界。
        let (quic_ctrl_tx, mut quic_ctrl_rx) = mpsc::channel::<ControlMessage>(256);
        let peer_quic_reader = Arc::clone(&ctx.peer_ctrl);
        let quic_reader_guard =
            nndesk_host_runtime::session_control::AbortOnDrop(tokio::spawn(async move {
                while let Ok(Some(msg)) = peer_quic_reader.recv_control().await {
                    if quic_ctrl_tx.send(msg).await.is_err() {
                        break;
                    }
                }
            }));
        let mut handled_closing = false;
        let mut webrtc_open = true;
        loop {
            let msg = tokio::select! {
                _ = ctx.cancel_ctrl.cancelled() => break,
                maybe_p2p = webrtc_ctrl_rx.recv(), if webrtc_open => match maybe_p2p {
                    Some(ControlMessage::P2pUpgradeSignal(_)) => continue,
                    Some(msg) => msg,
                    None => {
                        webrtc_open = false;
                        continue;
                    }
                },
                received = quic_ctrl_rx.recv() => match received {
                    Some(msg) => msg,
                    None => break,
                }
            };

            if !ctx.peer_ctrl.connection_purpose().allows_host_control(&msg) {
                continue;
            }
            if let ControlMessage::Ping { seq, client_ts_us } = msg {
                let _ = ctx.webrtc_slot.try_enqueue_or_p2p(
                    &ctx.peer_ctrl,
                    ControlMessage::Pong {
                        seq,
                        client_ts_us,
                        host_rx_us: now_unix_us(),
                    },
                );
                continue;
            }
            if let ControlMessage::DiagProbeRequest {
                probe_id,
                client_send_us,
                echo_bytes,
                ..
            } = msg
            {
                reply_diag_probe_request(
                    &ctx.peer_ctrl,
                    Some(&ctx.webrtc_slot),
                    DiagProbeReplyArgs {
                        probe_id,
                        client_send_us,
                        echo_bytes,
                        hw_encode: ctx.active_hw_encode.load(Ordering::Relaxed),
                        capture_backend: ctx.capture_backend,
                        missing_permissions: ctx.system_control.capabilities().missing_permissions,
                    },
                );
                continue;
            }

            if try_intercept_blocking_display_msg(&ctx, &msg) {
                continue;
            }

            let closing = matches!(msg, ControlMessage::SessionClosing { .. });
            // 主控端 `Ctrl+V` 前抢发的 ClipboardUpdate 与后续按键位于同一 FIFO 控制流，这里只需等异步
            // 剪贴板写入落盘即可以严格先后次序注入粘贴，而同流 Ping/Pong 等其他消息仍保持零阻塞。
            if ctx.granted_mode == AccessMode::FullControl
                && is_keyboard_injection_message(&msg)
                && let Some((writer, _)) = clip_writer.as_ref()
                && !barrier_clipboard_before_paste(
                    writer,
                    &ctx.cancel_ctrl,
                    HOST_CLIPBOARD_BEFORE_INPUT_WAIT,
                    "desktop-host",
                )
                .await
            {
                // 会话已取消：断开后绝不允许任何迟到按键被注入。
                break;
            }
            let is_interactive_input_msg = matches!(
                msg,
                ControlMessage::InputReliable(ref ev)
                    if !matches!(ev, nndesk_proto::ReliableInputEvent::ReleaseAllModifiers)
            );
            let is_uipi_recovery_candidate = matches!(
                msg,
                ControlMessage::InputReliable(ref ev)
                    if is_uipi_recovery_candidate_reliable_event(ev)
            );
            let mut media_profile_transaction = None;
            let mut explicit_display_switch_revision = None;
            let mut input_attempt_seq = None;
            let mut input_dispatched = false;
            let handle_res = match &msg {
                ControlMessage::UpdateProfile(profile) => ctx
                    .orchestrator
                    .handle_profile_update_control(ctx.session_id, profile)
                    .map(|tx| media_profile_transaction = Some(tx)),
                ControlMessage::SwitchDisplay { display_id } => ctx
                    .orchestrator
                    .handle_switch_display_control(ctx.session_id, *display_id)
                    .map(|rev| explicit_display_switch_revision = Some(rev)),
                // 开启与关闭硬编统一先做无副作用授权检查，待 `spawn_hardware_codec_toggle_op` 在 `runner_op_lock`
                // 内完成能力校验与运行器重建后按会话代次提交偏好，避免失败或 TOCTOU 丢失 `effective_fallback` / `negotiated`。
                ControlMessage::SetHardwareCodec { enabled } => ctx
                    .orchestrator
                    .authorize_hardware_codec_change(ctx.session_id, *enabled),
                _ => {
                    let mut inj = ctx
                        .injector_for_ctrl
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if is_interactive_input_msg {
                        input_attempt_seq = Some(ctx.input_uipi_blocked.begin_attempt());
                    }
                    let res =
                        ctx.orchestrator
                            .handle_control_message(ctx.session_id, &msg, &mut **inj);
                    if is_interactive_input_msg {
                        input_dispatched = inj.take_last_input_dispatched();
                    }
                    res
                }
            };
            match handle_res {
                Ok(()) => {
                    if is_uipi_recovery_candidate
                        && input_dispatched
                        && let Some(attempt_seq) = input_attempt_seq
                        && ctx.input_uipi_blocked.is_blocked()
                        && ctx.webrtc_slot.try_enqueue_or_p2p(
                            &ctx.peer_ctrl,
                            ControlMessage::SystemControlAck {
                                action: SystemControlKind::InputElevationRequired,
                                accepted: true,
                                detail: None,
                            },
                        )
                    {
                        let _ = ctx.input_uipi_blocked.record_recovered(attempt_seq);
                    }
                    if ctx.app.is_some() && matches!(&msg, ControlMessage::ClipboardUpdate(_)) {
                        let epoch = ctx.clip_gate.token();
                        if clip_writer
                            .as_ref()
                            .is_some_and(|(_, guard)| guard.token.is_cancelled())
                        {
                            let _ = clip_writer.take();
                        }
                        if clip_writer.is_none()
                            && let (Some(token), Some(clip)) = (epoch, ctx.clipboard.clone())
                        {
                            let writer = LatestClipboardWriter::default();
                            let handle = writer.spawn_worker(clip, token.clone());
                            clip_writer = Some((
                                writer,
                                nndesk_host_runtime::session_control::ClipWriterTaskGuard {
                                    handle,
                                    token,
                                },
                            ));
                        }
                    }
                    dispatch_authorized_side_effects(
                        &ctx,
                        clip_writer.as_ref().map(|(w, _)| w),
                        msg,
                        media_profile_transaction,
                        explicit_display_switch_revision,
                    );
                }
                Err(err) => {
                    debug!(session_id = %ctx.session_id, "处理控制消息被拒绝或失败：{err}");
                    if is_interactive_input_msg
                        && ctx.granted_mode == AccessMode::FullControl
                        && matches!(err, nndesk_session_core::AppError::PermissionDenied(_))
                        && let Some(attempt_seq) = input_attempt_seq
                        && !ctx.input_uipi_blocked.is_blocked()
                        && ctx.webrtc_slot.try_enqueue_or_p2p(
                            &ctx.peer_ctrl,
                            ControlMessage::SystemControlAck {
                                action: SystemControlKind::InputElevationRequired,
                                accepted: false,
                                detail: Some(err.to_string()),
                            },
                        )
                    {
                        let _ = ctx.input_uipi_blocked.record_blocked(attempt_seq);
                    } else if matches!(msg, ControlMessage::MobileViewportFitRequest { .. }) {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            ctx.webrtc_slot.send_control_prefer_p2p(
                                &ctx.peer_ctrl,
                                &ControlMessage::MobileViewportFitAck {
                                    active: false,
                                    user_overridden: false,
                                    detail: Some(err.to_string()),
                                },
                            ),
                        )
                        .await;
                    } else if let Some((action, request_seq)) = match &msg {
                        ControlMessage::TrackedSetPrivacyMode { request_seq, .. } => {
                            Some((SystemControlKind::PrivacyScreen, *request_seq))
                        }
                        ControlMessage::TrackedLockRemoteInput { request_seq, .. } => {
                            Some((SystemControlKind::LockRemoteInput, *request_seq))
                        }
                        _ => None,
                    } {
                        let owner = format!("host-session:{}", ctx.session_id.0);
                        send_system_control_ack_tracked(
                            &ctx.peer_ctrl,
                            &ctx.webrtc_slot,
                            &ctx.system_control,
                            &ctx.proactive_push_mailbox,
                            &ctx.security_ack_tx_lock,
                            TrackedSystemAckRequest {
                                action,
                                owner: Some(&owner),
                                request_seq,
                                accepted: false,
                                detail: Some(err.to_string()),
                            },
                        )
                        .await;
                    } else if let Some(action) = system_control_kind_for(&msg) {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            send_system_control_ack(
                                &ctx.peer_ctrl,
                                &ctx.webrtc_slot,
                                action,
                                false,
                                Some(err.to_string()),
                            ),
                        )
                        .await;
                    }
                }
            }
            if closing {
                handled_closing = true;
                break;
            }
        }
        drop(quic_reader_guard);
        drop(cursor_privacy_guard);
        drop(clip_writer);
        if let Some(app) = &ctx.app {
            if tokio::time::timeout(std::time::Duration::from_secs(2), app.shutdown())
                .await
                .is_err()
            {
                tracing::warn!("关闭单应用会话超时");
            }
            if let Err(error) = ctx
                .orchestrator
                .disconnect_session(
                    ctx.session_id,
                    "app control ended",
                    ShutdownDeadline::from_timeout(Duration::from_secs(2)),
                )
                .await
            {
                tracing::warn!(%error,"关闭应用连接失败");
            }
            ctx.reclaim_notify.cancel();
            let _ = ctx
                .recovery_watcher
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            let _ = ctx
                .fatal_watcher
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            return;
        }
        ctx.vclip_mount.withdraw();
        ctx.local_clip_shelf.clear_and_withdraw();

        cleanup_voice_state_on_disconnect(
            &ctx.cancel_ctrl,
            &ctx.voice_op_lock,
            &ctx.mic_passthrough_enabled,
            &ctx.voice_intercom_enabled,
            &ctx.mic_player,
            ctx.deps.audio_endpoint.as_ref(),
        )
        .await;

        if !handled_closing && ctx.granted_mode == AccessMode::FullControl {
            let mut inj = ctx
                .injector_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let _ = inj.release_all_modifiers();
        }
        let _ = ctx
            .orchestrator
            .disconnect_session(
                ctx.session_id,
                "control channel ended",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        restore_power_guard_bounded(ctx.power_guard.clone(), handled_closing).await;
        // 严格在 `disconnect_session` 与 `restore_power_guard_bounded(handled_closing)` 按序完成后再唤醒回收器，
        // 彻底根除 `RunningHostSession::shutdown` 抢跑消费 `viewport_fit_touched` / `display_mode_modified` 的竞态。
        ctx.reclaim_notify.cancel();
        let _ = ctx
            .recovery_watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let _ = ctx
            .fatal_watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
    })
}
