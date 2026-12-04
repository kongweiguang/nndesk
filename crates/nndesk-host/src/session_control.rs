//! 无头被控端单会话 Plane 0 非阻塞控制消息分发执行器。
//!
//! @author kongweiguang

#[path = "session_control_guard.rs"]
mod guard_ops;

use guard_ops::try_intercept_blocking_display_msg;
pub(crate) use guard_ops::{
    SessionControlState, enforce_software_codec_clamp, restore_system_control_bounded,
    spawn_clipboard_tx_task,
};

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    CodecCapabilities, ControlMessage, HostSessionOrchestrator, ShutdownDeadline,
    ports::{
        media::{AudioPlayer, CursorInfo, EncodedFrame, EncoderConfig, InputInjector},
        system::{ClipboardPort, HostPowerControlPort},
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, SessionId, VideoCodecKind};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_media::HostMediaRunner;
use nndesk_protocol::SystemControlKind;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    session_control_os::{
        OS_CONTROL_OP_TIMEOUT, new_async_op_lock, spawn_bounded_system_ack_op,
        spawn_list_display_modes_op, spawn_list_installed_apps_op, spawn_privacy_mode_op,
        spawn_set_display_mode_op, spawn_set_display_scale_op,
    },
    session_media_reconfig::{
        spawn_hardware_codec_toggle_op, spawn_hot_profile_update_op, spawn_mic_passthrough_op,
        spawn_subscribe_display_op, spawn_unsubscribe_display_op,
    },
    session_pumps::{SessionPumpDeps, subordinate::SubordinateDisplayMap},
    shared_peer::now_unix_us,
};

/// Plane 0 控制消息接收任务所需聚合参数。
pub(crate) struct ControlRxArgs {
    pub(crate) deps: SessionPumpDeps,
    pub(crate) peer: Arc<IrohPeerTransport>,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) clipboard: Option<Arc<SystemClipboardPort>>,
    pub(crate) clipboard_sync_enabled: Arc<AtomicBool>,
    pub(crate) audio_enabled: Arc<AtomicBool>,
    pub(crate) selected_output_device: Arc<Mutex<Option<String>>>,
    pub(crate) selected_input_device: Arc<Mutex<Option<String>>>,
    pub(crate) audio_notify: Arc<Notify>,
    pub(crate) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(crate) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(crate) control_state: Arc<SessionControlState>,
    pub(crate) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(crate) subordinate_runners: SubordinateDisplayMap,
    pub(crate) runner_bridge_cancel: Arc<Mutex<CancellationToken>>,
    pub(crate) video_tx: mpsc::Sender<EncodedFrame>,
    pub(crate) cursor_tx: mpsc::Sender<CursorInfo>,
    pub(crate) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) abr: Arc<Mutex<AbrController>>,
    pub(crate) active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub(crate) active_codec: Arc<Mutex<VideoCodecKind>>,
    pub(crate) peer_capabilities: CodecCapabilities,
    pub(crate) session_id: SessionId,
    pub(crate) granted_mode: AccessMode,
    pub(crate) video_free: bool,
    pub(crate) cancel: CancellationToken,
}

