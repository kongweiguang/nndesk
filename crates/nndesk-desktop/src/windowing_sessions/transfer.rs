//! 独立双栏文件传输窗口与会话标题/进度批量刷新辅助（`windowing_sessions` 子模块）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_domain::{DeviceId, SessionId};
use nndesk_ui::{ActiveThemePreferences, FileTransferView, RemoteSessionView, i18n::tf};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};
use tracing::warn;

use super::super::{
    FILE_TRANSFER_HEIGHT, FILE_TRANSFER_MIN_HEIGHT, FILE_TRANSFER_MIN_WIDTH, FILE_TRANSFER_WIDTH,
    WindowRegistry,
};
use crate::runtime::DesktopRuntime;

/// 激活已有独立文件传输窗口；若尚未打开则按 `1040×680`（最小 `860×540`）居中创建新原生窗口。
pub(in crate::windowing) fn open_or_focus_file_transfer_window(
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
    if !registry
        .borrow_mut()
        .opening_file_transfers
        .insert(device_id)
    {
        return;
    }

    let device_name = desktop_runtime.resolve_device_display_name(device_id);
    let settings = desktop_runtime.cached_settings();
    let theme_prefs = ActiveThemePreferences {
        preference: settings.theme,
        reduce_motion: settings.reduce_motion,
    };
    let bridge = desktop_runtime.ui_bridge();
    let title = format_file_transfer_window_title(&device_name);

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
    // 幂等关闭守卫：确保无论在 `open_task.await` 落地前早退关闭、常规关闭、实体释放还是开窗失败，
    // `mark_transfer_window_closed` 均精确执行一次，绝不泄漏打开计数或插入已销毁句柄。
    let closed_once = Rc::new(Cell::new(false));
    let closed_for_close = Rc::clone(&closed_once);
    let closed_for_release = Rc::clone(&closed_once);
    desktop_runtime.mark_transfer_window_open(device_id);

    let open_task = gpui_kit::open_window(window_options, cx, move |window, cx| {
        let target_handle = window.window_handle();
        nndesk_ui::register_window_should_close(window, cx, move |_window, _cx| {
            {
                let mut guard = reg_for_close.borrow_mut();
                if guard
                    .file_transfer_windows
                    .get(&device_id)
                    .is_some_and(|(handle, _)| *handle == target_handle)
                {
                    guard.file_transfer_windows.remove(&device_id);
                }
            }
            if !closed_for_close.replace(true) {
                rt_for_close.mark_transfer_window_closed(device_id);
            }
            true
        });

        let entity = cx.new(|cx| {
            FileTransferView::new(device_id, device_name, bridge, theme_prefs, window, cx)
        });
        cx.observe_release(&entity, move |_view, _cx| {
            {
                let mut guard = reg_for_release.borrow_mut();
                if guard
                    .file_transfer_windows
                    .get(&device_id)
                    .is_some_and(|(handle, _)| *handle == target_handle)
                {
                    guard.file_transfer_windows.remove(&device_id);
                }
            }
            if !closed_for_release.replace(true) {
                rt_for_release.mark_transfer_window_closed(device_id);
            }
        })
        .detach();
        entity
    });

    let reg_async = Rc::clone(registry);
    let rt_async = Arc::clone(&desktop_runtime);
    cx.spawn(async move |app| {
        let opened = open_task.await;
        app.update(|_| {
            let mut guard = reg_async.borrow_mut();
            guard.opening_file_transfers.remove(&device_id);
            match opened {
                Ok((any_handle, entity)) => {
                    if !closed_once.get() {
                        guard
                            .file_transfer_windows
                            .insert(device_id, (any_handle, entity.downgrade()));
                    }
                }
                Err(err) => {
                    drop(guard);
                    if !closed_once.replace(true) {
                        rt_async.mark_transfer_window_closed(device_id);
                    }
                    warn!(%device_id, "打开独立双栏文件传输窗口失败：{err}");
                }
            }
        });
    })
    .detach();
}

