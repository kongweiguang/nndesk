//! 被控端单会话 Plane 0 非阻塞控制消息接收与精准状态恢复执行器：
//! - Plane 0 接收循环绝不直接 `await spawn_blocking(...)`，所有慢 OS 系统控制、虚拟屏、分辨率/缩放、
//!   应用查询/启动、反向麦克风与编码器热重建均通过 `host_control_os` 派发至 6 秒有界后台任务，确保键鼠与 Ping/Pong 零阻塞；
//! - `HostPowerSessionGuard` 按原子脏标记在退出时精准恢复输入锁、隐私模式、预会话宿主静音与显示设置，
//!   绝不误取消宿主机原本的静音状态或产生多余 OS 副作用。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crossbeam_channel::Receiver;
use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, HostSessionOrchestrator, ShutdownDeadline,
    StreamNegotiation, SystemControlKind,
    ports::{
        media::{AudioPlayer, CursorInfo, EncodedFrame, EncoderConfig, InputInjector},
        system::{ClipboardPort, HostPowerControlPort},
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, PrivacyScreenMode, SessionId, StreamProfile, VideoCodecKind};
use nndesk_media::HostMediaRunner;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    host_control_os::{
        OS_CONTROL_OP_TIMEOUT, spawn_bounded_system_ack_op, spawn_hardware_codec_toggle_op,
        spawn_hot_profile_update_op, spawn_list_display_modes_op, spawn_list_installed_apps_op,
        spawn_mic_passthrough_op, spawn_privacy_mode_op, spawn_restore_displays_op,
        spawn_set_display_mode_op, spawn_set_display_scale_op, spawn_virtual_display_op,
    },
    host_service::HostRuntimeDeps,
    shared_peer::now_unix_us,
};

/// 会话退出时按脏标记兜底恢复宿主机系统状态的有界超时。
const CONTROL_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

/// 单会话系统安全与音频覆盖守卫：按原子脏标记追踪本会话实际改动过的状态，
/// 断开或退出时仅精准还原被本会话修改过的项目，杜绝误改宿主机原有静音或显示配置。
#[derive(Clone)]
pub struct HostPowerSessionGuard {
    power: Arc<dyn HostPowerControlPort>,
    privacy_screen_active: Arc<AtomicBool>,
    host_muted_touched: Arc<AtomicBool>,
    restore_host_audio_on_disconnect: Arc<AtomicBool>,
    display_mode_modified: Arc<AtomicBool>,
    input_locked_active: Arc<AtomicBool>,
}