/// 供非阻塞 Plane 0 循环与独立有界后台任务共享的控制上下文。
pub(crate) struct ControlContext {
    pub(crate) deps: SessionPumpDeps,
    pub(crate) peer: Arc<IrohPeerTransport>,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) clipboard: Option<Arc<SystemClipboardPort>>,
    pub(crate) clipboard_sync_enabled: Arc<AtomicBool>,
    pub(crate) audio_enabled: Arc<AtomicBool>,
    pub(crate) selected_output_device: Arc<Mutex<Option<String>>>,
    pub(crate) selected_input_device: Arc<Mutex<Option<String>>>,
    pub(crate) audio_notify: Arc<Notify>,
    pub(crate) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(crate) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(crate) control_state: Arc<SessionControlState>,
    pub(crate) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(crate) subordinate_runners: SubordinateDisplayMap,
    pub(crate) runner_bridge_cancel: Arc<Mutex<CancellationToken>>,
    pub(crate) video_tx: mpsc::Sender<EncodedFrame>,
    pub(crate) cursor_tx: mpsc::Sender<CursorInfo>,
    pub(crate) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) abr: Arc<Mutex<AbrController>>,
    pub(crate) active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub(crate) active_codec: Arc<Mutex<VideoCodecKind>>,
    pub(crate) peer_capabilities: CodecCapabilities,
    pub(crate) session_id: SessionId,
    pub(crate) granted_mode: AccessMode,
    pub(crate) video_free: bool,
    pub(crate) cancel: CancellationToken,
    pub(crate) display_op_lock: AsyncMutex<()>,
    pub(crate) runner_op_lock: AsyncMutex<()>,
}

impl From<ControlRxArgs> for ControlContext {
    fn from(args: ControlRxArgs) -> Self {
        if !args
            .control_state
            .prefer_hardware_codec
            .load(Ordering::SeqCst)
        {
            let _ = args
                .orchestrator
                .set_session_hardware_codec(args.session_id, false);
        }
        Self {
            deps: args.deps,
            peer: args.peer,
            orchestrator: args.orchestrator,
            clipboard: args.clipboard,
            clipboard_sync_enabled: args.clipboard_sync_enabled,
            audio_enabled: args.audio_enabled,
            selected_output_device: args.selected_output_device,
            selected_input_device: args.selected_input_device,
            audio_notify: args.audio_notify,
            mic_passthrough_enabled: args.mic_passthrough_enabled,
            mic_player: args.mic_player,
            control_state: args.control_state,
            system_control: args.system_control,
            media_runner: args.media_runner,
            subordinate_runners: args.subordinate_runners,
            runner_bridge_cancel: args.runner_bridge_cancel,
            video_tx: args.video_tx,
            cursor_tx: args.cursor_tx,
            injector: args.injector,
            abr: args.abr,
            active_enc_cfg: args.active_enc_cfg,
            active_codec: args.active_codec,
            peer_capabilities: args.peer_capabilities,
            session_id: args.session_id,
            granted_mode: args.granted_mode,
            video_free: args.video_free,
            cancel: args.cancel,
            display_op_lock: new_async_op_lock(),
            runner_op_lock: new_async_op_lock(),
        }
    }
}

