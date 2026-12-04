//! GPUI 原生窗口编排层：负责主控制台无框窗口（980×640）、独立远程桌面会话窗口、
//! 窗口句柄注册表（聚焦前置、按设备批量断开、多窗实时主题广播）、16ms 帧槽驱动与隔离验收模式。
//!
//! @author kongweiguang

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use chrono::Utc;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_application::{
    ControlMessage, DefaultHostAuthVerifier, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, RemotePowerAction, ShutdownDeadline, ports::storage::ThemePreference,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, Device, DeviceId, DeviceOs, EndpointIdentity, SessionId,
    StreamProfile,
};
use nndesk_infrastructure::CONFIG_ROOT_ENV_VAR;
use nndesk_media::{CaptureFactory, FrameBufferPool};
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, TransportEndpoint, build_share_ticket,
};
use nndesk_ui::{
    ActiveThemePreferences, FileTransferView, MainConsoleView, RemoteSessionView,
    SessionLaunchRequest, application_title, theme::apply_theme_preference,
};
use tracing::{info, warn};

use crate::{
    acceptance_capturer::AcceptanceDesktopCapturer,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::{DesktopSessionBridge, record_gui_thread, sync_system_cursor_visibility},
    shared_peer::{current_device_os, display_infos_to_descriptors, generate_pin_entropy},
    tray::{DesktopTray, TrayAction},
    viewer_session::LiveViewerSession,
};

const CONSOLE_WIDTH: f32 = 980.0;
const CONSOLE_HEIGHT: f32 = 640.0;
const CONSOLE_MIN_WIDTH: f32 = 780.0;
const CONSOLE_MIN_HEIGHT: f32 = 520.0;
const SESSION_WIDTH: f32 = 1280.0;
const SESSION_HEIGHT: f32 = 760.0;
const SESSION_MIN_WIDTH: f32 = 520.0;
const SESSION_MIN_HEIGHT: f32 = 340.0;
const FILE_TRANSFER_WIDTH: f32 = 1040.0;
const FILE_TRANSFER_HEIGHT: f32 = 680.0;
const FILE_TRANSFER_MIN_WIDTH: f32 = 860.0;
const FILE_TRANSFER_MIN_HEIGHT: f32 = 540.0;

/// 显式隔离验收环境变量名（仅当同时设置 `NNDESK_CONFIG_ROOT` 时生效，绝不侵入正常启动）。
const ACCEPTANCE_MODE_ENV_VAR: &str = "NNDESK_ACCEPTANCE_MODE";

/// GPUI 主线程窗口句柄注册表：支持聚焦主窗/会话窗/文件传输窗、按设备批量关闭窗口与多窗主题广播。
#[derive(Default)]
struct WindowRegistry {
    console: Option<(AnyWindowHandle, WeakEntity<MainConsoleView>)>,
    sessions: HashMap<SessionId, (AnyWindowHandle, WeakEntity<RemoteSessionView>)>,
    file_transfer_windows: HashMap<DeviceId, (AnyWindowHandle, WeakEntity<FileTransferView>)>,
}

/// 仅用于 `NNDESK_ACCEPTANCE_MODE=session-loopback` 隔离验收的独立本机被控对端句柄（避开 Iroh 禁止自连限制）。
struct AcceptanceLoopbackHost {
    endpoint: Arc<IrohTransportEndpoint>,
    service: Arc<HostRuntimeService>,
    share_ticket: String,
    pin: String,
}

