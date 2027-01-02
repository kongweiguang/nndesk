//! GPUI 原生窗口编排根模块：负责主控制台无框窗口（980×640）、单连接多屏会话窗口注册表、
//! 持久化远程终端窗口、独立文件传输窗口、跨窗聚焦前置与托盘生命周期协调。
//!
//! @author kongweiguang

#[path = "../windowing_acceptance.rs"]
mod acceptance;
mod commands;
mod console;
#[path = "../windowing_macos_menu.rs"]
mod macos_menu;
mod registry;
#[path = "../windowing_sessions.rs"]
mod sessions;
#[path = "../windowing_standalone/mod.rs"]
mod standalone;
#[path = "../windowing_surface.rs"]
mod surface;
#[path = "../windowing_terminals.rs"]
mod terminals;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_proto::{AccessMode, StreamProfile};
use nndesk_ui::SessionLaunchRequest;
use tracing::warn;

use acceptance::{
    AcceptanceLoopbackHost, prepare_acceptance_fixture, resolve_isolated_acceptance_mode,
};
use commands::handle_window_command;
use console::{
    activate_console_and_run, focus_or_reopen_console_window, open_console_window,
    open_controlled_view_after_no_tray_transition, sync_incoming_host_state,
};
pub(crate) use registry::WindowRegistry;
pub use standalone::StandaloneCommand;

use crate::{
    LaunchMode,
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::record_gui_thread,
    single_instance::SingleInstanceShutdownHandle,
    tray::{DesktopTray, TrayAction},
};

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

#[cfg(test)]
#[path = "../../tests/units/windowing_open_tokens.rs"]
mod open_token_tests;