/// 生成单会话 Plane 0 非阻塞可靠控制消息接收任务。
pub(crate) fn spawn_control_rx_task(args: ControlRxArgs) -> JoinHandle<()> {
    let ctx = Arc::new(ControlContext::from(args));
    tokio::spawn(async move {
        let mut handled_closing = false;
        loop {
            let msg = tokio::select! {
                _ = ctx.cancel.cancelled() => break,
                received = ctx.peer.recv_control() => match received {
                    Ok(Some(msg)) => msg,
                    Ok(None) | Err(_) => break,
                }
            };

            if let ControlMessage::Ping { seq, client_ts_us } = msg {
                let _ = ctx
                    .peer
                    .send_control(&ControlMessage::Pong {
                        seq,
                        client_ts_us,
                        host_rx_us: now_unix_us(),
                    })
                    .await;
                continue;
            }

            if try_intercept_blocking_display_msg(&ctx, &msg).await {
                continue;
            }

            let closing = matches!(msg, ControlMessage::SessionClosing { .. });
            let handle_res = {
                let mut inj = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
                ctx.orchestrator
                    .handle_control_message(ctx.session_id, &msg, &mut **inj)
            };
            if let Err(err) = handle_res {
                debug!(session_id = %ctx.session_id, "控制消息处理被拒绝或失败：{err}");
                if let Some(kind) = system_control_kind_for(&msg) {
                    send_system_control_ack(&ctx.peer, kind, false, Some(err.to_string())).await;
                }
                if closing {
                    handled_closing = true;
                    break;
                }
                continue;
            }

            dispatch_authorized_control_side_effects(&ctx, msg);

            if closing {
                handled_closing = true;
                break;
            }
        }

        let was_mic = ctx.mic_passthrough_enabled.swap(false, Ordering::SeqCst);
        *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
        if was_mic && let Some(ref ep) = ctx.deps.audio_endpoint {
            let _ = ep.restore_original_default_mic();
        }

        if !handled_closing && ctx.granted_mode == AccessMode::FullControl {
            let mut inj = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
            let _ = inj.release_all_modifiers();
        }
        restore_system_control_bounded(
            Arc::clone(&ctx.system_control),
            Arc::clone(&ctx.control_state),
        )
        .await;

        let _ = ctx
            .orchestrator
            .disconnect_session(
                ctx.session_id,
                "control channel ended",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        ctx.cancel.cancel();
        ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
        *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
    })
}

fn system_control_kind_for(msg: &ControlMessage) -> Option<SystemControlKind> {
    match msg {
        ControlMessage::PrivacyScreen { .. } | ControlMessage::SetPrivacyMode { .. } => {
            Some(SystemControlKind::PrivacyScreen)
        }
        ControlMessage::LockRemoteInput { .. } => Some(SystemControlKind::LockRemoteInput),
        ControlMessage::MuteHostAudio { .. } => Some(SystemControlKind::MuteHostAudio),
        ControlMessage::RequestVirtualDisplay { .. }
        | ControlMessage::AttachVirtualDisplay { .. }
        | ControlMessage::DetachVirtualDisplay { .. } => Some(SystemControlKind::VirtualDisplay),
        ControlMessage::RestoreDisplays => Some(SystemControlKind::RestoreDisplays),
        ControlMessage::PowerAction(action) => Some(SystemControlKind::PowerAction(*action)),
        ControlMessage::SetMicPassthrough { .. } => Some(SystemControlKind::MicPassthrough),
        ControlMessage::SetDisplayMode { .. } => Some(SystemControlKind::DisplayMode),
        ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
            Some(SystemControlKind::DisplayScale)
        }
        ControlMessage::LaunchRemoteApp { .. } => Some(SystemControlKind::LaunchApp),
        ControlMessage::SetHardwareCodec { .. } => Some(SystemControlKind::HardwareCodec),
        _ => None,
    }
}

pub(crate) async fn send_system_control_ack(
    peer: &IrohPeerTransport,
    action: SystemControlKind,
    accepted: bool,
    detail: Option<String>,
) {
    let _ = peer
        .send_control(&ControlMessage::SystemControlAck {
            action,
            accepted,
            detail,
        })
        .await;
}