/// 按当前全局界面语言格式化独立文件传输窗口标题。
pub(in crate::windowing) fn format_file_transfer_window_title(device_name: &str) -> String {
    tf(
        "desktop.window.file_transfer_title",
        &[("name", device_name)],
    )
}

/// 按当前全局界面语言格式化主会话或拆出副屏窗口标题。
pub(in crate::windowing) fn format_session_window_title(
    device_name: &str,
    secondary_display_id: Option<u16>,
) -> String {
    match secondary_display_id {
        Some(did) => {
            let display = (did + 1).to_string();
            tf(
                "desktop.window.secondary_session_title",
                &[("name", device_name), ("display", &display)],
            )
        }
        None => tf("desktop.window.session_title", &[("name", device_name)]),
    }
}

/// 界面语言切换后刷新全部主/副屏远程会话窗口标题并触发重绘，同时回收已失效句柄。
pub(in crate::windowing) fn refresh_all_session_titles_and_notify(
    desktop_runtime: &Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let sessions: Vec<(SessionId, AnyWindowHandle, WeakEntity<RemoteSessionView>)> = registry
        .borrow()
        .sessions
        .iter()
        .map(|(sid, (handle, weak))| (*sid, *handle, weak.clone()))
        .collect();
    let mut dead_sessions = Vec::new();
    for (sid, handle, weak) in sessions {
        let title = desktop_runtime
            .find_viewer_session_by_id(sid)
            .map(|session| format_session_window_title(&session.device_name(), None));
        let updated = handle.update(cx, |_, window, cx| {
            if let Some(title) = title.as_deref() {
                window.set_window_title(title);
            }
            let _ = weak.update(cx, |_, cx| cx.notify());
            window.refresh();
        });
        if updated.is_err() {
            dead_sessions.push(sid);
        }
    }
    if !dead_sessions.is_empty() {
        let mut guard = registry.borrow_mut();
        for sid in dead_sessions {
            guard.sessions.remove(&sid);
        }
    }

    let secondary: Vec<(
        (SessionId, u16),
        AnyWindowHandle,
        WeakEntity<RemoteSessionView>,
    )> = registry
        .borrow()
        .secondary_sessions
        .iter()
        .map(|(key, (handle, weak))| (*key, *handle, weak.clone()))
        .collect();
    let mut dead_secondary = Vec::new();
    for ((sid, did), handle, weak) in secondary {
        let title = desktop_runtime
            .find_viewer_session_by_id(sid)
            .map(|session| format_session_window_title(&session.device_name(), Some(did)));
        let updated = handle.update(cx, |_, window, cx| {
            if let Some(title) = title.as_deref() {
                window.set_window_title(title);
            }
            let _ = weak.update(cx, |_, cx| cx.notify());
            window.refresh();
        });
        if updated.is_err() {
            dead_secondary.push((sid, did));
        }
    }
    if !dead_secondary.is_empty() {
        let mut guard = registry.borrow_mut();
        for key in dead_secondary {
            guard.secondary_sessions.remove(&key);
        }
    }
}

/// 增量刷新全部已打开的文件传输独立窗口队列进度。
pub(in crate::windowing) fn refresh_all_transfer_windows(
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let entries: Vec<(DeviceId, AnyWindowHandle, WeakEntity<FileTransferView>)> = registry
        .borrow()
        .file_transfer_windows
        .iter()
        .map(|(did, (handle, weak))| (*did, *handle, weak.clone()))
        .collect();
    let mut dead_ids = Vec::new();
    for (did, handle, weak) in entries {
        if handle
            .update(cx, |_, _, cx| {
                let _ = weak.update(cx, |view, cx| view.refresh_transfers(cx));
            })
            .is_err()
        {
            dead_ids.push(did);
        }
    }
    if !dead_ids.is_empty() {
        let mut guard = registry.borrow_mut();
        for did in dead_ids {
            guard.file_transfer_windows.remove(&did);
        }
    }
}
