//! 无头被控端单会话 Plane 0 非阻塞控制消息分发、会话级精准状态恢复与 250ms 双向剪贴板防回环发送泵。
//!
//! 关键设计：
//! - Plane 0 接收循环绝不直接 `await spawn_blocking(...)`，所有可能阻塞的 OS 系统控制、虚拟屏激活、
//!   分辨率/缩放调整、应用查询/启动与媒体热重建均通过 `session_control_os` 派发至有界后台任务执行，
//!   确保键鼠输入与 Ping/Pong 始终零阻塞；
//! - 会话退出时严格按本会话原子脏标记精准恢复：仅在确实修改过对应状态时才调用
//!   `set_privacy_mode(Off)`、`restore_host_audio_state()`、`set_input_locked(false)`、`restore_display_settings()`，
//!   杜绝误取消宿主机原本的静音状态或产生多余 Win32 副作用。
//!
//! @author kongweiguang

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
use nndesk_domain::{AccessMode, PrivacyScreenMode, SessionId, VideoCodecKind};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_media::HostMediaRunner;
use nndesk_protocol::SystemControlKind;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    session_control_os::{
        OS_CONTROL_OP_TIMEOUT, new_async_op_lock, spawn_bounded_system_ack_op,
        spawn_list_display_modes_op, spawn_list_installed_apps_op, spawn_mic_passthrough_op,
        spawn_privacy_mode_op, spawn_restore_displays_op, spawn_set_display_mode_op,
        spawn_set_display_scale_op, spawn_virtual_display_op,
    },
    session_media_reconfig::{spawn_hardware_codec_toggle_op, spawn_hot_profile_update_op},
    session_pumps::SessionPumpDeps,
    shared_peer::now_unix_us,
};

/// 被控端本地剪贴板轮询间隔（250ms），兼顾复制同步实时性与低 CPU 占用。
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// 控制泵退出时按脏标记兜底恢复宿主机系统状态的有界超时。
const CONTROL_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

/// 单会话系统控制副作用的原子脏标记与偏好状态，供断线精准恢复与硬软编热切共享。
pub(crate) struct SessionControlState {
    pub(crate) privacy_screen_active: Arc<AtomicBool>,
    pub(crate) host_muted_touched: Arc<AtomicBool>,
    pub(crate) restore_host_audio_on_disconnect: Arc<AtomicBool>,
    pub(crate) display_mode_modified: Arc<AtomicBool>,
    pub(crate) input_locked_active: Arc<AtomicBool>,
    pub(crate) prefer_hardware_codec: Arc<AtomicBool>,
}

impl SessionControlState {
    /// 初始化单会话控制状态：默认全部脏标记为 `false`，断线恢复宿主音频策略默认为 `true`。
    pub(crate) fn new(prefer_hardware_encoder: bool) -> Self {
        Self {
            privacy_screen_active: Arc::new(AtomicBool::new(false)),
            host_muted_touched: Arc::new(AtomicBool::new(false)),
            restore_host_audio_on_disconnect: Arc::new(AtomicBool::new(true)),
            display_mode_modified: Arc::new(AtomicBool::new(false)),
            input_locked_active: Arc::new(AtomicBool::new(false)),
            prefer_hardware_codec: Arc::new(AtomicBool::new(prefer_hardware_encoder)),
        }
    }
}

/// Plane 0 控制消息接收任务所需聚合参数。
pub(crate) struct ControlRxArgs {
    pub(crate) deps: SessionPumpDeps,
    pub(crate) peer: Arc<IrohPeerTransport>,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) clipboard: Option<Arc<SystemClipboardPort>>,
    pub(crate) clipboard_sync_enabled: Arc<AtomicBool>,
    pub(crate) audio_enabled: Arc<AtomicBool>,
    pub(crate) audio_notify: Arc<Notify>,
    pub(crate) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(crate) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(crate) control_state: Arc<SessionControlState>,
    pub(crate) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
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
    pub(crate) audio_notify: Arc<Notify>,
    pub(crate) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(crate) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(crate) control_state: Arc<SessionControlState>,
    pub(crate) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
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
    pub(crate) cancel: CancellationToken,
    pub(crate) display_op_lock: AsyncMutex<()>,
    pub(crate) runner_op_lock: AsyncMutex<()>,
}

impl From<ControlRxArgs> for ControlContext {
    /// 将任务构造参数转换为可供多后台任务 `Arc` 共享的不可变上下文，并初始化串行操作锁。
    fn from(args: ControlRxArgs) -> Self {
        Self {
            deps: args.deps,
            peer: args.peer,
            orchestrator: args.orchestrator,
            clipboard: args.clipboard,
            clipboard_sync_enabled: args.clipboard_sync_enabled,
            audio_enabled: args.audio_enabled,
            audio_notify: args.audio_notify,
            mic_passthrough_enabled: args.mic_passthrough_enabled,
            mic_player: args.mic_player,
            control_state: args.control_state,
            system_control: args.system_control,
            media_runner: args.media_runner,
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
            cancel: args.cancel,
            display_op_lock: new_async_op_lock(),
            runner_op_lock: new_async_op_lock(),
        }
    }
}

