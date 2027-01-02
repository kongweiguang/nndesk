//! 远程桌面主/副屏窗口与独立双栏文件传输窗口编排（`windowing` 子模块）：
//! - 在窗口创建瞬间提取精确 `SessionWindowTarget` 注入 `DesktopSessionBridge`；
//! - 拆出的独立副屏窗口绑定 `(Arc<LiveViewerSession>, display_id)`，关闭副屏窗口仅发 `UnsubscribeDisplay`。
//!
//! @author kongweiguang

#[path = "windowing_sessions/pump.rs"]
mod pump;
#[path = "windowing_sessions/transfer.rs"]
mod transfer;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    App, AppContext as _, Bounds, Pixels, Size, TitlebarOptions, WindowBounds, WindowOptions,
    component::TitleBar, px, size,
};
use nndesk_application::ShutdownDeadline;
use nndesk_domain::{DeviceId, SessionId};
use nndesk_ui::RemoteSessionView;
use tracing::warn;

use super::{SESSION_HEIGHT, SESSION_MIN_HEIGHT, SESSION_MIN_WIDTH, SESSION_WIDTH, WindowRegistry};
use crate::{
    desktop_prefs::DesktopPrefsManager,
    runtime::DesktopRuntime,
    session_bridge::DesktopSessionBridge,
    session_window_bounds::{
        SessionWindowSlot, TrackedSessionWindowSize, resolve_session_window_bounds,
    },
    viewer_session::LiveViewerSession,
    win_window_ops::{SessionWindowTarget, is_session_window_in_mini_mode},
};
pub(super) use transfer::{
    format_file_transfer_window_title, format_session_window_title,
    open_or_focus_file_transfer_window, refresh_all_session_titles_and_notify,
    refresh_all_transfer_windows,
};

/// 会话窗口尺寸幂等落盘参数包，消除长位置参数列表。
struct PersistWindowBoundsArgs<'a> {
    persisted_once: &'a Cell<bool>,
    tracker: &'a RefCell<TrackedSessionWindowSize>,
    prefs: &'a Arc<DesktopPrefsManager>,
    rt_handle: &'a tokio::runtime::Handle,
    device_id: Option<DeviceId>,
    session_id: SessionId,
    secondary_display_id: Option<u16>,
    slot: SessionWindowSlot,
    min_size: Size<Pixels>,
    live_bounds: Option<WindowBounds>,
}

