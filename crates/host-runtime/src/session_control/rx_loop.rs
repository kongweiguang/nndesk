//! 无头被控端单会话 Plane 0 非阻塞可靠控制消息接收主循环（`session_control` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_proto::AccessMode;
use nndesk_proto::SystemControlKind;
use nndesk_session_core::{
    ControlMessage, ShutdownDeadline, is_uipi_recovery_candidate_reliable_event,
    ports::transport::PeerTransport,
};
use tokio::{sync::mpsc, task::JoinHandle};
use tracing::debug;

use super::{
    ack::{TrackedSystemAckRequest, send_system_control_ack_tracked, system_control_kind_for},
    context::{
        AbortOnDrop, ClipWriterTaskGuard, ControlContext, ControlRxArgs,
        HOST_CLIPBOARD_BEFORE_INPUT_WAIT, is_keyboard_injection_message,
        spawn_cursor_privacy_watch,
    },
    dispatch::dispatch_authorized_control_side_effects,
    guard_ops::{
        HostLatestClipboardWriter, barrier_host_clipboard_before_paste,
        restore_system_control_bounded, try_intercept_blocking_display_msg,
    },
    proactive_push,
};
use crate::{
    host_net_diag::{DiagProbeReplyArgs, reply_diag_probe_request},
    session_media_reconfig::{
        cleanup_voice_state_on_disconnect, spawn_primary_encoder_recovery_watcher,
    },
    shared_peer::now_unix_us,
};

/// 生成单会话 Plane 0 非阻塞可靠控制消息接收任务。
/// 在显示操作快速路径前按握手用途过滤，避免绕过应用层权限。
pub(crate) fn spawn_control_rx_task(mut args: ControlRxArgs) -> JoinHandle<()> {
    let mut webrtc_ctrl_rx = std::mem::replace(&mut args.webrtc_ctrl_rx, mpsc::channel(1).1);
    let primary_recovery_rx = args.primary_recovery_rx.take();
    let ctx = Arc::new(ControlContext::from(args));
    let cursor_privacy_guard =
        (!ctx.video_free).then(|| AbortOnDrop(spawn_cursor_privacy_watch(Arc::clone(&ctx))));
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
            .unwrap_or_else(|p| p.into_inner()) = Some(AbortOnDrop(handle));
    }
    tokio::spawn(async move {
        let _push_guard = push_guard;
        let _push_worker = push_worker;
        let cursor_privacy_guard = cursor_privacy_guard;
        let mut clip_writer = if ctx.app.is_none() {
            ctx.clipboard.clone().map(|clip| {
                let token = ctx.cancel.child_token();
                let writer = HostLatestClipboardWriter::default();
                let handle = writer.spawn_worker(clip, token.clone());
                (writer, ClipWriterTaskGuard { handle, token })
            })
        } else {
            None
        };
        // 独立单所有权 QUIC Plane 0 读取任务：避免非取消安全的 `recv_control()` 在 `select!` 中被 WebRTC 帧打断破坏帧边界。
        let (quic_ctrl_tx, mut quic_ctrl_rx) = mpsc::channel::<ControlMessage>(256);
        let peer_quic_reader = Arc::clone(&ctx.peer);
        let quic_reader_guard = AbortOnDrop(tokio::spawn(async move {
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
                _ = ctx.cancel.cancelled() => break,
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

            if !ctx.peer.connection_purpose().allows_host_control(&msg) {
                continue;
            }
            if let ControlMessage::Ping { seq, client_ts_us } = msg {
                let _ = ctx.webrtc_slot.try_enqueue_or_p2p(
                    &ctx.peer,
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
                    &ctx.peer,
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
            // 剪贴板写入落盘即可以严格先后次序注入粘贴，而同流其他消息（Ping/SessionClosing）仍保持非阻塞。
            if ctx.granted_mode == AccessMode::FullControl
                && is_keyboard_injection_message(&msg)
                && let Some((writer, _)) = clip_writer.as_ref()
                && !barrier_host_clipboard_before_paste(
                    writer,
                    &ctx.cancel,
                    HOST_CLIPBOARD_BEFORE_INPUT_WAIT,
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
                    let mut inj = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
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
            if let Err(err) = handle_res {
                debug!(session_id = %ctx.session_id, "控制消息处理被拒绝或失败：{err}");
                if is_interactive_input_msg
                    && ctx.granted_mode == AccessMode::FullControl
                    && matches!(err, nndesk_session_core::AppError::PermissionDenied(_))
                    && let Some(attempt_seq) = input_attempt_seq
                    && !ctx.input_uipi_blocked.is_blocked()
                    && ctx.webrtc_slot.try_enqueue_or_p2p(
                        &ctx.peer,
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
                            &ctx.peer,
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
                        &ctx.peer,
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
                } else if let Some(kind) = system_control_kind_for(&msg) {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        super::ack::send_system_control_ack(
                            &ctx.peer,
                            &ctx.webrtc_slot,
                            kind,
                            false,
                            Some(err.to_string()),
                        ),
                    )
                    .await;
                }
                if closing {
                    handled_closing = true;
                    break;
                }
                continue;
            }
            if is_uipi_recovery_candidate
                && input_dispatched
                && let Some(attempt_seq) = input_attempt_seq
                && ctx.input_uipi_blocked.is_blocked()
                && ctx.webrtc_slot.try_enqueue_or_p2p(
                    &ctx.peer,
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
                    let writer = HostLatestClipboardWriter::default();
                    let handle = writer.spawn_worker(clip, token.clone());
                    clip_writer = Some((writer, ClipWriterTaskGuard { handle, token }));
                }
            }
            dispatch_authorized_control_side_effects(
                &ctx,
                clip_writer.as_ref().map(|(w, _)| w),
                msg,
                media_profile_transaction,
                explicit_display_switch_revision,
            );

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
        let _ = ctx.virtual_clip_shelf.clear_and_withdraw();

        cleanup_voice_state_on_disconnect(
            &ctx.cancel,
            &ctx.voice_op_lock,
            &ctx.mic_passthrough_enabled,
            &ctx.voice_intercom_enabled,
            &ctx.mic_player,
            ctx.deps.audio_endpoint.as_ref(),
        )
        .await;

        if !handled_closing && ctx.granted_mode == AccessMode::FullControl {
            let mut inj = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
            let _ = inj.release_all_modifiers();
        }
        // 必须先 `disconnect_session` 释放虚拟屏/超级屏并重新点亮物理显示器，再还原物理屏原始分辨率与 DPI，
        // 避免超级屏停用物理屏期间 `ChangeDisplaySettingsExW` / CCD 还原失败导致原分辨率永久残留。
        let _ = ctx
            .orchestrator
            .disconnect_session(
                ctx.session_id,
                "control channel ended",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;

        restore_system_control_bounded(
            Arc::clone(&ctx.system_control),
            Arc::clone(&ctx.control_state),
            handled_closing,
        )
        .await;
        // 严格在释放超级屏并按 `handled_closing` 恢复状态后再唤醒回收器，杜绝 `shutdown()` 抢跑破坏恢复时序与重连宽限期。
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
