//! 远程桌面主/副屏窗口与独立双栏文件传输窗口编排（`windowing` 子模块）：
//! - 在窗口创建瞬间提取精确 `SessionWindowTarget` 注入 `DesktopSessionBridge`（绑定精确 HWND 置顶/透明度/小窗与 Win32 RawInput）；
//! - 拆出的独立副屏窗口绑定 `(Arc<LiveViewerSession>, display_id)`，关闭副屏窗口仅发 `UnsubscribeDisplay`，绝不误断主连接或锁屏！
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_application::{ControlMessage, RemotePowerAction, ShutdownDeadline};
use nndesk_domain::{DeviceId, SessionId};
use nndesk_ui::{ActiveThemePreferences, FileTransferView, RemoteSessionView};
use tracing::warn;

use super::{
    FILE_TRANSFER_HEIGHT, FILE_TRANSFER_MIN_HEIGHT, FILE_TRANSFER_MIN_WIDTH, FILE_TRANSFER_WIDTH,
    SESSION_HEIGHT, SESSION_MIN_HEIGHT, SESSION_MIN_WIDTH, SESSION_WIDTH, WindowRegistry,
};
use crate::{
    runtime::DesktopRuntime, session_bridge::DesktopSessionBridge,
    viewer_session::LiveViewerSession, win_window_ops::SessionWindowTarget,
};

/// 激活已有独立文件传输窗口；若尚未打开则按 `1040×680`（最小 `860×540`）居中创建新原生窗口。
pub(super) fn open_or_focus_file_transfer_window(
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

/// 增量刷新全部已打开的文件传输独立窗口队列进度。
pub(super) fn refresh_all_transfer_windows(registry: &Rc<RefCell<WindowRegistry>>, cx: &mut App) {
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

/// 为指定 `LiveViewerSession` 打开原生主会话窗口（`secondary_display_id == None`）或共享同一底层会话的独立副屏窗口（`Some(display_id)`）。
pub(super) fn open_remote_session_window(
    desktop_runtime: Arc<DesktopRuntime>,
    session: Arc<LiveViewerSession>,
    secondary_display_id: Option<u16>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let session_id = session.session_id();
    if let Some(did) = secondary_display_id
        && let Some((existing_handle, _)) = registry
            .borrow()
            .secondary_sessions
            .get(&(session_id, did))
            .cloned()
    {
        if existing_handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            return;
        }
        registry
            .borrow_mut()
            .secondary_sessions
            .remove(&(session_id, did));
    }

    let mut initial_snapshot = session.snapshot();
    if let Some(did) = secondary_display_id {
        initial_snapshot.active_display_id = Some(did);
    }
    let title = match secondary_display_id {
        Some(did) => format!("{} · 显示屏 {} · nnDesk 副屏", session.device_name, did + 1),
        None => format!("{} · nnDesk 远程桌面", session.device_name),
    };
    let bridge = DesktopSessionBridge::with_desktop_hooks_for_display(
        Arc::clone(&session),
        secondary_display_id,
        desktop_runtime.window_command_sender(),
        Arc::clone(&desktop_runtime.transfer_manager),
        Arc::clone(&desktop_runtime.port_forward_runtime),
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
        let win_target =
            SessionWindowTarget::from_gpui_window(session_id, secondary_display_id, window);
        bridge.attach_window_on_gui_thread(win_target);

        let entity =
            cx.new(|cx| RemoteSessionView::new(device_name, initial_snapshot, bridge, window, cx));

        let weak_view = entity.downgrade();
        let session_for_pump = Arc::clone(&session);
        let ui_wakeup = match secondary_display_id {
            Some(did) => session_for_pump.display_ui_wakeup(did),
            None => session_for_pump.ui_wakeup(),
        };
        cx.spawn(async move |app| {
            let mut last_snapshot_at = std::time::Instant::now()
                .checked_sub(Duration::from_millis(240))
                .unwrap_or_else(std::time::Instant::now);
            loop {
                let notified = ui_wakeup.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let latest_frame = match secondary_display_id {
                    Some(did) => session_for_pump.take_latest_decoded_frame_for_display(did),
                    None => session_for_pump.take_latest_decoded_frame_for_render(),
                };
                let pending_cursor = if secondary_display_id.is_none() {
                    session_for_pump.take_pending_cursor_shape()
                } else {
                    None
                };
                let has_pending_acks = secondary_display_id.is_none()
                    && session_for_pump.has_pending_system_control_acks();
                let force_refresh = session_for_pump.take_force_ui_refresh();
                let should_sync_snapshot =
                    force_refresh || last_snapshot_at.elapsed() >= Duration::from_millis(240);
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
                    let mut s = session_for_pump.snapshot();
                    if let Some(did) = secondary_display_id {
                        s.active_display_id = Some(did);
                    }
                    Some(s)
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
                            match secondary_display_id {
                                Some(did) => {
                                    session_for_img
                                        .record_rendered_image_for_display(did, rendered_img);
                                }
                                None => session_for_img.record_rendered_image(rendered_img),
                            }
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
                    if let Some(did) = secondary_display_id {
                        reg_for_cleanup
                            .borrow_mut()
                            .secondary_sessions
                            .remove(&(session_id, did));
                        let session_cleanup = Arc::clone(&session_for_pump);
                        let rt_handle = session_cleanup.runtime.clone();
                        rt_handle.spawn(async move {
                            let _ = session_cleanup.unsubscribe_detached_display(did).await;
                        });
                    } else {
                        let orphan_secondaries: Vec<AnyWindowHandle> = {
                            let mut guard = reg_for_cleanup.borrow_mut();
                            guard.sessions.remove(&session_id);
                            let keys: Vec<(SessionId, u16)> = guard
                                .secondary_sessions
                                .keys()
                                .filter(|(sid, _)| *sid == session_id)
                                .copied()
                                .collect();
                            keys.into_iter()
                                .filter_map(|k| guard.secondary_sessions.remove(&k).map(|(h, _)| h))
                                .collect()
                        };
                        app.update(|cx| {
                            for h in orphan_secondaries {
                                let _ = h.update(cx, |_, window, _| window.remove_window());
                            }
                        });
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
                    }
                    break;
                }
            }
        })
        .detach();

        entity
    }) {
        Ok((any_handle, entity)) => match secondary_display_id {
            Some(did) => {
                registry
                    .borrow_mut()
                    .secondary_sessions
                    .insert((session_id, did), (any_handle, entity.downgrade()));
            }
            None => {
                registry
                    .borrow_mut()
                    .sessions
                    .insert(session_id, (any_handle, entity.downgrade()));
            }
        },
        Err(err) => {
            warn!("打开远程桌面会话窗口失败：{err}");
            if let Some(did) = secondary_display_id {
                let rt_handle = session_for_err.runtime.clone();
                rt_handle.spawn(async move {
                    let _ = session_for_err.unsubscribe_detached_display(did).await;
                });
            } else {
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
}