/// 幂等地在窗口关闭或实体释放时把发生变化的常规窗口尺寸投递至后台阻塞线程池落盘，避免阻塞 GPUI 主线程。
/// 无设备 ID 的快速协助/局域网会话也会写入全局 `last_window_size`，以便后续新会话继承用户习惯尺寸。
fn persist_session_window_bounds_once(args: PersistWindowBoundsArgs<'_>) {
    let PersistWindowBoundsArgs {
        persisted_once,
        tracker,
        prefs,
        rt_handle,
        device_id,
        session_id,
        secondary_display_id,
        slot,
        min_size,
        live_bounds,
    } = args;
    if persisted_once.replace(true) {
        return;
    }
    if let Some(bounds) = live_bounds {
        let is_mini = is_session_window_in_mini_mode(session_id, secondary_display_id);
        tracker
            .borrow_mut()
            .record_observation(bounds, is_mini, min_size);
    }
    let Some(next_size) = tracker.borrow().snapshot_if_changed() else {
        return;
    };
    let prefs = Arc::clone(prefs);
    rt_handle.spawn_blocking(move || {
        if let Err(err) = prefs.save_session_window_size_for(device_id, slot, next_size) {
            warn!(?device_id, ?slot, "保存远程会话窗口尺寸失败：{err}");
        }
    });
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
    match secondary_display_id {
        Some(did) => {
            if let Some((existing_handle, _)) = registry
                .borrow()
                .secondary_sessions
                .get(&(session_id, did))
                .cloned()
            {
                if existing_handle
                    .update(cx, |_, window, _| {
                        crate::win_window_ops::focus_session(window)
                    })
                    .is_ok()
                {
                    return;
                }
                registry
                    .borrow_mut()
                    .secondary_sessions
                    .remove(&(session_id, did));
            }
        }
        None => {
            if let Some((existing_handle, _)) = registry.borrow().sessions.get(&session_id).cloned()
            {
                if existing_handle
                    .update(cx, |_, window, _| {
                        crate::win_window_ops::focus_session(window)
                    })
                    .is_ok()
                {
                    return;
                }
                registry.borrow_mut().sessions.remove(&session_id);
            }
        }
    }
    let Some(open_token) = (match secondary_display_id {
        Some(did) => registry
            .borrow_mut()
            .begin_secondary_session_open(session_id, did),
        None => registry.borrow_mut().begin_session_open(session_id),
    }) else {
        return;
    };

    let mut initial_snapshot = session.snapshot();
    if let Some(did) = secondary_display_id {
        initial_snapshot.active_display_id = Some(did);
    }
    let session_title_name = session.device_name();
    let title = format_session_window_title(&session_title_name, secondary_display_id);
    let bridge = DesktopSessionBridge::with_desktop_hooks_ui_and_prefs_for_display(
        Arc::clone(&session),
        secondary_display_id,
        desktop_runtime.window_command_sender(),
        Arc::clone(&desktop_runtime.transfer_manager),
        Arc::clone(&desktop_runtime.port_forward_runtime),
        desktop_runtime.ui_bridge(),
        Arc::clone(&desktop_runtime.prefs),
    );
    let device_name = session_title_name;

    let device_id = session.device_id();
    let slot = match secondary_display_id {
        Some(did) => SessionWindowSlot::Secondary { display_id: did },
        None => SessionWindowSlot::Primary,
    };
    // 按「设备精确记忆 → 全局最近尺寸 → None」三级解析，覆盖快速协助与首次连接的新设备。
    let saved_size = desktop_runtime
        .prefs
        .resolve_session_window_size(device_id, slot);
    let default_size = size(px(SESSION_WIDTH), px(SESSION_HEIGHT));
    let min_size = size(px(SESSION_MIN_WIDTH), px(SESSION_MIN_HEIGHT));
    // 优先使用主控制台所在显示器，确保多屏场景下新远程窗口在用户当前工作屏夹紧并居中。
    let console_handle = registry.borrow().console.as_ref().map(|(h, _)| *h);
    let target_display = console_handle
        .and_then(|handle| {
            handle
                .update(cx, |_, window, cx| window.display(cx))
                .ok()
                .flatten()
        })
        .or_else(|| cx.primary_display());
    let work_area = target_display.and_then(|display| {
        let visible = display.visible_bounds();
        let candidate = if visible.size.width.as_f32() > 0.0 && visible.size.height.as_f32() > 0.0 {
            visible
        } else {
            display.bounds()
        };
        let w = candidate.size.width.as_f32();
        let h = candidate.size.height.as_f32();
        (candidate.origin.x.as_f32().is_finite()
            && candidate.origin.y.as_f32().is_finite()
            && w.is_finite()
            && h.is_finite()
            && w > 0.0
            && h > 0.0)
            .then_some(candidate)
    });
    let resolved_bounds =
        resolve_session_window_bounds(saved_size, work_area, min_size, default_size);
    let initial_baseline_size = resolved_bounds.get_bounds().size;
    let initial_window_bounds = if work_area.is_some() {
        resolved_bounds
    } else {
        let centered = Bounds::centered(None, resolved_bounds.get_bounds().size, cx);
        match resolved_bounds {
            WindowBounds::Maximized(_) => WindowBounds::Maximized(centered),
            WindowBounds::Fullscreen(_) => WindowBounds::Fullscreen(centered),
            WindowBounds::Windowed(_) => WindowBounds::Windowed(centered),
        }
    };

    let window_options = WindowOptions {
        window_bounds: Some(initial_window_bounds),
        window_min_size: Some(min_size),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };

    let rt_for_pump = Arc::clone(&desktop_runtime);
    let prefs_for_bounds = Arc::clone(&desktop_runtime.prefs);
    let rt_handle_for_bounds = desktop_runtime.runtime_handle.clone();
    let session_for_err = Arc::clone(&session);
    let reg_for_cleanup = Rc::clone(registry);
    let closed_early = Rc::new(Cell::new(false));
    let closed_for_should_close = Rc::clone(&closed_early);
    let closed_for_pump = Rc::clone(&closed_early);

    let open_task = gpui_kit::open_window(window_options, cx, move |window, cx| {
        let win_target =
            SessionWindowTarget::from_gpui_window(session_id, secondary_display_id, window);
        bridge.attach_window_on_gui_thread(win_target);
        let bounds_tracker = Rc::new(RefCell::new(TrackedSessionWindowSize::new(
            saved_size,
            initial_baseline_size,
        )));
        let persisted_once = Rc::new(Cell::new(false));
        let tracker_for_close = Rc::clone(&bounds_tracker);
        let once_for_close = Rc::clone(&persisted_once);
        let prefs_for_close = Arc::clone(&prefs_for_bounds);
        let rt_handle_for_close = rt_handle_for_bounds.clone();
        nndesk_ui::register_window_should_close(window, cx, move |window, _cx| {
            closed_for_should_close.set(true);
            // 必须在窗口销毁与小窗矩形清理前采样最终边界，防止丢失最后一次缩放或误存迷你窗尺寸。
            persist_session_window_bounds_once(PersistWindowBoundsArgs {
                persisted_once: &once_for_close,
                tracker: &tracker_for_close,
                prefs: &prefs_for_close,
                rt_handle: &rt_handle_for_close,
                device_id,
                session_id,
                secondary_display_id,
                slot,
                min_size,
                live_bounds: Some(window.window_bounds()),
            });
            // 在窗口 HWND 销毁前主动清回 `PKEY_AppUserModel_ID = VT_EMPTY`，防止 Shell 属性表残留。
            crate::win_taskbar_identity::clear_session_window_taskbar_identity(&win_target);
            true
        });

        let entity =
            cx.new(|cx| RemoteSessionView::new(device_name, initial_snapshot, bridge, window, cx));

        // 无设备 ID 的快速协助/局域网会话同样观测窗口边界，关闭时更新全局最近尺寸兜底。
        let tracker_for_observe = Rc::clone(&bounds_tracker);
        entity.update(cx, |_, cx| {
            cx.observe_window_bounds(window, move |_, window, _| {
                let is_mini = is_session_window_in_mini_mode(session_id, secondary_display_id);
                tracker_for_observe.borrow_mut().record_observation(
                    window.window_bounds(),
                    is_mini,
                    min_size,
                );
            })
            .detach();
        });

        let tracker_for_release = Rc::clone(&bounds_tracker);
        let once_for_release = Rc::clone(&persisted_once);
        let prefs_for_release = Arc::clone(&prefs_for_bounds);
        let rt_handle_for_release = rt_handle_for_bounds.clone();
        cx.observe_release(&entity, move |_view, _cx| {
            // 兜底覆盖未经过 `register_window_should_close` 的编程式关闭、远端断开与快捷键关闭路径。
            persist_session_window_bounds_once(PersistWindowBoundsArgs {
                persisted_once: &once_for_release,
                tracker: &tracker_for_release,
                prefs: &prefs_for_release,
                rt_handle: &rt_handle_for_release,
                device_id,
                session_id,
                secondary_display_id,
                slot,
                min_size,
                live_bounds: None,
            });
        })
        .detach();

        pump::spawn_session_window_pump(
            pump::SessionPumpArgs {
                entity: entity.clone(),
                session: Arc::clone(&session),
                session_id,
                secondary_display_id,
                win_target,
                closed_for_pump: Rc::clone(&closed_for_pump),
                reg_for_cleanup: Rc::clone(&reg_for_cleanup),
                rt_for_pump: Arc::clone(&rt_for_pump),
            },
            cx,
        );

        entity
    });

    let reg_async = Rc::clone(registry);
    let rt_async = Arc::clone(&desktop_runtime);
    cx.spawn(async move |app| {
        let opened = open_task.await;
        app.update(|cx| {
            let still_wanted = match secondary_display_id {
                Some(did) => reg_async
                    .borrow_mut()
                    .finish_secondary_session_open(session_id, did, open_token),
                None => reg_async
                    .borrow_mut()
                    .finish_session_open(session_id, open_token),
            };
            match opened {
                Ok((any_handle, entity)) => {
                    if !still_wanted {
                        // 在途开窗尚未完成时已收到关闭命令，立即销毁刚创建的窗口避免残留孤儿窗。
                        let _ = any_handle.update(cx, |_, window, _| window.remove_window());
                        return;
                    }
                    if closed_early.get() {
                        return;
                    }
                    match secondary_display_id {
                        Some(did) => {
                            reg_async
                                .borrow_mut()
                                .secondary_sessions
                                .insert((session_id, did), (any_handle, entity.downgrade()));
                        }
                        None => {
                            reg_async
                                .borrow_mut()
                                .sessions
                                .insert(session_id, (any_handle, entity.downgrade()));
                        }
                    }
                }
                Err(err) => {
                    warn!("打开远程桌面会话窗口失败：{err}");
                    if let Some(did) = secondary_display_id {
                        let rt_handle = session_for_err.runtime.clone();
                        rt_handle.spawn(async move {
                            let _ = session_for_err.unsubscribe_detached_display(did).await;
                        });
                    } else {
                        rt_async.remove_viewer_session(session_for_err.session_id());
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
        });
    })
    .detach();
}