fn dispatch_authorized_control_side_effects(ctx: &Arc<ControlContext>, msg: ControlMessage) {
    match msg {
        ControlMessage::RequestIdr { display_id, .. } => {
            let hit_sub = ctx.subordinate_runners.request_idr_for(display_id);
            let active_id = ctx.orchestrator.active_display_id(ctx.session_id);
            if (!hit_sub || active_id == Some(display_id))
                && let Some(runner) = ctx
                    .media_runner
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                runner.request_idr();
            }
        }
        ControlMessage::UpdateProfile(profile) if !ctx.video_free && profile.validate().is_ok() => {
            spawn_hot_profile_update_op(Arc::clone(ctx), profile);
        }
        ControlMessage::SwitchDisplay { display_id } if !ctx.video_free => {
            let c_switch = Arc::clone(ctx);
            tokio::spawn(async move {
                c_switch
                    .subordinate_runners
                    .unsubscribe_display(display_id)
                    .await;
                if let Some(runner) = c_switch
                    .media_runner
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                {
                    let _ = runner.switch_display(display_id);
                    runner.request_idr();
                }
            });
        }
        ControlMessage::SubscribeDisplay {
            display_id,
            profile,
        } if !ctx.video_free => {
            spawn_subscribe_display_op(Arc::clone(ctx), display_id, profile);
        }
        ControlMessage::UnsubscribeDisplay { display_id } => {
            spawn_unsubscribe_display_op(Arc::clone(ctx), display_id);
        }
        ControlMessage::SetRestoreHostAudio {
            restore_on_disconnect,
        } if ctx.granted_mode == AccessMode::FullControl => {
            ctx.control_state
                .restore_host_audio_on_disconnect
                .store(restore_on_disconnect, Ordering::SeqCst);
        }
        ControlMessage::SelectAudioOutputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id;
            ctx.audio_notify.notify_waiters();
        }
        ControlMessage::SelectAudioInputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_input_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id.clone();
            if ctx.mic_passthrough_enabled.load(Ordering::Relaxed)
                && let Some(ref ep) = ctx.deps.audio_endpoint
            {
                let _ = ep.activate_virtual_mic_as_default(device_id.as_deref());
            }
        }
        ControlMessage::SetHardwareCodec { enabled } if !ctx.video_free => {
            spawn_hardware_codec_toggle_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::SetMicPassthrough { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            spawn_mic_passthrough_op(Arc::clone(ctx), enabled);
        }
        ControlMessage::ClipboardUpdate(payload)
            if ctx.granted_mode == AccessMode::FullControl
                && ctx.clipboard_sync_enabled.load(Ordering::SeqCst) =>
        {
            if let Some(clip) = ctx.clipboard.clone() {
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(OS_CONTROL_OP_TIMEOUT, clip.write(&payload)).await;
                });
            }
        }
        ControlMessage::PowerAction(action) if ctx.granted_mode == AccessMode::FullControl => {
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::PowerAction(action),
                "执行远端电源或安全控制动作",
                None,
                move || control.execute_power_action(action),
            );
        }
        ControlMessage::LockRemoteInput { locked }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            let flag = Some((Arc::clone(&ctx.control_state.input_locked_active), locked));
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::LockRemoteInput,
                "切换远端物理键鼠锁定状态",
                flag,
                move || control.set_input_locked(locked),
            );
        }
        ControlMessage::PrivacyScreen { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            let flag = Some((
                Arc::clone(&ctx.control_state.privacy_screen_active),
                enabled,
            ));
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::PrivacyScreen,
                "切换远端隐私黑屏",
                flag,
                move || control.set_privacy_screen(enabled),
            );
        }
        ControlMessage::SetPrivacyMode { mode } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_privacy_mode_op(Arc::clone(ctx), mode);
        }
        ControlMessage::MuteHostAudio { muted } if ctx.granted_mode == AccessMode::FullControl => {
            let flag = Some((Arc::clone(&ctx.control_state.host_muted_touched), true));
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::MuteHostAudio,
                "切换被控端物理扬声器静音",
                flag,
                move || control.set_host_audio_muted(muted),
            );
        }
        ControlMessage::ListDisplayModes { display_id } => {
            spawn_list_display_modes_op(Arc::clone(ctx), display_id);
        }
        ControlMessage::SetDisplayMode {
            display_id,
            width,
            height,
            refresh_hz,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_set_display_mode_op(Arc::clone(ctx), display_id, width, height, refresh_hz);
        }
        ControlMessage::SetDisplayScale {
            display_id,
            scale_percent,
        }
        | ControlMessage::SetDisplayDpiScale {
            display_id,
            scale_percent,
        } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_set_display_scale_op(Arc::clone(ctx), display_id, scale_percent);
        }
        ControlMessage::ListInstalledApps => {
            spawn_list_installed_apps_op(Arc::clone(ctx));
        }
        ControlMessage::LaunchRemoteApp {
            name,
            executable_path,
            args,
        } if ctx.granted_mode == AccessMode::FullControl => {
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::LaunchApp,
                "远程启动桌面应用",
                None,
                move || control.launch_remote_app(&name, &executable_path, &args),
            );
        }
        _ => {}
    }
}
