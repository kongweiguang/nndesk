//! 远程桌面主/副屏窗口与独立双栏文件传输窗口编排（`windowing` 子模块）：
//! - 在窗口创建瞬间提取精确 `SessionWindowTarget` 注入 `DesktopSessionBridge`（绑定精确 HWND 置顶/透明度/小窗与 Win32 RawInput）；
//! - 拆出的独立副屏窗口绑定 `(Arc<LiveViewerSession>, display_id)`，关闭副屏窗口仅发 `UnsubscribeDisplay`，绝不误断主连接或锁屏！
//!
//! @author kongweiguang

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Pixels, Size, TitlebarOptions, WeakEntity,
    WindowBounds, WindowOptions, component::TitleBar, px, size,
};
use nndesk_application::{ControlMessage, RemotePowerAction, ShutdownDeadline};
use nndesk_domain::{DeviceId, SessionId};
use nndesk_ui::{ActiveThemePreferences, FileTransferView, RemoteSessionView, i18n::tf};
use tracing::warn;

use super::{
    FILE_TRANSFER_HEIGHT, FILE_TRANSFER_MIN_HEIGHT, FILE_TRANSFER_MIN_WIDTH, FILE_TRANSFER_WIDTH,
    SESSION_HEIGHT, SESSION_MIN_HEIGHT, SESSION_MIN_WIDTH, SESSION_WIDTH, WindowRegistry,
};
use crate::{
    desktop_prefs::DesktopPrefsManager,
    runtime::DesktopRuntime,
    session_bridge::DesktopSessionBridge,
    session_window_bounds::{
        SessionWindowSlot, TrackedSessionWindowSize, resolve_session_window_bounds,
    },
    viewer_session::{
        LiveViewerSession, SNAPSHOT_POLL_INTERVAL_MS, SnapshotSyncInput,
        should_sync_snapshot_for_event,
    },
    win_window_ops::{SessionWindowTarget, is_session_window_in_mini_mode},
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
pub(super) fn format_file_transfer_window_title(device_name: &str) -> String {
    tf(
        "desktop.window.file_transfer_title",
        &[("name", device_name)],
    )
}

/// 按当前全局界面语言格式化主会话或拆出副屏窗口标题。
pub(super) fn format_session_window_title(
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
pub(super) fn refresh_all_session_titles_and_notify(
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

        let weak_view = entity.downgrade();
        let session_for_pump = Arc::clone(&session);
        let ui_wakeup = match secondary_display_id {
            Some(did) => session_for_pump.display_ui_wakeup(did),
            None => session_for_pump.ui_wakeup(),
        };
        cx.spawn(async move |app| {
            let mut last_snapshot_at = std::time::Instant::now()
                .checked_sub(Duration::from_millis(SNAPSHOT_POLL_INTERVAL_MS))
                .unwrap_or_else(std::time::Instant::now);
            let mut last_seen_cursor_seq = 0u64;
            let mut last_seen_ack_seq = session_for_pump.latest_system_control_ack_seq();
            // 本窗口上次同步的光标脏版本号：变化时立即重绘，静态桌面下无需等待视频帧。
            let cursor_display_id = secondary_display_id
                .or_else(|| session_for_pump.snapshot().active_display_id)
                .unwrap_or(0);
            let mut last_cursor_revision =
                session_for_pump.cursor_revision_for_display(cursor_display_id);
            // 仅在 `(generation, uac_warning)` 变化时同步至视图，避免被动恢复已复位 UI 后被陈旧 `true` 再次弹回横幅。
            let mut last_synced_uac_warning: Option<(nndesk_domain::SessionGeneration, bool)> =
                None;
            // P1：记录上次已应用的 chrome 修订号与会话代次，稳态视频帧到达时跳过快照克隆与整树 `cx.notify()`。
            let mut last_synced_chrome_revision = 0u64;
            let mut last_synced_generation: Option<nndesk_domain::SessionGeneration> = None;
            loop {
                let notified = ui_wakeup.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let latest_frame = match secondary_display_id {
                    Some(did) => session_for_pump.take_latest_decoded_frame_for_display(did),
                    None => session_for_pump.take_latest_decoded_frame_for_render(),
                };
                let pending_cursor = match session_for_pump.cursor_shape_since(last_seen_cursor_seq)
                {
                    Some((seq, shape)) => {
                        last_seen_cursor_seq = seq;
                        Some(shape)
                    }
                    None => None,
                };
                let latest_ack_seq = session_for_pump.latest_system_control_ack_seq();
                let has_pending_acks = latest_ack_seq > last_seen_ack_seq;
                let force_refresh = session_for_pump.take_force_ui_refresh();
                // 光标脏版本号变化（位置/可见性/形状/呈现迁移/能力更新）必须立即触发重绘，
                // 即使当前没有新视频帧到达（静态桌面场景）。
                let active_cursor_display = secondary_display_id
                    .or_else(|| session_for_pump.snapshot().active_display_id)
                    .unwrap_or(0);
                let current_cursor_revision =
                    session_for_pump.cursor_revision_for_display(active_cursor_display);
                let cursor_dirty = current_cursor_revision != last_cursor_revision;
                if cursor_dirty {
                    last_cursor_revision = current_cursor_revision;
                }
                // P1：稳态视频帧不再每帧克隆 `ViewerSessionSnapshot` 或触发整棵 GPUI 树重排；
                // 仅在强制刷新、`chrome_revision` 变更、代次变更或轮询周期到达时先同步快照。
                let current_chrome_revision = session_for_pump.chrome_revision();
                let current_generation = session_for_pump.orchestrator.snapshot().generation;
                let should_sync_snapshot = should_sync_snapshot_for_event(SnapshotSyncInput {
                    force_refresh,
                    chrome_revision: current_chrome_revision,
                    last_synced_chrome_revision,
                    current_generation,
                    last_synced_generation,
                    elapsed_since_last_snapshot_ms: last_snapshot_at.elapsed().as_millis() as u64,
                });
                if latest_frame.is_none()
                    && pending_cursor.is_none()
                    && !has_pending_acks
                    && !should_sync_snapshot
                    && !cursor_dirty
                {
                    let wait_for = Duration::from_millis(SNAPSHOT_POLL_INTERVAL_MS)
                        .saturating_sub(last_snapshot_at.elapsed())
                        .clamp(Duration::from_millis(16), Duration::from_millis(120));
                    tokio::select! {
                        biased;
                        _ = notified => {}
                        _ = app.background_executor().timer(wait_for) => {}
                    }
                    continue;
                }
                // 仅用会话级单调序号驱动窗口唤醒与泵送节奏；真正的回执载荷统一由
                // 该窗口专属 `DesktopSessionBridge` 游标在 `drain_and_apply_system_control_acks` 内消费，
                // 避免窗口泵与渲染轮询各自直读同一队列导致同一条 ACK 被重复提交。
                let drain_pending_acks = if has_pending_acks {
                    last_seen_ack_seq = latest_ack_seq;
                    true
                } else {
                    false
                };
                let next_snapshot = if should_sync_snapshot {
                    last_snapshot_at = std::time::Instant::now();
                    last_synced_chrome_revision = current_chrome_revision;
                    last_synced_generation = Some(current_generation);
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
                        // 必须先应用快照再推入新解码帧：进入新流 `Streaming` 时快照会清空旧代残帧，
                        // 若先推帧再清空会把刚到位的首帧擦掉并触发假等待。
                        if let Some(snap) = next_snapshot {
                            let uac_sync_key = (snap.generation, uac_warning);
                            view.apply_snapshot(snap, cx);
                            if last_synced_uac_warning != Some(uac_sync_key) {
                                view.set_uac_secure_desktop_warning(uac_warning, cx);
                                last_synced_uac_warning = Some(uac_sync_key);
                            }
                        }
                        if let Some(frame) = latest_frame {
                            let presented_seq = frame.frame_seq;
                            if let Some(rendered_img) = view.push_decoded_frame_owned(frame, cx) {
                                match secondary_display_id {
                                    Some(did) => {
                                        session_for_img
                                            .record_rendered_image_for_display(did, rendered_img);
                                        // 帧真正上屏后通知协调器提交到期的光标呈现迁移。
                                        if session_for_img
                                            .record_frame_presented_for_display(did, presented_seq)
                                        {
                                            cx.notify();
                                        }
                                    }
                                    None => {
                                        session_for_img.record_rendered_image(rendered_img);
                                        let active_id = session_for_img
                                            .snapshot()
                                            .active_display_id
                                            .unwrap_or(0);
                                        if session_for_img.record_frame_presented_for_display(
                                            active_id,
                                            presented_seq,
                                        ) {
                                            cx.notify();
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(cursor_shape) = pending_cursor {
                            view.push_cursor_shape(&cursor_shape, cx);
                        }
                        if cursor_dirty {
                            // 光标状态变化：同步最新快照并立即重绘，静态桌面下零延迟响应。
                            view.sync_cursor_snapshot_from_bridge(cx);
                            view.sync_local_cursor_visibility();
                            cx.notify();
                        }
                        if drain_pending_acks {
                            view.drain_and_apply_system_control_acks(cx);
                        }
                        if force_refresh {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    closed_for_pump.set(true);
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
                            // 主窗销毁时同步撤销全部在途副屏开窗令牌，防止异步副屏窗落地后变成孤儿窗。
                            guard.cancel_secondary_opens_for_session(session_id);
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
                            rt_cleanup
                                .reclaim_idle_file_transport(session_cleanup.effective_device_id());
                        });
                    }
                    break;
                }
            }
        })
        .detach();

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
