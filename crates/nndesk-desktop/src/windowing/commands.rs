//! GPUI 主线程窗口命令分发与底层保留快捷键派发。
//!
//! @author kongweiguang

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use gpui_kit::App;
use nndesk_domain::SessionId;
use nndesk_ui::{LocalShortcutAction, application_title};
use tracing::warn;

use super::{
    WindowRegistry,
    console::{
        activate_console_and_run, focus_or_reopen_console_window,
        open_controlled_view_after_no_tray_transition, sync_incoming_host_state,
    },
    macos_menu,
    sessions::{
        self, open_or_focus_file_transfer_window, open_remote_session_window,
        refresh_all_transfer_windows,
    },
    standalone,
    terminals::{self, open_or_focus_terminal_window, refresh_all_window_themes},
};
use crate::{
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::sync_system_cursor_visibility,
    single_instance::SingleInstanceShutdownHandle,
    tray::DesktopTray,
};

/// 在 GPUI 主线程处理窗口请求，并将被控状态命令同步到控制台与系统托盘。
pub(super) fn handle_window_command(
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