impl AcceptanceLoopbackHost {
    /// 拉起独立回环被控端供验收模式真实建链与推流，并在窗口退出后有界回收。
    fn start(desktop_runtime: &DesktopRuntime) -> Option<Self> {
        let rt = desktop_runtime.runtime_handle.clone();
        let codec_caps = desktop_runtime.codec_report.host_capabilities();
        let displays = desktop_runtime.displays.clone();
        let download_dir = desktop_runtime.layout.root().join("acceptance-downloads");
        rt.block_on(rt.spawn(async move {
            let dxgi_probe_err = tokio::task::spawn_blocking(|| {
                let pool = FrameBufferPool::new(1, 16 * 1024 * 1024);
                CaptureFactory::create(Some(0), pool)
                    .err()
                    .map(|err| err.to_string())
            })
            .await
            .ok()
            .flatten();
            let use_synthetic_fallback = dxgi_probe_err.is_some();
            if let Some(err) = &dxgi_probe_err {
                warn!(
                    "验收回环模式 DXGI 桌面采集受限，切换至 1280×720 拟真桌面动态帧源（仍全链路走真实硬件编解码与 Iroh）：{err}"
                );
            }
            let effective_displays = if use_synthetic_fallback {
                vec![AcceptanceDesktopCapturer::display_info(1280, 720)]
            } else {
                displays
            };

            let endpoint = Arc::new(
                IrohTransportEndpoint::bind(EndpointConfig::loopback())
                    .await
                    .ok()?,
            );
            let peer_addr = endpoint.local_peer_address().ok()?;
            let host_config = HostSessionConfig {
                host_name: "nndesk-loopback-host".to_owned(),
                host_os: current_device_os(),
                capabilities: codec_caps,
                displays: display_infos_to_descriptors(&effective_displays),
                default_profile: StreamProfile::balanced(),
            };
            let orchestrator = Arc::new(
                HostSessionOrchestrator::new(
                    AccessPolicy::default(),
                    host_config,
                    Arc::new(DefaultHostAuthVerifier),
                    None,
                )
                .ok()?,
            );
            let pin = orchestrator
                .rotate_temporary_pin(generate_pin_entropy().ok()?, Utc::now(), 1800, false)
                .ok()?
                .code()
                .to_owned();
            let mut deps = HostRuntimeDeps::production(
                Arc::clone(&endpoint),
                orchestrator,
                Arc::new(FileTransferService::new()),
                None,
                effective_displays,
                download_dir,
            );
            if use_synthetic_fallback {
                deps.prefer_vram_zero_copy = false;
                deps.enable_audio_capture = false;
                deps.use_paired_capture_and_input = false;
                deps.capturer_builder =
                    Arc::new(|_, _| Ok(Box::new(AcceptanceDesktopCapturer::new(1280, 720))));
            }
            let service = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
            let share_ticket = build_share_ticket(
                peer_addr,
                Some("nndesk-loopback-host".to_owned()),
                Some(current_device_os()),
            )
            .ok()?;
            Some(Self {
                endpoint,
                service,
                share_ticket,
                pin,
            })
        }))
        .ok()
        .flatten()
    }

    /// 验收窗口退出后有界关闭临时回环被控端，防止遗留后台线程或端口。
    fn shutdown(self, runtime: &tokio::runtime::Handle) {
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let _ = runtime.block_on(runtime.spawn(async move {
            let _ = self.service.shutdown(deadline).await;
            let _ = self.endpoint.shutdown(deadline.as_instant()).await;
        }));
    }
}

