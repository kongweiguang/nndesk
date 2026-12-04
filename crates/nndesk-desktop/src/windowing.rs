//! GPUI 原生窗口编排根模块：负责主控制台无框窗口（980×640）、单连接多屏会话窗口注册表、
//! 持久化远程终端窗口、独立文件传输窗口、跨窗聚焦前置与托盘生命周期协调。
//!
//! @author kongweiguang

#[path = "windowing_acceptance.rs"]
mod acceptance;
#[path = "windowing_sessions.rs"]
mod sessions;
#[path = "windowing_terminals.rs"]
mod terminals;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_domain::{AccessMode, DeviceId, SessionId, StreamProfile};
use nndesk_ui::{
    FileTransferView, MainConsoleView, RemoteSessionView, SessionLaunchRequest, TerminalView,
    application_title,
};
use tracing::warn;

use acceptance::{
    AcceptanceLoopbackHost, prepare_acceptance_fixture, resolve_isolated_acceptance_mode,
};
use sessions::{
    open_or_focus_file_transfer_window, open_remote_session_window, refresh_all_transfer_windows,
};
use terminals::{open_or_focus_terminal_window, refresh_all_window_themes};

use crate::{
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::{record_gui_thread, sync_system_cursor_visibility},
    tray::{DesktopTray, TrayAction},
};

const CONSOLE_WIDTH: f32 = 980.0;
const CONSOLE_HEIGHT: f32 = 640.0;
const CONSOLE_MIN_WIDTH: f32 = 780.0;
const CONSOLE_MIN_HEIGHT: f32 = 520.0;
pub(crate) const SESSION_WIDTH: f32 = 1280.0;
pub(crate) const SESSION_HEIGHT: f32 = 760.0;
pub(crate) const SESSION_MIN_WIDTH: f32 = 520.0;
pub(crate) const SESSION_MIN_HEIGHT: f32 = 340.0;
pub(crate) const FILE_TRANSFER_WIDTH: f32 = 1040.0;
pub(crate) const FILE_TRANSFER_HEIGHT: f32 = 680.0;
pub(crate) const FILE_TRANSFER_MIN_WIDTH: f32 = 860.0;
pub(crate) const FILE_TRANSFER_MIN_HEIGHT: f32 = 540.0;
pub(crate) const TERMINAL_WIDTH: f32 = 980.0;
pub(crate) const TERMINAL_HEIGHT: f32 = 620.0;
pub(crate) const TERMINAL_MIN_WIDTH: f32 = 680.0;
pub(crate) const TERMINAL_MIN_HEIGHT: f32 = 420.0;

/// GPUI 主线程窗口句柄注册表（支持主会话窗、单连接拆出的副屏窗、文件传输窗与持久化远程终端窗）。
#[derive(Default)]
pub(crate) struct WindowRegistry {
    pub(crate) console: Option<(AnyWindowHandle, WeakEntity<MainConsoleView>)>,
    pub(crate) sessions: HashMap<SessionId, (AnyWindowHandle, WeakEntity<RemoteSessionView>)>,
    pub(crate) secondary_sessions:
        HashMap<(SessionId, u16), (AnyWindowHandle, WeakEntity<RemoteSessionView>)>,
    pub(crate) file_transfer_windows:
        HashMap<DeviceId, (AnyWindowHandle, WeakEntity<FileTransferView>)>,
    pub(crate) terminal_windows: HashMap<DeviceId, (AnyWindowHandle, WeakEntity<TerminalView>)>,
    pub(crate) opening_terminals: HashSet<DeviceId>,
}