/// 生成单会话 Plane 0 非阻塞可靠控制消息接收任务，退出时按脏标记精准恢复系统状态并回收会话。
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

            // 虚拟屏创建/还原会触发底层显示驱动 OS 调用，直接下沉至独立异步任务以保证 Plane 0 零阻塞。
            if let ControlMessage::RequestVirtualDisplay {
                width,
                height,
                refresh_hz,
                make_primary,
            } = msg
            {
                if ctx.granted_mode == AccessMode::ViewOnly {
                    send_system_control_ack(
                        &ctx.peer,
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
                        &ctx.peer,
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
            // 先经过应用层编排器执行 `FullControl` / `ViewOnly` 权威门禁校验与键鼠注入，再派发底层宿主副作用。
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

        ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
        *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;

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
        // 取消令牌生效后再次清空反向麦克风播放器，与 `spawn_mic_passthrough_op` 锁内取消检查构成互斥闭环。
        ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
        *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
    })
}

/// 生成 250ms 周期的被控端本地剪贴板增量轮询发送泵，受 `clipboard_sync_enabled` 动态门控并依赖 `blake3` 防回环。
pub(crate) fn spawn_clipboard_tx_task(
    peer: Arc<IrohPeerTransport>,
    clipboard: Arc<SystemClipboardPort>,
    clipboard_sync_enabled: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CLIPBOARD_POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 跳过 0ms 首拍，等待首个 250ms 周期再轮询，避免握手瞬间与对端初始剪贴板写入竞争。
        interval.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if !clipboard_sync_enabled.load(Ordering::SeqCst) {
                        continue;
                    }
                    match clipboard.poll_changed().await {
                        Ok(Some(payload)) => {
                            if let Err(err) = peer
                                .send_control(&ControlMessage::ClipboardUpdate(payload))
                                .await
                            {
                                debug!("被控端发送剪贴板同步消息失败，结束发送泵：{err}");
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            debug!("轮询被控端系统剪贴板失败，稍后重试：{err}");
                        }
                    }
                }
            }
        }
    })
}

/// 将涉及系统控制状态变更的协议消息映射到对应的 `SystemControlKind` 以便回发精确 Ack。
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

/// 向主控端发送权威 `ControlMessage::SystemControlAck`，杜绝静默失败或假成功。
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

/// 在应用层权限校验通过后，将轻量内存操作就地完成、将全部慢 OS 副作用派发到独立有界后台任务，确保 Plane 0 永不阻塞。
fn dispatch_authorized_control_side_effects(ctx: &Arc<ControlContext>, msg: ControlMessage) {
    match msg {
        ControlMessage::RequestIdr { .. } => {
            if let Some(runner) = ctx
                .media_runner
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
                .media_runner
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
            ctx.control_state
                .restore_host_audio_on_disconnect
                .store(restore_on_disconnect, Ordering::SeqCst);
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
                && ctx.clipboard_sync_enabled.load(Ordering::SeqCst) =>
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
            let flag_update = Some((Arc::clone(&ctx.control_state.input_locked_active), locked));
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::LockRemoteInput,
                "切换远端物理键鼠锁定状态",
                flag_update,
                move || control.set_input_locked(locked),
            );
        }
        ControlMessage::PrivacyScreen { enabled }
            if ctx.granted_mode == AccessMode::FullControl =>
        {
            let flag_update = Some((
                Arc::clone(&ctx.control_state.privacy_screen_active),
                enabled,
            ));
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::PrivacyScreen,
                "切换远端隐私黑屏",
                flag_update,
                move || control.set_privacy_screen(enabled),
            );
        }
        ControlMessage::SetPrivacyMode { mode } if ctx.granted_mode == AccessMode::FullControl => {
            spawn_privacy_mode_op(Arc::clone(ctx), mode);
        }
        ControlMessage::MuteHostAudio { muted } if ctx.granted_mode == AccessMode::FullControl => {
            let flag_update = Some((Arc::clone(&ctx.control_state.host_muted_touched), true));
            let control = Arc::clone(&ctx.system_control);
            spawn_bounded_system_ack_op(
                Arc::clone(ctx),
                SystemControlKind::MuteHostAudio,
                "切换被控端物理扬声器静音",
                flag_update,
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

/// 按本会话原子脏标记在阻塞线程池中有界恢复宿主机安全交互态：
/// 仅恢复会话中确实改动过的隐私屏、输入锁定、宿主机音频（受 `restore_host_audio_on_disconnect` 门控）与显示设置，
/// 使用 `swap(false)` 保证控制泵退出与 `RunningHostSession::shutdown` 双路径最多执行一次。
pub(crate) async fn restore_system_control_bounded(
    control: Arc<dyn HostPowerControlPort>,
    state: Arc<SessionControlState>,
) {
    let restore_privacy = state.privacy_screen_active.swap(false, Ordering::SeqCst);
    let restore_audio = state.host_muted_touched.swap(false, Ordering::SeqCst)
        && state
            .restore_host_audio_on_disconnect
            .load(Ordering::SeqCst);
    let unlock_input = state.input_locked_active.swap(false, Ordering::SeqCst);
    let restore_display = state.display_mode_modified.swap(false, Ordering::SeqCst);

    if !restore_privacy && !restore_audio && !unlock_input && !restore_display {
        return;
    }

    let task = tokio::task::spawn_blocking(move || {
        if unlock_input {
            let _ = control.set_input_locked(false);
        }
        if restore_privacy {
            let _ = control.set_privacy_mode(PrivacyScreenMode::Off);
        }
        if restore_audio {
            let _ = control.restore_host_audio_state();
        }
        if restore_display {
            let _ = control.restore_display_settings();
        }
    });
    match tokio::time::timeout(CONTROL_CLEANUP_TIMEOUT, task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("会话退出恢复系统安全控制任务异常：{err}"),
        Err(_) => warn!("会话退出恢复系统安全控制超时（500ms）"),
    }
}
