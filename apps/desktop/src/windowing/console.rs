//! 主控制台窗口创建、隐藏/恢复前置与入站被控状态同步编排。
//!
//! @author kongweiguang

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions,
    component::TitleBar, px, size,
};
use nndesk_ui::{MainConsoleView, application_title};
use tracing::warn;

use super::WindowRegistry;
use crate::{runtime::DesktopRuntime, tray::DesktopTray};

const CONSOLE_WIDTH: f32 = 980.0;
const CONSOLE_HEIGHT: f32 = 640.0;
const CONSOLE_MIN_WIDTH: f32 = 780.0;
const CONSOLE_MIN_HEIGHT: f32 = 520.0;

/// 异步打开主控制台窗口，并在打开完成后冲刷期间排队的视图动作；在途打开期间重复调用安全去重。
pub(super) fn open_console_window(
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
pub(super) fn sync_incoming_host_state(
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
pub(super) fn open_controlled_view_after_no_tray_transition(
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
pub(super) fn focus_or_reopen_console_window(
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

/// 激活并前置主控制台窗口后在视图上下文中执行一次命令回调；
/// 若主控制台正处于异步打开中，将回调入队至窗口创建完成后按序执行，杜绝命令静默丢失。
pub(super) fn activate_console_and_run(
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