/// 启动原生 GPUI 事件循环，打开主控制台窗口并持续响应多窗口命令与托盘事件。
pub fn run_native_windows(desktop_runtime: Arc<DesktopRuntime>) {
    record_gui_thread();
    let acceptance_mode = resolve_isolated_acceptance_mode();
    let loopback_host = if acceptance_mode.as_deref() == Some("session-loopback") {
        AcceptanceLoopbackHost::start(&desktop_runtime)
    } else {
        None
    };
    if let Some(mode) = acceptance_mode.as_deref() {
        prepare_acceptance_fixture(&desktop_runtime, mode, loopback_host.as_ref());
    }
    let loopback_launch = loopback_host
        .as_ref()
        .map(|h| (h.share_ticket.clone(), h.pin.clone()));
    let runtime_for_cleanup = desktop_runtime.runtime_handle.clone();

    let enable_tray = acceptance_mode.is_none();
    let reopen_cmd_tx = desktop_runtime.window_command_sender();
    let application = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);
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

/// 打开主控制台窗口并绑定关闭拦截与周期性后台增量刷新。
fn open_console_window(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    cx: &mut App,
) -> bool {
    let bridge = desktop_runtime.ui_bridge();
    let rt_for_poll = Arc::clone(&desktop_runtime);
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
                rt_for_poll.trigger_background_devices_refresh();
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

/// 激活并前置已有主控制台窗口；若窗口已销毁则自动重新打开。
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

/// 在 GPUI 主线程执行单个 `WindowCommand`。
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
            open_remote_session_window(desktop_runtime, session, None, registry, cx);
        }
        WindowCommand::OpenSecondaryDisplayWindow {
            session,
            display_id,
        } => {
            open_remote_session_window(desktop_runtime, session, Some(display_id), registry, cx);
        }
        WindowCommand::CloseSecondaryDisplayWindow {
            session_id,
            display_id,
        } => {
            let entry = registry
                .borrow_mut()
                .secondary_sessions
                .remove(&(session_id, display_id));
            if let Some((handle, _)) = entry {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        }
        WindowCommand::FocusSessionWindow { session_id } => {
            let entry = registry.borrow().sessions.get(&session_id).cloned();
            if let Some((handle, _)) = entry {
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            }
        }
        WindowCommand::CloseSessionWindow { session_id } => {
            let mut to_close = Vec::new();
            {
                let mut guard = registry.borrow_mut();
                if let Some((h, _)) = guard.sessions.remove(&session_id) {
                    to_close.push(h);
                }
                let sec_keys: Vec<(SessionId, u16)> = guard
                    .secondary_sessions
                    .keys()
                    .filter(|(sid, _)| *sid == session_id)
                    .copied()
                    .collect();
                for key in sec_keys {
                    if let Some((h, _)) = guard.secondary_sessions.remove(&key) {
                        to_close.push(h);
                    }
                }
            }
            for handle in to_close {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        }
        WindowCommand::FocusConsoleWindow => {
            cx.activate(true);
            focus_or_reopen_console_window(desktop_runtime, registry, quitting, tray_active, cx);
        }
        WindowCommand::OpenConsoleShortcutSettings => {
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
                    let _ = weak_console.update(cx, |view, cx| view.open_keyboard_settings_tab(cx));
                });
            }
        }
        WindowCommand::RefreshConsoleSnapshots => {
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, _, cx| {
                    let _ = weak_console.update(cx, |view, cx| view.refresh_snapshots(cx));
                });
            }
        }
        WindowCommand::RefreshTransferSnapshots => {
            refresh_all_transfer_windows(registry, cx);
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, _, cx| {
                    let _ = weak_console.update(cx, |view, cx| view.refresh_snapshots(cx));
                });
            }
        }
        WindowCommand::OpenFileTransferWindow { device_id } => {
            cx.activate(true);
            open_or_focus_file_transfer_window(desktop_runtime, device_id, registry, cx);
        }
        WindowCommand::OpenTerminalWindow { device_id } => {
            cx.activate(true);
            open_or_focus_terminal_window(desktop_runtime, device_id, registry, cx);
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
                    let _ = weak_console
                        .update(cx, |view, cx| view.open_file_drawer_for(device_id, cx));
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
