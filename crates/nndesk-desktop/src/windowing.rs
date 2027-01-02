//! GPUI 原生窗口编排根模块：负责主控制台无框窗口（980×640）、单连接多屏会话窗口注册表、
//! 持久化远程终端窗口、独立文件传输窗口、跨窗聚焦前置与托盘生命周期协调。
//!
//! @author kongweiguang

#[path = "windowing_acceptance.rs"]
mod acceptance;
#[path = "windowing_macos_menu.rs"]
mod macos_menu;
#[path = "windowing_sessions.rs"]
mod sessions;
#[path = "windowing_standalone.rs"]
mod standalone;
#[path = "windowing_surface.rs"]
mod surface;
#[path = "windowing_terminals.rs"]
mod terminals;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_domain::{AccessMode, DeviceId, SessionId, StreamProfile};
use nndesk_ui::LocalShortcutAction;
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
pub use standalone::StandaloneCommand;
use terminals::{open_or_focus_terminal_window, refresh_all_window_themes};

use crate::{
    LaunchMode,
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::{record_gui_thread, sync_system_cursor_visibility},
    single_instance::SingleInstanceShutdownHandle,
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

/// 主控制台异步打开期间排队的视图动作回调类型。
pub(crate) type PendingConsoleAction =
    Box<dyn FnOnce(&mut MainConsoleView, &mut gpui_kit::Context<MainConsoleView>)>;

/// GPUI 主线程窗口句柄注册表（支持主会话窗、单连接拆出的副屏窗、文件传输窗与持久化远程终端窗）。
///
/// GPUI 0.3.0 / `gpui-kit 1.2.0` 的 `open_window` 为异步任务，因此额外追踪各类在途打开态与
/// 待主控制台就绪后执行的动作队列，避免并发命令重复创建窗口或静默丢失动作；
/// 主/副屏会话使用单调递增打开令牌区分连续「打开 → 关闭 → 重开」，彻底消除异步完成时的 ABA 竞态。
#[derive(Default)]
pub(crate) struct WindowRegistry {
    pub(crate) console: Option<(AnyWindowHandle, WeakEntity<MainConsoleView>)>,
    pub(crate) console_opening: bool,
    pub(crate) pending_console_actions: Vec<PendingConsoleAction>,
    pub(crate) next_open_token: u64,
    pub(crate) sessions: HashMap<SessionId, (AnyWindowHandle, WeakEntity<RemoteSessionView>)>,
    pub(crate) opening_sessions: HashMap<SessionId, u64>,
    pub(crate) secondary_sessions:
        HashMap<(SessionId, u16), (AnyWindowHandle, WeakEntity<RemoteSessionView>)>,
    pub(crate) opening_secondary_sessions: HashMap<(SessionId, u16), u64>,
    pub(crate) file_transfer_windows:
        HashMap<DeviceId, (AnyWindowHandle, WeakEntity<FileTransferView>)>,
    pub(crate) opening_file_transfers: HashSet<DeviceId>,
    pub(crate) terminal_windows: HashMap<DeviceId, (AnyWindowHandle, WeakEntity<TerminalView>)>,
    pub(crate) opening_terminals: HashSet<DeviceId>,
    pub(crate) standalone_windows: HashMap<SessionId, standalone::StandaloneWindow>,
    pub(crate) opening_standalone_windows: HashMap<SessionId, standalone::PendingStandalone>,
    pub(crate) was_controlled: Rc<Cell<bool>>,
}

impl WindowRegistry {
    /// 分配单调递增的异步开窗令牌，用于消除同一键在「关闭后立即重开」场景下的 ABA 误销。
    fn alloc_open_token(&mut self) -> u64 {
        self.next_open_token = self.next_open_token.wrapping_add(1).max(1);
        self.next_open_token
    }

    /// 尝试登记主会话异步开窗；若同 `session_id` 已在途则返回 `None` 去重。
    pub(crate) fn begin_session_open(&mut self, session_id: SessionId) -> Option<u64> {
        if self.opening_sessions.contains_key(&session_id) {
            return None;
        }
        let token = self.alloc_open_token();
        self.opening_sessions.insert(session_id, token);
        Some(token)
    }

    /// 仅当在途令牌与当前登记值完全一致时消费并返回 `true`，防止已取消的旧任务误拔新请求令牌。
    pub(crate) fn finish_session_open(&mut self, session_id: SessionId, token: u64) -> bool {
        if self.opening_sessions.get(&session_id) == Some(&token) {
            self.opening_sessions.remove(&session_id);
            true
        } else {
            false
        }
    }

    /// 取消指定会话在途的主窗与全部副屏开窗请求。
    pub(crate) fn cancel_session_open(&mut self, session_id: SessionId) {
        self.opening_sessions.remove(&session_id);
        self.cancel_secondary_opens_for_session(session_id);
    }

    /// 尝试登记独立副屏异步开窗；若同 `(session_id, display_id)` 已在途则返回 `None` 去重。
    pub(crate) fn begin_secondary_session_open(
        &mut self,
        session_id: SessionId,
        display_id: u16,
    ) -> Option<u64> {
        let key = (session_id, display_id);
        if self.opening_secondary_sessions.contains_key(&key) {
            return None;
        }
        let token = self.alloc_open_token();
        self.opening_secondary_sessions.insert(key, token);
        Some(token)
    }

    /// 仅当在途副屏令牌与当前登记值一致时消费并返回 `true`，防止旧开窗回包误杀新副屏窗。
    pub(crate) fn finish_secondary_session_open(
        &mut self,
        session_id: SessionId,
        display_id: u16,
        token: u64,
    ) -> bool {
        let key = (session_id, display_id);
        if self.opening_secondary_sessions.get(&key) == Some(&token) {
            self.opening_secondary_sessions.remove(&key);
            true
        } else {
            false
        }
    }

    /// 取消指定独立副屏的在途开窗请求。
    pub(crate) fn cancel_secondary_session_open(&mut self, session_id: SessionId, display_id: u16) {
        self.opening_secondary_sessions
            .remove(&(session_id, display_id));
    }

    /// 取消某主会话下全部在途独立副屏开窗请求，防止主窗关闭后残留孤儿副屏窗。
    pub(crate) fn cancel_secondary_opens_for_session(&mut self, session_id: SessionId) {
        self.opening_secondary_sessions
            .retain(|(sid, _), _| *sid != session_id);
    }
}

/// 以默认交互式模式启动原生 GPUI 事件循环（兼容旧调用方）。
pub fn run_native_windows(
    desktop_runtime: Arc<DesktopRuntime>,
    single_instance_shutdown: Option<SingleInstanceShutdownHandle>,
) {
    run_native_windows_with_mode(
        desktop_runtime,
        single_instance_shutdown,
        LaunchMode::Interactive,
    );
}

/// 启动原生 GPUI 事件循环：
/// - 托盘可用且非隔离验收模式时切换为 `QuitMode::Explicit`，确保主控台未打开或隐藏时关闭子窗口绝不退出进程；
/// - 静默启动模式（`MinimizedToTray`）仅在托盘成功创建且非验收模式时延迟创建主控制台窗口；
/// - 应用级唯一 1 秒节拍同时承担后台设备刷新、主控制台快照刷新（若存活）与托盘入站状态同步，
///   彻底避免随窗口反复开合重复派生定时器。
pub fn run_native_windows_with_mode(
    desktop_runtime: Arc<DesktopRuntime>,
    single_instance_shutdown: Option<SingleInstanceShutdownHandle>,
    launch_mode: LaunchMode,
) {
    record_gui_thread();
    crate::win_taskbar_identity::apply_process_taskbar_identity();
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
        crate::win_key_message::install_on_gui_thread();
        let os_locale = crate::runtime::detect_system_locale_tag();
        nndesk_ui::i18n::init_system_locale(os_locale.as_deref());
        nndesk_ui::i18n::apply_language_preference(desktop_runtime.cached_settings().language);
        nndesk_ui::bind_remote_passthrough_keys(cx);
        let was_controlled = Rc::new(Cell::new(false));
        let registry = Rc::new(RefCell::new(WindowRegistry {
            was_controlled: Rc::clone(&was_controlled),
            ..WindowRegistry::default()
        }));
        let quitting = Rc::new(Cell::new(false));
        let tray = if enable_tray {
            DesktopTray::try_create().map(Rc::new)
        } else {
            None
        };
        let tray_active = tray.is_some();
        if tray_active && enable_tray {
            // Windows/Linux 默认在最后一个窗口关闭时自动退出；托盘常驻模式下主控制台可未创建或已隐藏，
            // 必须切换为显式退出模式，防止关闭会话/文件传输/终端窗意外终止后台驻留进程。
            cx.set_quit_mode(gpui_kit::QuitMode::Explicit);
        }
        macos_menu::install_platform_app_menus(
            Rc::clone(&registry),
            Rc::clone(&quitting),
            tray_active,
            single_instance_shutdown.clone(),
            cx,
        );

        let start_silent = launch_mode == LaunchMode::MinimizedToTray
            && tray.as_ref().is_some_and(|t| t.supports_silent_startup())
            && enable_tray;
        if !start_silent {
            open_console_window(
                Arc::clone(&desktop_runtime),
                &registry,
                &quitting,
                tray_active,
                true,
                cx,
            );
        }
        let transitioned_to_controlled = sync_incoming_host_state(
            &desktop_runtime,
            &registry,
            tray.as_ref(),
            &was_controlled,
            cx,
        );
        open_controlled_view_after_no_tray_transition(
            transitioned_to_controlled,
            Arc::clone(&desktop_runtime),
            &registry,
            &quitting,
            tray.as_ref(),
            cx,
        );

        let cmd_rx = desktop_runtime.take_window_command_receiver();
        let rt_for_windows = Arc::clone(&desktop_runtime);
        let reg_for_loop = Rc::clone(&registry);
        let quit_for_loop = Rc::clone(&quitting);
        let tray_for_loop = tray.clone();
        let si_shutdown_for_loop = single_instance_shutdown.clone();
        cx.spawn(async move |app| {
            let mut last_tray_retry = Instant::now();
            loop {
                app.background_executor()
                    .timer(Duration::from_millis(30))
                    .await;
                if let Some(tray_handle) = &tray_for_loop {
                    while let Some(action) = tray_handle.poll_action() {
                        let rt = Arc::clone(&rt_for_windows);
                        let reg = Rc::clone(&reg_for_loop);
                        let quit_flag = Rc::clone(&quit_for_loop);
                        let si_handle = si_shutdown_for_loop.clone();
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
                            TrayAction::OpenBeingControlled => {
                                activate_console_and_run(
                                    rt,
                                    &reg,
                                    &quit_flag,
                                    tray_active,
                                    cx,
                                    |view, cx| view.open_being_controlled_view(cx),
                                );
                            }
                            TrayAction::DisconnectAllControllers => {
                                if let Err(err) =
                                    rt.ui_bridge().disconnect_all_incoming_controllers()
                                {
                                    warn!("托盘断开全部入站远控失败：{err}");
                                }
                                let was_controlled = { reg.borrow().was_controlled.clone() };
                                let transitioned = sync_incoming_host_state(
                                    &rt,
                                    &reg,
                                    Some(tray_handle),
                                    &was_controlled,
                                    cx,
                                );
                                open_controlled_view_after_no_tray_transition(
                                    transitioned,
                                    Arc::clone(&rt),
                                    &reg,
                                    &quit_flag,
                                    Some(tray_handle),
                                    cx,
                                );
                            }
                            TrayAction::Quit => {
                                if let Some(h) = &si_handle {
                                    h.begin_shutdown();
                                }
                                quit_flag.set(true);
                                cx.quit();
                            }
                        });
                    }
                }
                if last_tray_retry.elapsed() >= Duration::from_secs(1) {
                    last_tray_retry = Instant::now();
                    let rt = Arc::clone(&rt_for_windows);
                    let reg = Rc::clone(&reg_for_loop);
                    let tray_handle = tray_for_loop.clone();
                    app.update(|cx| {
                        // 将 1 秒后台设备刷新与控制台快照刷新提升至应用级单循环，
                        // 使静默驻留态与主控制台反复开合场景均保持唯一后台节拍。
                        rt.trigger_background_devices_refresh();
                        let console = { reg.borrow().console.clone() };
                        if let Some((handle, weak_console)) = console {
                            let console_alive = handle.update(cx, |_, _, cx| {
                                weak_console
                                    .update(cx, |view, cx| view.refresh_snapshots(cx))
                                    .is_ok()
                            });
                            if !matches!(console_alive, Ok(true)) {
                                let mut guard = reg.borrow_mut();
                                if guard
                                    .console
                                    .as_ref()
                                    .is_some_and(|(current, _)| *current == handle)
                                {
                                    guard.console = None;
                                }
                            }
                        }
                        if let Some(tray_handle) = tray_handle {
                            let controllers = rt.incoming_controller_snapshots();
                            tray_handle.sync_incoming_controllers(&controllers);
                        }
                    });
                }
                if let Some(rx) = &cmd_rx {
                    while let Ok(cmd) = rx.try_recv() {
                        let rt = Arc::clone(&rt_for_windows);
                        let reg = Rc::clone(&reg_for_loop);
                        let quit_flag = Rc::clone(&quit_for_loop);
                        let si_handle = si_shutdown_for_loop.clone();
                        app.update(|cx| {
                            handle_window_command(
                                cmd,
                                rt,
                                &reg,
                                &quit_flag,
                                tray_for_loop.as_ref(),
                                si_handle.as_ref(),
                                cx,
                            )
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

/// 异步打开主控制台窗口，并在打开完成后冲刷期间排队的视图动作；在途打开期间重复调用安全去重。
fn open_console_window(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    quit_on_failure: bool,
    cx: &mut App,
) {
    {
        let mut guard = registry.borrow_mut();
        if guard.console.is_some() || guard.console_opening {
            return;
        }
        guard.console_opening = true;
    }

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
    let open_task = gpui_kit::open_window(window_options, cx, move |window, cx| {
        nndesk_ui::register_window_should_close(window, cx, move |window, _cx| {
            if quit_flag.get() || !tray_active {
                true
            } else {
                if !crate::win_window_ops::hide_console_window_to_tray(window) {
                    window.minimize_window();
                }
                false
            }
        });

        cx.new(|cx| MainConsoleView::new(bridge, window, cx))
    });

    let reg_async = Rc::clone(registry);
    cx.spawn(async move |app| {
        let opened = open_task.await;
        app.update(|cx| match opened {
            Ok((any_handle, entity)) => {
                let pending_actions = {
                    let mut guard = reg_async.borrow_mut();
                    guard.console_opening = false;
                    guard.console = Some((any_handle, entity.downgrade()));
                    std::mem::take(&mut guard.pending_console_actions)
                };
                // 异步开窗期间可能发生语言切换或快照更新，就绪后补刷标题与快照并按序冲刷排队动作；
                // 若窗口在落地前已销毁则立即清理注册表，避免残留死句柄。
                let has_pending = !pending_actions.is_empty();
                let alive = any_handle.update(cx, |_, window, cx| {
                    window.set_window_title(application_title());
                    if has_pending {
                        window.activate_window();
                    }
                    entity.update(cx, |view, cx| {
                        view.refresh_snapshots(cx);
                        for action in pending_actions {
                            action(view, cx);
                        }
                    });
                });
                if alive.is_err() {
                    let mut guard = reg_async.borrow_mut();
                    if guard
                        .console
                        .as_ref()
                        .is_some_and(|(current, _)| *current == any_handle)
                    {
                        guard.console = None;
                    }
                }
            }
            Err(err) => {
                {
                    let mut guard = reg_async.borrow_mut();
                    guard.console_opening = false;
                    guard.pending_console_actions.clear();
                }
                warn!("打开 nnDesk 主控制台窗口失败：{err}");
                if quit_on_failure {
                    cx.quit();
                }
            }
        });
    })
    .detach();
}

/// 同步控制台与托盘的入站控制器快照；克隆注册项后再更新 GPUI，避免持有注册表借用重入。
fn sync_incoming_host_state(
    desktop_runtime: &Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    tray: Option<&Rc<DesktopTray>>,
    was_controlled: &Rc<Cell<bool>>,
    cx: &mut App,
) -> bool {
    let console = { registry.borrow().console.clone() };
    if let Some((handle, weak_console)) = console {
        let console_alive = handle.update(cx, |_, _, cx| {
            weak_console
                .update(cx, |view, cx| view.refresh_snapshots(cx))
                .is_ok()
        });
        if !matches!(console_alive, Ok(true)) {
            let mut guard = registry.borrow_mut();
            if guard
                .console
                .as_ref()
                .is_some_and(|(current, _)| *current == handle)
            {
                guard.console = None;
            }
        }
    }

    let controllers = desktop_runtime.incoming_controller_snapshots();
    let now_controlled = !controllers.is_empty();
    let transitioned_to_controlled = !was_controlled.replace(now_controlled) && now_controlled;
    if let Some(tray) = tray {
        tray.sync_incoming_controllers(&controllers);
    }
    transitioned_to_controlled
}

/// 无系统托盘时，在首次出现入站控制器后打开并展开主控制台，避免远控状态只在后台生效。
fn open_controlled_view_after_no_tray_transition(
    transitioned_to_controlled: bool,
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray: Option<&Rc<DesktopTray>>,
    cx: &mut App,
) {
    if transitioned_to_controlled && tray.is_none() {
        activate_console_and_run(
            desktop_runtime,
            registry,
            quitting,
            false,
            cx,
            |view, cx| view.open_being_controlled_view(cx),
        );
    }
}

/// 激活并前置已有主控制台窗口，恢复隐藏态；窗口已销毁时异步重新打开控制台。
/// 返回 `true` 表示主控制台已存在且可立即交互，`false` 表示正在异步打开中。
fn focus_or_reopen_console_window(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    cx: &mut App,
) -> bool {
    let entry = registry.borrow().console.clone();
    if let Some((handle, weak_console)) = entry {
        let restored = handle.update(cx, |_, window, cx| {
            let was_hidden = crate::win_window_ops::restore_console_window_from_tray(window);
            if !was_hidden {
                window.activate_window();
            }
            let _ = weak_console.update(cx, |view, cx| view.refresh_snapshots(cx));
            was_hidden
        });
        if let Ok(was_hidden) = restored {
            if was_hidden {
                // 等待异步 `SW_SHOW` / `SW_RESTORE` 落地后再激活一次，避免窗口尚未可见时落空并减少 GPUI 冗余合成 Alt 键。
                cx.spawn(async move |app| {
                    app.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                    app.update(|cx| {
                        let _ = handle.update(cx, |_, window, _| window.activate_window());
                    });
                })
                .detach();
            }
            return true;
        }
        registry.borrow_mut().console = None;
    }
    open_console_window(desktop_runtime, registry, quitting, tray_active, false, cx);
    false
}

/// 在 GPUI 主线程处理窗口请求，并将被控状态命令同步到控制台与系统托盘。
fn handle_window_command(
    cmd: WindowCommand,
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray: Option<&Rc<DesktopTray>>,
    single_instance_shutdown: Option<&SingleInstanceShutdownHandle>,
    cx: &mut App,
) {
    let tray_active = tray.is_some();
    match cmd {
        WindowCommand::Standalone(command) => {
            standalone::handle(*command, registry, cx);
        }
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
            let entry = {
                let mut guard = registry.borrow_mut();
                guard.cancel_secondary_session_open(session_id, display_id);
                guard.secondary_sessions.remove(&(session_id, display_id))
            };
            if let Some((handle, _)) = entry {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        }
        WindowCommand::FocusSessionWindow { session_id } => {
            let entry = registry.borrow().sessions.get(&session_id).cloned();
            if let Some((handle, _)) = entry
                && let Err(err) = handle.update(cx, |_, window, _| {
                    crate::win_window_ops::focus_session(window)
                })
            {
                warn!(%err, "会话窗口聚焦失败");
            }
        }
        WindowCommand::CloseSessionWindow { session_id } => {
            let mut to_close = Vec::new();
            {
                let mut guard = registry.borrow_mut();
                guard.cancel_session_open(session_id);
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
            activate_console_and_run(
                desktop_runtime,
                registry,
                quitting,
                tray_active,
                cx,
                |v, cx| {
                    v.open_keyboard_settings_tab(cx);
                },
            );
        }
        WindowCommand::AppEditFailed(detail) => {
            if let Some((handle, _)) = registry.borrow().console.clone()
                && let Err(err) = handle.update(cx, |_, window, cx| {
                    drop(window.prompt(
                        gpui_kit::PromptLevel::Critical,
                        nndesk_ui::i18n::t("desktop.dialog.app_save_failed_title"),
                        Some(&detail),
                        &[nndesk_ui::i18n::t("desktop.dialog.ok")],
                        cx,
                    ));
                })
            {
                warn!("显示应用保存错误失败：{err}");
            }
        }
        WindowCommand::ConfigSyncResult { revision, result } => {
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, _, cx| {
                    let _ = weak_console.update(cx, |view, cx| {
                        view.apply_config_sync_result(revision, result, cx);
                    });
                });
            }
        }
        WindowCommand::SettingsSaveFailed(error) => {
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, _, cx| {
                    let _ = weak_console.update(cx, |view, cx| {
                        view.apply_settings_save_rollback_error(error, cx);
                    });
                });
            }
        }
        WindowCommand::UnattendedPasswordResult {
            operation_id,
            cleared,
            result,
        } => {
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = weak_console.update(cx, |view, cx| {
                        view.finish_unattended_password_operation(
                            operation_id,
                            cleared,
                            result,
                            window,
                            cx,
                        );
                    });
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
            activate_console_and_run(
                desktop_runtime,
                registry,
                quitting,
                tray_active,
                cx,
                move |v, cx| v.open_file_drawer_for(device_id, cx),
            );
        }
        WindowCommand::OpenConsolePortForwardDrawer { device_id } => {
            activate_console_and_run(
                desktop_runtime,
                registry,
                quitting,
                tray_active,
                cx,
                move |v, cx| v.open_port_forward_drawer_for(device_id, cx),
            );
        }
        WindowCommand::RefreshAllThemes {
            preference,
            reduce_motion,
        } => {
            refresh_all_window_themes(registry, preference, reduce_motion, cx);
            standalone::refresh_themes(registry, preference, reduce_motion, cx);
        }
        WindowCommand::RefreshLanguage { language } => {
            nndesk_ui::i18n::apply_language_preference(language);
            desktop_runtime.refresh_localized_caches();
            let console = { registry.borrow().console.clone() };
            if let Some((handle, weak_console)) = console {
                let _ = handle.update(cx, |_, window, cx| {
                    window.set_window_title(application_title());
                    let _ = weak_console.update(cx, |view, cx| {
                        view.refresh_snapshots(cx);
                        cx.notify();
                    });
                    window.refresh();
                });
            }
            sessions::refresh_all_session_titles_and_notify(&desktop_runtime, registry, cx);
            terminals::refresh_all_terminal_and_transfer_titles(&desktop_runtime, registry, cx);
            standalone::refresh_language(registry, cx);
            if let Some(tray_handle) = tray {
                let controllers = desktop_runtime.incoming_controller_snapshots();
                tray_handle.refresh_locale(&controllers);
            }
            macos_menu::install_platform_app_menus(
                Rc::clone(registry),
                Rc::clone(quitting),
                tray_active,
                single_instance_shutdown.cloned(),
                cx,
            );
        }
        WindowCommand::SyncSystemCursorVisibility => {
            // P2-01：执行同步并回报真实结果；`sync_system_cursor_visibility` 内部
            // 分配新的单调序号并将结果写入结果槽，供桥接层重试任务精确关联。
            let _ = sync_system_cursor_visibility();
        }
        WindowCommand::SyncIncomingHostState => {
            let was_controlled = { registry.borrow().was_controlled.clone() };
            let transitioned =
                sync_incoming_host_state(&desktop_runtime, registry, tray, &was_controlled, cx);
            open_controlled_view_after_no_tray_transition(
                transitioned,
                Arc::clone(&desktop_runtime),
                registry,
                quitting,
                tray,
                cx,
            );
        }
        WindowCommand::IncomingDisconnectFinished { result } => match result {
            Ok(()) => {
                let console = { registry.borrow().console.clone() };
                if let Some((handle, weak_console)) = console {
                    let _ = handle.update(cx, |_, _, cx| {
                        let _ = weak_console.update(cx, |view, cx| {
                            view.refresh_snapshots(cx);
                            view.show_incoming_notice(
                                nndesk_ui::console::NoticeKind::Info,
                                nndesk_ui::i18n::t("desktop.notice.incoming_disconnected_all"),
                                cx,
                            );
                        });
                    });
                }
            }
            Err(error) => {
                activate_console_and_run(
                    desktop_runtime,
                    registry,
                    quitting,
                    tray_active,
                    cx,
                    move |view, cx| {
                        view.refresh_snapshots(cx);
                        view.show_incoming_notice(
                            nndesk_ui::console::NoticeKind::Error,
                            nndesk_ui::i18n::tf(
                                "desktop.notice.incoming_disconnect_failed",
                                &[("error", &error)],
                            ),
                            cx,
                        );
                    },
                );
            }
        },
        WindowCommand::OpenBeingControlledConsole => {
            activate_console_and_run(
                desktop_runtime,
                registry,
                quitting,
                tray_active,
                cx,
                |v, cx| {
                    v.open_being_controlled_view(cx);
                },
            );
        }
        WindowCommand::SessionLocalShortcut {
            session_id,
            secondary_display_id,
            action,
        } => {
            dispatch_session_local_shortcut(registry, session_id, secondary_display_id, action, cx);
        }
        WindowCommand::QuitApplication => {
            if let Some(h) = single_instance_shutdown {
                h.begin_shutdown();
            }
            quitting.set(true);
            cx.quit();
        }
    }
}

/// 将底层钩子捕获的本地保留快捷键派发到精确的会话/副屏视图并在 GPUI 主线程执行。
fn dispatch_session_local_shortcut(
    registry: &Rc<RefCell<WindowRegistry>>,
    session_id: SessionId,
    secondary_display_id: Option<u16>,
    action: LocalShortcutAction,
    cx: &mut App,
) {
    let entry = {
        let reg = registry.borrow();
        match secondary_display_id {
            Some(display_id) => reg
                .secondary_sessions
                .get(&(session_id, display_id))
                .cloned(),
            None => reg.sessions.get(&session_id).cloned(),
        }
    };
    let Some((handle, weak_view)) = entry else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        let _ = weak_view.update(cx, |view, cx| {
            view.apply_local_shortcut_from_hook(action, window, cx);
        });
    });
}

/// 激活并前置主控制台窗口后在视图上下文中执行一次命令回调；
/// 若主控制台正处于异步打开中，将回调入队至窗口创建完成后按序执行，杜绝命令静默丢失。
fn activate_console_and_run(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    cx: &mut App,
    action: impl FnOnce(&mut MainConsoleView, &mut gpui_kit::Context<MainConsoleView>) + 'static,
) {
    cx.activate(true);
    if focus_or_reopen_console_window(desktop_runtime, registry, quitting, tray_active, cx) {
        let entry = registry.borrow().console.clone();
        if let Some((handle, weak_console)) = entry {
            let _ = handle.update(cx, |_, _, cx| {
                let _ = weak_console.update(cx, action);
            });
            return;
        }
    }
    registry
        .borrow_mut()
        .pending_console_actions
        .push(Box::new(action));
}

#[cfg(test)]
#[path = "../tests/units/windowing_open_tokens.rs"]
mod open_token_tests;