/// 启动原生 GPUI 事件循环，打开主控制台窗口并持续响应独立远程桌面会话窗口打开、聚焦、关闭与主题同步指令。
pub fn run_native_windows(desktop_runtime: Arc<DesktopRuntime>) {
    record_gui_thread();
    let acceptance_mode = resolve_isolated_acceptance_mode();
    if let Some(mode) = acceptance_mode.as_deref() {
        prepare_acceptance_fixture(&desktop_runtime, mode);
    }
    let loopback_host = if acceptance_mode.as_deref() == Some("session-loopback") {
        AcceptanceLoopbackHost::start(&desktop_runtime)
    } else {
        None
    };
    let loopback_launch = loopback_host
        .as_ref()
        .map(|h| (h.share_ticket.clone(), h.pin.clone()));
    let runtime_for_cleanup = desktop_runtime.runtime_handle.clone();

    let enable_tray = acceptance_mode.is_none();
    let reopen_cmd_tx = desktop_runtime.window_command_sender();
    let application = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);
    // 注册 macOS Dock 重开回调：点击 Dock 图标时立即前置或重建主控制台窗口。
    application.on_reopen(move |_cx| {
        let _ = reopen_cmd_tx.send(WindowCommand::FocusConsoleWindow);
    });
    application.run(move |cx| {
        record_gui_thread();
        gpui_kit::init(cx);
        let registry = Rc::new(RefCell::new(WindowRegistry::default()));
        let quitting = Rc::new(Cell::new(false));
        let tray = if enable_tray {
            DesktopTray::try_create().map(Rc::new)
        } else {
            None
        };
        let tray_active = tray.is_some();

        if !open_console_window(
            Arc::clone(&desktop_runtime),
            &registry,
            &quitting,
            tray_active,
            cx,
        ) {
            cx.quit();
            return;
        }

        // 轮询后台组合根窗口命令与跨平台系统托盘事件（打开/聚焦/关闭会话窗、托盘显示/退出、全窗主题同步）。
        let cmd_rx = desktop_runtime.take_window_command_receiver();
        let rt_for_windows = Arc::clone(&desktop_runtime);
        let reg_for_loop = Rc::clone(&registry);
        let quit_for_loop = Rc::clone(&quitting);
        let tray_for_loop = tray.clone();
        cx.spawn(async move |app| {
            loop {
                app.background_executor()
                    .timer(Duration::from_millis(30))
                    .await;
                if let Some(tray_handle) = &tray_for_loop {
                    while let Some(action) = tray_handle.poll_action() {
                        let rt = Arc::clone(&rt_for_windows);
                        let reg = Rc::clone(&reg_for_loop);
                        let quit_flag = Rc::clone(&quit_for_loop);
                        app.update(|cx| match action {
                            TrayAction::ShowConsole => {
                                cx.activate(true);
                                focus_or_reopen_console_window(
                                    rt,
                                    &reg,
                                    &quit_flag,
                                    tray_active,
                                    cx,
                                );
                            }
                            TrayAction::Quit => {
                                quit_flag.set(true);
                                cx.quit();
                            }
                        });
                    }
                }
                if let Some(rx) = &cmd_rx {
                    while let Ok(cmd) = rx.try_recv() {
                        let rt = Arc::clone(&rt_for_windows);
                        let reg = Rc::clone(&reg_for_loop);
                        let quit_flag = Rc::clone(&quit_for_loop);
                        app.update(|cx| {
                            handle_window_command(cmd, rt, &reg, &quit_flag, tray_active, cx)
                        });
                    }
                }
            }
        })
        .detach();

        if let Some((share_ticket, pin)) = loopback_launch {
            let rt_for_loopback = Arc::clone(&desktop_runtime);
            let req = SessionLaunchRequest {
                device_id: None,
                target_input: share_ticket,
                credential: Some(pin),
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                preferred_display_id: Some(0),
            };
            if let Err(err) = rt_for_loopback.launch_viewer_session(req) {
                warn!("验收回环会话自动启动失败：{err}");
            }
        }
    });

    if let Some(host) = loopback_host {
        host.shutdown(&runtime_for_cleanup);
    }
}

