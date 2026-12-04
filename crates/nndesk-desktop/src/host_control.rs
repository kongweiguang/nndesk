//! 被控端单会话 Plane 0 非阻塞控制消息接收与分发执行器。
//!
//! @author kongweiguang

#[path = "host_control_guard.rs"]
mod guard_ops;
#[path = "host_control_media.rs"]
pub(crate) mod media_ops;

pub use guard_ops::HostPowerSessionGuard;
use guard_ops::try_intercept_blocking_display_msg;
pub(crate) use guard_ops::{
    build_clamped_stream_profile, enforce_software_codec_clamp, restore_power_guard_bounded,
};

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crossbeam_channel::Receiver;
use nndesk_application::{
    CodecCapabilities, ControlMessage, HostSessionOrchestrator, ShutdownDeadline,
    SystemControlKind,
    ports::{
        media::{AudioPlayer, CursorInfo, EncodedFrame, EncoderConfig, InputInjector},
        system::{ClipboardPort, HostPowerControlPort},
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, ChromaSubsampling, ColorDepth, SessionId, VideoCodecKind};
use nndesk_media::HostMediaRunner;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use media_ops::{
    spawn_hardware_codec_toggle_op, spawn_hot_profile_update_op, spawn_mic_passthrough_op,
    spawn_subscribe_display_op, spawn_unsubscribe_display_op,
};

use crate::{
    host_control_os::{
        OS_CONTROL_OP_TIMEOUT, spawn_bounded_system_ack_op, spawn_list_display_modes_op,
        spawn_list_installed_apps_op, spawn_privacy_mode_op, spawn_set_display_mode_op,
        spawn_set_display_scale_op,
    },
    host_pumps::subordinate::SubordinateDisplayMap,
    host_service::HostRuntimeDeps,
    shared_peer::now_unix_us,
};

/// Plane 0 控制流接收泵构造参数。
pub(crate) struct ControlRxArgs {
    pub deps: HostRuntimeDeps,
    pub peer_ctrl: Arc<IrohPeerTransport>,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub power_guard: HostPowerSessionGuard,
    pub runner_for_ctrl: Arc<Mutex<Option<HostMediaRunner>>>,
    pub subordinate_runners: SubordinateDisplayMap,
    pub encoded_rx_slot: Arc<Mutex<Receiver<EncodedFrame>>>,
    pub cursor_rx_slot: Arc<Mutex<Receiver<CursorInfo>>>,
    pub injector_for_ctrl: Arc<Mutex<Box<dyn InputInjector>>>,
    pub abr_for_ctrl: Arc<Mutex<AbrController>>,
    pub cfg_for_ctrl: Arc<Mutex<EncoderConfig>>,
    pub active_codec: Arc<Mutex<VideoCodecKind>>,
    pub audio_enabled: Arc<AtomicBool>,
    pub selected_output_device: Arc<Mutex<Option<String>>>,
    pub selected_input_device: Arc<Mutex<Option<String>>>,
    pub audio_rebind_notify: Arc<Notify>,
    pub clipboard_sync: Arc<AtomicBool>,
    pub mic_passthrough_enabled: Arc<AtomicBool>,
    pub mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub peer_capabilities: CodecCapabilities,
    pub session_id: SessionId,
    pub granted_mode: AccessMode,
    pub video_free: bool,
    pub cancel_ctrl: CancellationToken,
}

/// 供非阻塞 Plane 0 循环与独立有界 OS/媒体后台任务共享的控制上下文。
pub(crate) struct ControlRxContext {
    pub deps: HostRuntimeDeps,
    pub peer_ctrl: Arc<IrohPeerTransport>,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub power_guard: HostPowerSessionGuard,
    pub runner_for_ctrl: Arc<Mutex<Option<HostMediaRunner>>>,
    pub subordinate_runners: SubordinateDisplayMap,
    pub encoded_rx_slot: Arc<Mutex<Receiver<EncodedFrame>>>,
    pub cursor_rx_slot: Arc<Mutex<Receiver<CursorInfo>>>,
    pub injector_for_ctrl: Arc<Mutex<Box<dyn InputInjector>>>,
    pub abr_for_ctrl: Arc<Mutex<AbrController>>,
    pub cfg_for_ctrl: Arc<Mutex<EncoderConfig>>,
    pub active_codec: Arc<Mutex<VideoCodecKind>>,
    pub prefer_hardware_codec: Arc<AtomicBool>,
    pub saved_hw_format: Mutex<Option<(VideoCodecKind, ChromaSubsampling, ColorDepth)>>,
    pub audio_enabled: Arc<AtomicBool>,
    pub selected_output_device: Arc<Mutex<Option<String>>>,
    pub selected_input_device: Arc<Mutex<Option<String>>>,
    pub audio_rebind_notify: Arc<Notify>,
    pub clipboard_sync: Arc<AtomicBool>,
    pub mic_passthrough_enabled: Arc<AtomicBool>,
    pub mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub peer_capabilities: CodecCapabilities,
    pub session_id: SessionId,
    pub granted_mode: AccessMode,
    pub video_free: bool,
    pub cancel_ctrl: CancellationToken,
    pub display_op_lock: AsyncMutex<()>,
    pub runner_op_lock: AsyncMutex<()>,
}

impl From<ControlRxArgs> for ControlRxContext {
    fn from(args: ControlRxArgs) -> Self {
        let prefer_hw = args.deps.prefer_hardware_encoder;
        if !prefer_hw {
            let _ = args
                .orchestrator
                .set_session_hardware_codec(args.session_id, false);
        }
        Self {
            deps: args.deps,
            peer_ctrl: args.peer_ctrl,
            orchestrator: args.orchestrator,
            clipboard: args.clipboard,
            system_control: args.system_control,
            power_guard: args.power_guard,
            runner_for_ctrl: args.runner_for_ctrl,
            subordinate_runners: args.subordinate_runners,
            encoded_rx_slot: args.encoded_rx_slot,
            cursor_rx_slot: args.cursor_rx_slot,
            injector_for_ctrl: args.injector_for_ctrl,
            abr_for_ctrl: args.abr_for_ctrl,
            cfg_for_ctrl: args.cfg_for_ctrl,
            active_codec: args.active_codec,
            prefer_hardware_codec: Arc::new(AtomicBool::new(prefer_hw)),
            saved_hw_format: Mutex::new(None),
            audio_enabled: args.audio_enabled,
            selected_output_device: args.selected_output_device,
            selected_input_device: args.selected_input_device,
            audio_rebind_notify: args.audio_rebind_notify,
            clipboard_sync: args.clipboard_sync,
            mic_passthrough_enabled: args.mic_passthrough_enabled,
            mic_player: args.mic_player,
            peer_capabilities: args.peer_capabilities,
            session_id: args.session_id,
            granted_mode: args.granted_mode,
            video_free: args.video_free,
            cancel_ctrl: args.cancel_ctrl,
            display_op_lock: AsyncMutex::new(()),
            runner_op_lock: AsyncMutex::new(()),
        }
    }
}

/// 生成单会话 Plane 0 非阻塞控制消息接收任务。
pub(crate) fn spawn_control_rx_task(args: ControlRxArgs) -> JoinHandle<()> {
    let ctx = Arc::new(ControlRxContext::from(args));
    tokio::spawn(async move {
        let mut handled_closing = false;
        loop {
            let msg = tokio::select! {
                _ = ctx.cancel_ctrl.cancelled() => break,
                received = ctx.peer_ctrl.recv_control() => match received {
                    Ok(Some(msg)) => msg,
                    Ok(None) | Err(_) => break,
                }
            };

            if let ControlMessage::Ping { seq, client_ts_us } = msg {
                let _ = ctx
                    .peer_ctrl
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
                let mut inj = ctx
                    .injector_for_ctrl
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                ctx.orchestrator
                    .handle_control_message(ctx.session_id, &msg, &mut **inj)
            };
            match handle_res {
                Ok(()) => dispatch_authorized_side_effects(&ctx, msg),
                Err(err) => {
                    debug!(session_id = %ctx.session_id, "处理控制消息被拒绝或失败：{err}");
                    if let Some(action) = system_control_kind_for(&msg) {
                        send_system_control_ack(
                            &ctx.peer_ctrl,
                            action,
                            false,
                            Some(err.to_string()),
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

        let was_mic_active = ctx.mic_passthrough_enabled.swap(false, Ordering::SeqCst);
        *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
        if was_mic_active && let Some(ref ep) = ctx.deps.audio_endpoint {
            let _ = ep.restore_original_default_mic();
        }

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
        restore_power_guard_bounded(ctx.power_guard.clone()).await;
        ctx.cancel_ctrl.cancel();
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

/// 向主控端发送权威 `ControlMessage::SystemControlAck`。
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

fn dispatch_authorized_side_effects(ctx: &Arc<ControlRxContext>, msg: ControlMessage) {
    match msg {
        ControlMessage::RequestIdr { display_id, .. } => {
            let hit_sub = ctx.subordinate_runners.request_idr_for(display_id);
            let active_id = ctx.orchestrator.active_display_id(ctx.session_id);
            if (!hit_sub || active_id == Some(display_id))
                && let Some(runner) = ctx
                    .runner_for_ctrl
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
                    .runner_for_ctrl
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
            ctx.power_guard
                .set_restore_host_audio_on_disconnect(restore_on_disconnect);
        }
        ControlMessage::SelectAudioOutputDevice { device_id }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            *ctx.selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = device_id;
            ctx.audio_rebind_notify.notify_one();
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
                && ctx.clipboard_sync.load(Ordering::Relaxed) =>
        {
            if let Some(clip) = ctx.clipboard.clone() {
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(OS_CONTROL_OP_TIMEOUT, clip.write(&payload)).await;
                });
            }
        }
        ControlMessage::PowerAction(action) if ctx.granted_mode == AccessMode::FullControl => {
            let sys = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::PowerAction(action),
                "执行远端电源或安全组合键",
                move || sys.execute_power_action(action),
                |_| {},
            );
        }
        ControlMessage::LockRemoteInput { locked }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            let sys = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::LockRemoteInput,
                "切换远端物理键鼠锁定状态",
                move || sys.set_input_locked(locked),
                move |guard| guard.mark_input_locked(locked),
            );
        }
        ControlMessage::PrivacyScreen { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            let sys = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::PrivacyScreen,
                "切换远端隐私防窥黑屏",
                move || sys.set_privacy_screen(enabled),
                move |guard| guard.mark_privacy_screen(enabled),
            );
        }
        ControlMessage::SetPrivacyMode { mode } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_privacy_mode_op(Arc::clone(ctx), mode);
        }
        ControlMessage::MuteHostAudio { muted } if ctx.granted_mode == AccessMode::FullControl => {
            let sys = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::MuteHostAudio,
                "切换被控端物理扬声器静音",
                move || sys.set_host_audio_muted(muted),
                |guard| guard.mark_host_muted(true),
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
            let sys = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::LaunchApp,
                "远程启动桌面应用",
                move || sys.launch_remote_app(&name, &executable_path, &args),
                |_| {},
            );
        }
        _ => {}
    }
}