impl HostPowerSessionGuard {
    /// 绑定跨平台 `HostPowerControlPort` 创建空白守卫（默认全部脏标记为 `false`，断线恢复宿主音频为 `true`）。
    pub fn new(power: Arc<dyn HostPowerControlPort>) -> Self {
        Self {
            power,
            privacy_screen_active: Arc::new(AtomicBool::new(false)),
            host_muted_touched: Arc::new(AtomicBool::new(false)),
            restore_host_audio_on_disconnect: Arc::new(AtomicBool::new(true)),
            display_mode_modified: Arc::new(AtomicBool::new(false)),
            input_locked_active: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 标记当前会话是否处于远端物理键鼠锁定状态。
    pub fn mark_input_locked(&self, locked: bool) {
        self.input_locked_active.store(locked, Ordering::SeqCst);
    }

    /// 标记当前会话是否开启了非 `Off` 的隐私防窥模式。
    pub fn mark_privacy_screen(&self, active: bool) {
        self.privacy_screen_active.store(active, Ordering::SeqCst);
    }

    /// 标记当前会话是否修改过宿主机外放静音状态。
    pub fn mark_host_muted(&self, touched: bool) {
        self.host_muted_touched.store(touched, Ordering::SeqCst);
    }

    /// 更新会话断开时是否自动还原宿主机预会话音频静音状态的策略开关。
    pub fn set_restore_host_audio_on_disconnect(&self, restore: bool) {
        self.restore_host_audio_on_disconnect
            .store(restore, Ordering::SeqCst);
    }

    /// 标记当前会话是否调整过宿主机显示器分辨率或 DPI 缩放。
    pub fn mark_display_mode_modified(&self, modified: bool) {
        self.display_mode_modified.store(modified, Ordering::SeqCst);
    }

    /// 立即恢复本会话期间修改过的物理显示器分辨率与系统 DPI 缩放，并在成功后清除脏标记以避免退出时重复还原。
    pub fn restore_display_settings_now(&self) -> Result<(), AppError> {
        let res = self.power.restore_display_settings();
        if res.is_ok() {
            self.display_mode_modified.store(false, Ordering::SeqCst);
        }
        res
    }

    /// 检查当前守卫是否存在需要执行 OS 清理的脏状态，供异步退出路径跳过无效阻塞线程派发。
    pub fn has_pending_restore(&self) -> bool {
        self.input_locked_active.load(Ordering::SeqCst)
            || self.privacy_screen_active.load(Ordering::SeqCst)
            || (self.host_muted_touched.load(Ordering::SeqCst)
                && self.restore_host_audio_on_disconnect.load(Ordering::SeqCst))
            || self.display_mode_modified.load(Ordering::SeqCst)
    }

    /// 按原子脏标记幂等恢复由本会话修改过的系统状态；多次调用最多触发一次真实 OS 恢复。
    pub fn restore_safe_defaults(&self) {
        if self.input_locked_active.swap(false, Ordering::SeqCst) {
            let _ = self.power.set_input_locked(false);
        }
        if self.privacy_screen_active.swap(false, Ordering::SeqCst) {
            let _ = self.power.set_privacy_mode(PrivacyScreenMode::Off);
        }
        if self.host_muted_touched.swap(false, Ordering::SeqCst)
            && self.restore_host_audio_on_disconnect.load(Ordering::SeqCst)
        {
            let _ = self.power.restore_host_audio_state();
        }
        if self.display_mode_modified.swap(false, Ordering::SeqCst) {
            let _ = self.power.restore_display_settings();
        }
    }
}

/// 在阻塞线程池中有界执行 `HostPowerSessionGuard::restore_safe_defaults`，无脏标记时零开销直接返回。
pub(crate) async fn restore_power_guard_bounded(guard: HostPowerSessionGuard) {
    if !guard.has_pending_restore() {
        return;
    }
    let task = tokio::task::spawn_blocking(move || guard.restore_safe_defaults());
    match tokio::time::timeout(CONTROL_CLEANUP_TIMEOUT, task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("会话退出恢复系统安全控制任务异常：{err}"),
        Err(_) => warn!("会话退出恢复系统安全控制超时（500ms）"),
    }
}

/// 根据原始请求档位与双方能力求交后的 `StreamNegotiation` 生成钳制后的有效 `StreamProfile`，
/// 供 `AbrController` 以真实能力上限与帧率/编码约束运行，防止超能力档位误导码控。
pub(crate) fn build_clamped_stream_profile(
    requested: &StreamProfile,
    clamped: &StreamNegotiation,
) -> StreamProfile {
    let mut effective = requested.clone();
    effective.preferred_codec = clamped.selected_codec;
    effective.chroma = clamped.chroma;
    effective.color_depth = clamped.color_depth;
    effective.target_fps = clamped.target_fps.clamp(1, 240);
    effective.audio_enabled = clamped.audio_enabled;
    let init_kbps = clamped.initial_bitrate_kbps.max(256);
    effective.min_bitrate_kbps = requested.min_bitrate_kbps.min(init_kbps).max(256);
    effective.max_bitrate_kbps = requested
        .max_bitrate_kbps
        .max(init_kbps)
        .max(effective.min_bitrate_kbps);
    effective
}

/// Plane 0 控制流接收泵构造参数。
pub(crate) struct ControlRxArgs {
    pub deps: HostRuntimeDeps,
    pub peer_ctrl: Arc<IrohPeerTransport>,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub power_guard: HostPowerSessionGuard,
    pub runner_for_ctrl: Arc<Mutex<Option<HostMediaRunner>>>,
    pub encoded_rx_slot: Arc<Mutex<Receiver<EncodedFrame>>>,
    pub cursor_rx_slot: Arc<Mutex<Receiver<CursorInfo>>>,
    pub injector_for_ctrl: Arc<Mutex<Box<dyn InputInjector>>>,
    pub abr_for_ctrl: Arc<Mutex<AbrController>>,
    pub cfg_for_ctrl: Arc<Mutex<EncoderConfig>>,
    pub active_codec: Arc<Mutex<VideoCodecKind>>,
    pub audio_enabled: Arc<AtomicBool>,
    pub clipboard_sync: Arc<AtomicBool>,
    pub mic_passthrough_enabled: Arc<AtomicBool>,
    pub mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub peer_capabilities: CodecCapabilities,
    pub session_id: SessionId,
    pub granted_mode: AccessMode,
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
    pub encoded_rx_slot: Arc<Mutex<Receiver<EncodedFrame>>>,
    pub cursor_rx_slot: Arc<Mutex<Receiver<CursorInfo>>>,
    pub injector_for_ctrl: Arc<Mutex<Box<dyn InputInjector>>>,
    pub abr_for_ctrl: Arc<Mutex<AbrController>>,
    pub cfg_for_ctrl: Arc<Mutex<EncoderConfig>>,
    pub active_codec: Arc<Mutex<VideoCodecKind>>,
    pub prefer_hardware_codec: Arc<AtomicBool>,
    pub audio_enabled: Arc<AtomicBool>,
    pub clipboard_sync: Arc<AtomicBool>,
    pub mic_passthrough_enabled: Arc<AtomicBool>,
    pub mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub peer_capabilities: CodecCapabilities,
    pub session_id: SessionId,
    pub granted_mode: AccessMode,
    pub cancel_ctrl: CancellationToken,
    pub display_op_lock: AsyncMutex<()>,
    pub runner_op_lock: AsyncMutex<()>,
}

impl From<ControlRxArgs> for ControlRxContext {
    /// 将控制泵参数转为可 `Arc` 共享的运行时上下文，并初始化显示与媒体串行操作锁。
    fn from(args: ControlRxArgs) -> Self {
        let prefer_hw = args.deps.prefer_hardware_encoder;
        Self {
            deps: args.deps,
            peer_ctrl: args.peer_ctrl,
            orchestrator: args.orchestrator,
            clipboard: args.clipboard,
            system_control: args.system_control,
            power_guard: args.power_guard,
            runner_for_ctrl: args.runner_for_ctrl,
            encoded_rx_slot: args.encoded_rx_slot,
            cursor_rx_slot: args.cursor_rx_slot,
            injector_for_ctrl: args.injector_for_ctrl,
            abr_for_ctrl: args.abr_for_ctrl,
            cfg_for_ctrl: args.cfg_for_ctrl,
            active_codec: args.active_codec,
            prefer_hardware_codec: Arc::new(AtomicBool::new(prefer_hw)),
            audio_enabled: args.audio_enabled,
            clipboard_sync: args.clipboard_sync,
            mic_passthrough_enabled: args.mic_passthrough_enabled,
            mic_player: args.mic_player,
            peer_capabilities: args.peer_capabilities,
            session_id: args.session_id,
            granted_mode: args.granted_mode,
            cancel_ctrl: args.cancel_ctrl,
            display_op_lock: AsyncMutex::new(()),
            runner_op_lock: AsyncMutex::new(()),
        }
    }
}

/// 生成单会话 Plane 0 非阻塞控制消息接收任务，退出时清理麦克风播放、释放修饰键并按脏标记精准恢复系统状态。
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

            // 虚拟显示器创建/还原会触发底层显示驱动阻塞调用，必须先门禁再下沉独立后台任务以保证 Plane 0 零阻塞。
            if let ControlMessage::RequestVirtualDisplay {
                width,
                height,
                refresh_hz,
                make_primary,
            } = msg
            {
                if ctx.granted_mode == AccessMode::ViewOnly {
                    send_system_control_ack(
                        &ctx.peer_ctrl,
                        SystemControlKind::VirtualDisplay,
                        false,
                        Some("观看模式会话禁止变更远端显示器拓扑".to_owned()),
                    )
                    .await;
                } else {
                    spawn_virtual_display_op(
                        Arc::clone(&ctx),
                        width,
                        height,
                        refresh_hz,
                        make_primary,
                    );
                }
                continue;
            }
            if matches!(msg, ControlMessage::RestoreDisplays) {
                if ctx.granted_mode == AccessMode::ViewOnly {
                    send_system_control_ack(
                        &ctx.peer_ctrl,
                        SystemControlKind::RestoreDisplays,
                        false,
                        Some("观看模式会话禁止还原远端显示器拓扑".to_owned()),
                    )
                    .await;
                } else {
                    spawn_restore_displays_op(Arc::clone(&ctx));
                }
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

        ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
        *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;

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

/// 将涉及系统控制状态变更的协议消息映射到对应的 `SystemControlKind` 以便回发精确回执。
fn system_control_kind_for(msg: &ControlMessage) -> Option<SystemControlKind> {
    match msg {
        ControlMessage::PrivacyScreen { .. } | ControlMessage::SetPrivacyMode { .. } => {
            Some(SystemControlKind::PrivacyScreen)
        }
        ControlMessage::LockRemoteInput { .. } => Some(SystemControlKind::LockRemoteInput),
        ControlMessage::MuteHostAudio { .. } => Some(SystemControlKind::MuteHostAudio),
        ControlMessage::RequestVirtualDisplay { .. } => Some(SystemControlKind::VirtualDisplay),
        ControlMessage::RestoreDisplays => Some(SystemControlKind::RestoreDisplays),
        ControlMessage::PowerAction(action) => Some(SystemControlKind::PowerAction(*action)),
        ControlMessage::SetMicPassthrough { .. } => Some(SystemControlKind::MicPassthrough),
        ControlMessage::SetDisplayMode { .. } => Some(SystemControlKind::DisplayMode),
        ControlMessage::SetDisplayScale { .. } => Some(SystemControlKind::DisplayScale),
        ControlMessage::LaunchRemoteApp { .. } => Some(SystemControlKind::LaunchApp),
        ControlMessage::SetHardwareCodec { .. } => Some(SystemControlKind::HardwareCodec),
        _ => None,
    }
}

/// 向主控端发送权威 `ControlMessage::SystemControlAck`，杜绝任何静默失败或假成功。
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

/// 在编排器鉴权通过后，轻量内存操作就地执行、全部慢 OS 与媒体重建副作用派发到独立有界任务，保证 Plane 0 零阻塞。
fn dispatch_authorized_side_effects(ctx: &Arc<ControlRxContext>, msg: ControlMessage) {
    match msg {
        ControlMessage::RequestIdr { .. } => {
            if let Some(runner) = ctx
                .runner_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                runner.request_idr();
            }
        }
        ControlMessage::UpdateProfile(profile) if profile.validate().is_ok() => {
            spawn_hot_profile_update_op(Arc::clone(ctx), profile);
        }
        ControlMessage::SwitchDisplay { display_id } => {
            if let Some(runner) = ctx
                .runner_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                let _ = runner.switch_display(display_id);
            }
        }
        ControlMessage::SetRestoreHostAudio {
            restore_on_disconnect,
        } if ctx.granted_mode == AccessMode::FullControl => {
            ctx.power_guard
                .set_restore_host_audio_on_disconnect(restore_on_disconnect);
        }
        ControlMessage::SetHardwareCodec { enabled } => {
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
                let sid = ctx.session_id;
                tokio::spawn(async move {
                    if let Ok(Err(err)) =
                        tokio::time::timeout(OS_CONTROL_OP_TIMEOUT, clip.write(&payload)).await
                    {
                        debug!(session_id = %sid, "写入被控端剪贴板失败：{err}");
                    }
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