/// 打开主控制台窗口并绑定关闭拦截（存在系统托盘时默认最小化隐藏至后台以保持被控服务持续运行）。
fn open_console_window(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    cx: &mut App,
) -> bool {
    let bridge = desktop_runtime.ui_bridge();
    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(CONSOLE_WIDTH), px(CONSOLE_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(px(CONSOLE_MIN_WIDTH), px(CONSOLE_MIN_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some(application_title().into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };

    let quit_flag = Rc::clone(quitting);
    match gpui_kit::open_window(window_options, cx, move |window, cx| {
        window.on_window_should_close(cx, move |window, _cx| {
            if quit_flag.get() || !tray_active {
                true
            } else {
                // 最小化到托盘保持内置被控服务继续在线，仅通过托盘「退出 nnDesk」彻底结束进程。
                window.minimize_window();
                false
            }
        });

        let entity = cx.new(|cx| MainConsoleView::new(bridge, window, cx));
        let weak_console = entity.downgrade();
        cx.spawn(async move |app| {
            loop {
                app.background_executor()
                    .timer(Duration::from_millis(1200))
                    .await;
                let alive = weak_console
                    .update(app, |view, cx| view.refresh_snapshots(cx))
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
        entity
    }) {
        Ok((any_handle, entity)) => {
            registry.borrow_mut().console = Some((any_handle, entity.downgrade()));
            true
        }
        Err(err) => {
            warn!("打开 nnDesk 主控制台窗口失败：{err}");
            false
        }
    }
}

/// 激活并前置已有主控制台窗口；若窗口已销毁（如 macOS 关闭主窗后点击 Dock 图标）则自动重新打开。
fn focus_or_reopen_console_window(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    cx: &mut App,
) {
    let entry = registry.borrow().console.clone();
    if let Some((handle, weak_console)) = entry {
        let ok = handle
            .update(cx, |_, window, cx| {
                window.activate_window();
                let _ = weak_console.update(cx, |view, cx| view.refresh_snapshots(cx));
            })
            .is_ok();
        if ok {
            return;
        }
        registry.borrow_mut().console = None;
    }
    let _ = open_console_window(desktop_runtime, registry, quitting, tray_active, cx);
}

/// 在 GPUI 主线程执行单个 `WindowCommand`，维护多窗聚焦、关闭、退出与主题实时同步。
fn handle_window_command(
    cmd: WindowCommand,
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    cx: &mut App,
) {
    match cmd {
        WindowCommand::OpenSessionWindow { session } => {
            open_remote_session_window(desktop_runtime, session, registry, cx);
        }
        WindowCommand::FocusSessionWindow { session_id } => {
            let entry = registry.borrow().sessions.get(&session_id).cloned();
            if let Some((handle, _)) = entry {
                let _ = handle.update(cx, |_, window, _| {
                    window.activate_window();
                });
            }
        }
        WindowCommand::CloseSessionWindow { session_id } => {
            let entry = registry.borrow_mut().sessions.remove(&session_id);
            if let Some((handle, _)) = entry {
                let _ = handle.update(cx, |_, window, _| {
                    window.remove_window();
                });
            }
        }
        WindowCommand::FocusConsoleWindow => {
            cx.activate(true);
            focus_or_reopen_console_window(desktop_runtime, registry, quitting, tray_active, cx);
        }
        WindowCommand::OpenFileTransferWindow { device_id } => {
            cx.activate(true);
            open_or_focus_file_transfer_window(desktop_runtime, device_id, registry, cx);
        }
        WindowCommand::OpenConsoleFileDrawer { device_id } => {
            cx.activate(true);
            focus_or_reopen_console_window(
                Arc::clone(&desktop_runtime),
                registry,
                quitting,
                tray_active,
                cx,
            );
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = weak_console.update(cx, |view, cx| {
                        view.open_file_drawer_for(device_id, cx);
                    });
                });
            }
        }
        WindowCommand::OpenConsolePortForwardDrawer { device_id } => {
            cx.activate(true);
            focus_or_reopen_console_window(
                Arc::clone(&desktop_runtime),
                registry,
                quitting,
                tray_active,
                cx,
            );
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = weak_console.update(cx, |view, cx| {
                        view.open_port_forward_drawer_for(device_id, cx);
                    });
                });
            }
        }
        WindowCommand::RefreshAllThemes {
            preference,
            reduce_motion,
        } => {
            refresh_all_window_themes(registry, preference, reduce_motion, cx);
        }
        WindowCommand::SyncSystemCursorVisibility => {
            sync_system_cursor_visibility();
        }
        WindowCommand::QuitApplication => {
            quitting.set(true);
            cx.quit();
        }
    }
}

/// 激活已有独立文件传输窗口；若尚未打开则按 `1040×680`（最小 `860×540`）居中创建新原生窗口。
fn open_or_focus_file_transfer_window(
    desktop_runtime: Arc<DesktopRuntime>,
    device_id: DeviceId,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let existing = registry
        .borrow()
        .file_transfer_windows
        .get(&device_id)
        .cloned();
    if let Some((handle, weak_view)) = existing {
        let ok = handle
            .update(cx, |_, window, cx| {
                window.activate_window();
                let _ = weak_view.update(cx, |view, cx| view.refresh_transfers(cx));
            })
            .is_ok();
        if ok {
            return;
        }
        registry
            .borrow_mut()
            .file_transfer_windows
            .remove(&device_id);
    }

    let device_name = desktop_runtime.resolve_device_display_name(device_id);
    let settings = desktop_runtime.cached_settings();
    let theme_prefs = ActiveThemePreferences {
        preference: settings.theme,
        reduce_motion: settings.reduce_motion,
    };
    let bridge = desktop_runtime.ui_bridge();
    let title = format!("文件传输 · {device_name}");

    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(FILE_TRANSFER_WIDTH), px(FILE_TRANSFER_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(
            px(FILE_TRANSFER_MIN_WIDTH),
            px(FILE_TRANSFER_MIN_HEIGHT),
        )),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };

    let rt_for_close = Arc::clone(&desktop_runtime);
    let reg_for_close = Rc::clone(registry);
    let rt_for_release = Arc::clone(&desktop_runtime);
    let reg_for_release = Rc::clone(registry);

    match gpui_kit::open_window(window_options, cx, move |window, cx| {
        let target_handle = window.window_handle();
        window.on_window_should_close(cx, move |_window, _cx| {
            let mut guard = reg_for_close.borrow_mut();
            if guard
                .file_transfer_windows
                .get(&device_id)
                .is_some_and(|(handle, _)| *handle == target_handle)
            {
                guard.file_transfer_windows.remove(&device_id);
                if !rt_for_close
                    .transfer_manager
                    .has_active_transfers_for_device(device_id)
                {
                    rt_for_close.evict_file_transport_for_device(device_id);
                }
            }
            true
        });

        let entity = cx.new(|cx| {
            FileTransferView::new(device_id, device_name, bridge, theme_prefs, window, cx)
        });
        cx.observe_release(&entity, move |_view, _cx| {
            let mut guard = reg_for_release.borrow_mut();
            if guard
                .file_transfer_windows
                .get(&device_id)
                .is_some_and(|(handle, _)| *handle == target_handle)
            {
                guard.file_transfer_windows.remove(&device_id);
                if !rt_for_release
                    .transfer_manager
                    .has_active_transfers_for_device(device_id)
                {
                    rt_for_release.evict_file_transport_for_device(device_id);
                }
            }
        })
        .detach();
        entity
    }) {
        Ok((any_handle, entity)) => {
            registry
                .borrow_mut()
                .file_transfer_windows
                .insert(device_id, (any_handle, entity.downgrade()));
        }
        Err(err) => {
            warn!(%device_id, "打开独立双栏文件传输窗口失败：{err}");
        }
    }
}

/// 将设置页提交的新主题偏好广播到主控制台、全部远程桌面会话窗口与全部独立文件传输窗口。
fn refresh_all_window_themes(
    registry: &Rc<RefCell<WindowRegistry>>,
    preference: ThemePreference,
    reduce_motion: bool,
    cx: &mut App,
) {
    let sessions: Vec<(SessionId, AnyWindowHandle, WeakEntity<RemoteSessionView>)> = registry
        .borrow()
        .sessions
        .iter()
        .map(|(sid, (handle, weak))| (*sid, *handle, weak.clone()))
        .collect();
    let mut dead_ids = Vec::new();
    for (sid, handle, weak) in sessions {
        let updated = handle.update(cx, |_, window, cx| {
            let appearance = window.appearance();
            let _ = weak.update(cx, |_, cx| {
                apply_theme_preference(preference, reduce_motion, appearance, cx);
                cx.notify();
            });
            window.refresh();
        });
        if updated.is_err() {
            dead_ids.push(sid);
        }
    }
    if !dead_ids.is_empty() {
        let mut guard = registry.borrow_mut();
        for sid in dead_ids {
            guard.sessions.remove(&sid);
        }
    }

    let transfer_windows: Vec<(DeviceId, AnyWindowHandle, WeakEntity<FileTransferView>)> = registry
        .borrow()
        .file_transfer_windows
        .iter()
        .map(|(did, (handle, weak))| (*did, *handle, weak.clone()))
        .collect();
    let prefs = ActiveThemePreferences {
        preference,
        reduce_motion,
    };
    let mut dead_transfer_ids = Vec::new();
    for (did, handle, weak) in transfer_windows {
        let updated = handle.update(cx, |_, window, cx| {
            let _ = weak.update(cx, |view, cx| {
                view.sync_theme(prefs, window, cx);
            });
            window.refresh();
        });
        if updated.is_err() {
            dead_transfer_ids.push(did);
        }
    }
    if !dead_transfer_ids.is_empty() {
        let mut guard = registry.borrow_mut();
        for did in dead_transfer_ids {
            guard.file_transfer_windows.remove(&did);
        }
    }
}

/// 为指定 `LiveViewerSession` 打开独立原生远程桌面会话窗口，并挂载 16ms 视频帧泵与 240ms 快照同步。
fn open_remote_session_window(
    desktop_runtime: Arc<DesktopRuntime>,
    session: Arc<LiveViewerSession>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let session_id = session.session_id();
    let initial_snapshot = session.snapshot();
    let title = format!("{} · nnDesk 远程桌面", session.device_name);
    let bridge = DesktopSessionBridge::with_desktop_hooks(
        Arc::clone(&session),
        desktop_runtime.window_command_sender(),
        Arc::clone(&desktop_runtime.transfer_manager),
    );
    let device_name = session.device_name.clone();

    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(SESSION_WIDTH), px(SESSION_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(px(SESSION_MIN_WIDTH), px(SESSION_MIN_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };

    let rt_for_pump = Arc::clone(&desktop_runtime);
    let session_for_err = Arc::clone(&session);
    let reg_for_cleanup = Rc::clone(registry);

    match gpui_kit::open_window(window_options, cx, move |window, cx| {
        let entity =
            cx.new(|cx| RemoteSessionView::new(device_name, initial_snapshot, bridge, window, cx));

        let weak_view = entity.downgrade();
        let session_for_pump = Arc::clone(&session);
        let ui_wakeup = session_for_pump.ui_wakeup();
        cx.spawn(async move |app| {
            let mut last_snapshot_at = std::time::Instant::now()
                .checked_sub(Duration::from_millis(240))
                .unwrap_or_else(std::time::Instant::now);
            loop {
                // 先注册事件唤醒 waiter 再检查最新帧槽，彻底消除唤醒丢失并告别 16ms 定时轮询卡顿；
                // 支持 60/90/120/144Hz 满帧率即时上屏，静止画面下每 120ms 低功耗巡检遥测快照。
                let notified = ui_wakeup.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let latest_frame = session_for_pump.take_latest_decoded_frame_for_render();
                let pending_cursor = session_for_pump.take_pending_cursor_shape();
                let has_pending_acks = session_for_pump.has_pending_system_control_acks();
                let should_sync_snapshot = last_snapshot_at.elapsed() >= Duration::from_millis(240);
                if latest_frame.is_none()
                    && pending_cursor.is_none()
                    && !has_pending_acks
                    && !should_sync_snapshot
                {
                    let wait_for = Duration::from_millis(240)
                        .saturating_sub(last_snapshot_at.elapsed())
                        .clamp(Duration::from_millis(16), Duration::from_millis(120));
                    tokio::select! {
                        biased;
                        _ = notified => {}
                        _ = app.background_executor().timer(wait_for) => {}
                    }
                    continue;
                }
                let pending_acks = if has_pending_acks {
                    session_for_pump.drain_system_control_acks()
                } else {
                    Vec::new()
                };
                let next_snapshot = if should_sync_snapshot {
                    last_snapshot_at = std::time::Instant::now();
                    Some(session_for_pump.snapshot())
                } else {
                    None
                };
                let uac_warning = session_for_pump.uac_warning();
                let session_for_img = Arc::clone(&session_for_pump);
                let alive = weak_view
                    .update(app, |view, cx| {
                        if let Some(frame) = latest_frame
                            && let Some(rendered_img) = view.push_decoded_frame_owned(frame, cx)
                        {
                            session_for_img.record_rendered_image(rendered_img);
                        }
                        if let Some(cursor_shape) = pending_cursor {
                            view.push_cursor_shape(&cursor_shape, cx);
                        }
                        for ack in pending_acks {
                            view.apply_system_control_ack(ack, cx);
                        }
                        if let Some(snap) = next_snapshot {
                            view.apply_snapshot(snap, cx);
                            view.set_uac_secure_desktop_warning(uac_warning, cx);
                        }
                    })
                    .is_ok();
                if !alive {
                    reg_for_cleanup.borrow_mut().sessions.remove(&session_id);
                    let session_cleanup = Arc::clone(&session_for_pump);
                    let rt_cleanup = Arc::clone(&rt_for_pump);
                    rt_cleanup.remove_viewer_session(session_cleanup.session_id());
                    let rt_handle = session_cleanup.runtime.clone();
                    rt_handle.spawn(async move {
                        if session_cleanup.take_lock_on_disconnect()
                            && let Some(transport) = session_cleanup.active_transport()
                        {
                            let _ = tokio::time::timeout(Duration::from_millis(250), async {
                                let _ = transport
                                    .send_control(&ControlMessage::PowerAction(
                                        RemotePowerAction::LockScreen,
                                    ))
                                    .await;
                                tokio::time::sleep(Duration::from_millis(100)).await;
                            })
                            .await;
                        }
                        let _ = session_cleanup
                            .disconnect_and_stop(
                                "session window closed",
                                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                            )
                            .await;
                        rt_cleanup.remove_viewer_session(session_cleanup.session_id());
                    });
                    break;
                }
            }
        })
        .detach();

        entity
    }) {
        Ok((any_handle, entity)) => {
            registry
                .borrow_mut()
                .sessions
                .insert(session_id, (any_handle, entity.downgrade()));
        }
        Err(err) => {
            warn!("打开独立远程桌面会话窗口失败：{err}");
            desktop_runtime.remove_viewer_session(session_for_err.session_id());
            let rt_handle = session_for_err.runtime.clone();
            rt_handle.spawn(async move {
                let _ = session_for_err
                    .disconnect_and_stop(
                        "session window open failed",
                        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                    )
                    .await;
            });
        }
    }
}

/// 仅当 `NNDESK_CONFIG_ROOT` 显式隔离数据目录时才允许读取 `NNDESK_ACCEPTANCE_MODE`，避免污染正式用户环境。
fn resolve_isolated_acceptance_mode() -> Option<String> {
    let isolated_root = std::env::var_os(CONFIG_ROOT_ENV_VAR)
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !isolated_root {
        return None;
    }
    std::env::var(ACCEPTANCE_MODE_ENV_VAR)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// 在显式隔离验收目录下预置浅/深主题偏好与示例设备条目，供 `ui-auditor` 真实窗口视觉对照原型。
fn prepare_acceptance_fixture(desktop_runtime: &Arc<DesktopRuntime>, mode: &str) {
    let target_theme = match mode {
        "console-light" => Some(ThemePreference::Light),
        "console-dark" => Some(ThemePreference::Dark),
        _ => None,
    };
    if let Some(theme) = target_theme {
        let current = desktop_runtime.ui_bridge().settings();
        let mut updated = current.clone();
        updated.theme = theme;
        let _ = desktop_runtime
            .ui_bridge()
            .save_settings(updated, current.revision);
    }

    if desktop_runtime.ui_bridge().devices().is_empty() {
        let now = Utc::now();
        let local_ep = desktop_runtime.endpoint.local_endpoint_id();
        if let Ok(mut local_dev) = Device::new("bwy-bjb", local_ep, DeviceOs::Windows, now) {
            local_dev.favorite = true;
            local_dev.mark_online(vec!["127.0.0.1:0".to_owned()], now);
            let _ = desktop_runtime.runtime_handle.block_on(
                nndesk_application::ports::storage::DeviceRepository::save_device(
                    &*desktop_runtime.device_repo,
                    &local_dev,
                ),
            );
        }
        if let Ok(offline_ep) = EndpointIdentity::parse("nndesk_demo_offline_mac_0123456789abcdef")
            && let Ok(offline_dev) = Device::new("studio-mac", offline_ep, DeviceOs::MacOs, now)
        {
            let _ = desktop_runtime.runtime_handle.block_on(
                nndesk_application::ports::storage::DeviceRepository::save_device(
                    &*desktop_runtime.device_repo,
                    &offline_dev,
                ),
            );
        }
    }
    info!(acceptance_mode = mode, "隔离验收模式数据预置完成");
}
