//! 独立应用窗口线程命令。
//! @author kongweiguang

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_media::AtomicLatestFrameSlot;
use nndesk_proto::SessionId;
use nndesk_session_core::{ReliableInputEvent, ports::media::DecodedFrame};
use nndesk_ui::{
    AppWindowInputEvent, StandaloneAppLocalAction, StandaloneAppWindowBridge,
    StandaloneAppWindowSnapshot, StandaloneAppWindowView,
};
use tracing::warn;

use super::{SESSION_HEIGHT, SESSION_MIN_HEIGHT, SESSION_MIN_WIDTH, SESSION_WIDTH, WindowRegistry};
use crate::{
    win_key_hook::{
        HookLocalAction, KeyboardCaptureMode, KeyboardHookHandle, register_keyboard_capture_hook,
    },
    win_window_icon::WindowIconGuard,
    win_window_ops::SessionWindowTarget,
};

/// 本地窗口壳标识独立于远端窗口和流代次，重连后仍可复用。
pub enum StandaloneCommand {
    Upsert {
        shell_id: SessionId,
        snapshot: Box<StandaloneAppWindowSnapshot>,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        frames: Option<Arc<AtomicLatestFrameSlot<DecodedFrame>>>,
    },
    Focus {
        shell_id: SessionId,
    },
    Close {
        shell_id: SessionId,
    },
}

type FrameSlot = Arc<AtomicLatestFrameSlot<DecodedFrame>>;

/// 槽位与窗口绑定在 GUI 线程一起替换，不将异步消息中的旧帧贴上新代次。
struct PresentedStream {
    binding: (u64, Option<u16>, u64),
    frames: Option<FrameSlot>,
}

/// 独立应用窗口异步创建期间的在途命令合批状态，防止 `open_window` 尚未落地时丢失更新、聚焦或关闭请求。
#[derive(Default)]
pub(crate) struct PendingStandalone {
    latest_upsert: Option<(
        StandaloneAppWindowSnapshot,
        Arc<dyn StandaloneAppWindowBridge>,
        Option<FrameSlot>,
    )>,
    focus_requested: bool,
    close_requested: bool,
}

pub(crate) struct StandaloneWindow {
    handle: AnyWindowHandle,
    view: WeakEntity<StandaloneAppWindowView>,
    target: SessionWindowTarget,
    icon: Option<WindowIconGuard>,
    icon_png: Option<Arc<[u8]>>,
    stream: Rc<RefCell<PresentedStream>>,
    _hook: Arc<KeyboardHookHandle>,
    bridge: Arc<Mutex<Arc<dyn StandaloneAppWindowBridge>>>,
    target_generation: Arc<AtomicU64>,
}

/// 仅由窗口线程维护外壳与窗口绑定，网络线程只能投递命令。
pub(super) fn handle(
    command: StandaloneCommand,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    match command {
        StandaloneCommand::Upsert {
            shell_id,
            snapshot,
            bridge,
            frames,
        } => {
            let snapshot = *snapshot;
            let existing = registry
                .borrow()
                .standalone_windows
                .get(&shell_id)
                .map(|entry| {
                    (
                        entry.handle,
                        entry.view.clone(),
                        Arc::clone(&entry.target_generation),
                        Rc::clone(&entry.stream),
                        Arc::clone(&entry.bridge),
                    )
                });
            if let Some((handle, view, target_generation, stream, shared_bridge)) = existing {
                let binding = snapshot.binding();
                let snapshot_generation = snapshot.generation;
                let icon_png = snapshot.icon_png.clone();
                target_generation.store(snapshot_generation, Ordering::Release);
                let applied = handle.update(cx, |_, window, app| {
                    view.update(app, |view, cx| {
                        // 桥接、快照、帧槽在同一 GUI 线程临界区提交；自动激活和首帧计时只在此后触发。
                        view.apply_binding(snapshot, bridge.clone(), window, cx);
                        *stream.borrow_mut() = PresentedStream { binding, frames };
                        *shared_bridge
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner()) = bridge;
                    })
                });
                if matches!(applied, Ok(Ok(()))) {
                    if let Some(entry) = registry.borrow_mut().standalone_windows.get_mut(&shell_id)
                        && entry.icon_png != icon_png
                    {
                        entry.icon.take();
                        entry.icon =
                            icon_png.as_deref().and_then(|png| {
                                match WindowIconGuard::apply(&entry.target, png) {
                                    Ok(icon) => Some(icon),
                                    Err(error) => {
                                        warn!(%error, "设置应用窗口图标失败");
                                        None
                                    }
                                }
                            });
                        entry.icon_png = icon_png;
                    }
                    return;
                }
                registry.borrow_mut().standalone_windows.remove(&shell_id);
                return;
            }
            if let Some(pending) = registry
                .borrow_mut()
                .opening_standalone_windows
                .get_mut(&shell_id)
            {
                pending.latest_upsert = Some((snapshot, bridge, frames));
                pending.close_requested = false;
                return;
            }
            open(shell_id, snapshot, bridge, frames, registry, cx);
        }
        StandaloneCommand::Focus { shell_id } => {
            let handle = registry
                .borrow()
                .standalone_windows
                .get(&shell_id)
                .map(|entry| entry.handle);
            if let Some(handle) = handle {
                let _ = handle.update(cx, |_, window, _| {
                    crate::win_window_ops::focus_session(window)
                });
            } else if let Some(pending) = registry
                .borrow_mut()
                .opening_standalone_windows
                .get_mut(&shell_id)
            {
                pending.focus_requested = true;
            }
        }
        StandaloneCommand::Close { shell_id } => {
            let entry = {
                let mut guard = registry.borrow_mut();
                if let Some(pending) = guard.opening_standalone_windows.get_mut(&shell_id) {
                    pending.latest_upsert = None;
                    pending.focus_requested = false;
                    pending.close_requested = true;
                }
                guard.standalone_windows.remove(&shell_id)
            };
            if let Some(mut entry) = entry {
                crate::win_taskbar_identity::clear_session_window_taskbar_identity(&entry.target);
                entry.icon.take();
                let _ = entry.handle.update(cx, |_, window, cx| {
                    let _ = entry.view.update(cx, |view, _| view.close(window));
                    window.remove_window();
                });
            }
        }
    }
}

/// 使用实体及句柄的同一生命周期管理原生图标、解绑和图像资源。
fn open(
    shell_id: SessionId,
    snapshot: StandaloneAppWindowSnapshot,
    bridge: Arc<dyn StandaloneAppWindowBridge>,
    frames: Option<FrameSlot>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(SESSION_WIDTH), px(SESSION_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(px(SESSION_MIN_WIDTH), px(SESSION_MIN_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some(snapshot.app_name.clone().into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };
    let binding = snapshot.binding();
    let icon_png = snapshot.icon_png.clone();
    let stream = Rc::new(RefCell::new(PresentedStream { binding, frames }));
    let stream_for_pump = Rc::clone(&stream);
    let registry_for_close = Rc::clone(registry);
    let bridge_on_failure = Arc::clone(&bridge);
    let shared_bridge = Arc::new(Mutex::new(bridge));
    let target_generation = Arc::new(AtomicU64::new(binding.2));
    let shared_bridge_for_window = Arc::clone(&shared_bridge);
    let generation_for_window = Arc::clone(&target_generation);
    // 窗口实体暂存槽与早退关闭标记：确保 `opening_standalone_windows` 与 `standalone_windows`
    // 严格互斥，在 `open_task.await` 同一临界区完成状态迁移，消除在途命令乱序回放竞态。
    let built_window: Rc<RefCell<Option<StandaloneWindow>>> = Rc::new(RefCell::new(None));
    let built_window_for_build = Rc::clone(&built_window);
    let closed_before_ready = Rc::new(Cell::new(false));
    let closed_for_hook = Rc::clone(&closed_before_ready);
    registry
        .borrow_mut()
        .opening_standalone_windows
        .insert(shell_id, PendingStandalone::default());
    let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
        let target = SessionWindowTarget::from_gpui_window(shell_id, None, window);
        if let Err(error) = crate::win_taskbar_identity::assign_standalone_app_taskbar_identity(
            &target, shell_id, 0,
        ) {
            warn!(%error, "设置应用窗口任务栏身份失败");
        }
        let icon = icon_png
            .as_deref()
            .and_then(|png| match WindowIconGuard::apply(&target, png) {
                Ok(icon) => Some(icon),
                Err(error) => {
                    warn!(%error, "设置应用窗口图标失败");
                    None
                }
            });
        let initial_bridge = shared_bridge
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let entity =
            cx.new(|cx| StandaloneAppWindowView::new(snapshot, initial_bridge, window, cx));
        let hwnd = target.win32_hwnd.unwrap_or(0);
        let (action_tx, action_rx) = std_mpsc::channel::<StandaloneAppLocalAction>();
        let hook_bridge = Arc::clone(&shared_bridge);
        let hook_sender: Arc<dyn Fn(ReliableInputEvent) + Send + Sync> = Arc::new(move |ev| {
            let event = match ev {
                ReliableInputEvent::Key {
                    scancode,
                    hid_usage,
                    state,
                    modifiers,
                } => AppWindowInputEvent::Key {
                    scancode,
                    hid_usage,
                    state,
                    modifiers,
                },
                ReliableInputEvent::UnicodeText { text } => AppWindowInputEvent::Text { text },
                ReliableInputEvent::ReleaseAllModifiers => AppWindowInputEvent::ReleaseAllModifiers,
                _ => return,
            };
            let bridge = hook_bridge
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone();
            bridge.send_input(event);
        });
        let hook_local: Arc<dyn Fn(HookLocalAction) + Send + Sync> = Arc::new(move |action| {
            let mapped = match action {
                HookLocalAction::ToggleAppMenu => StandaloneAppLocalAction::ToggleMenu,
                HookLocalAction::DetachWindow => StandaloneAppLocalAction::DetachWindow,
                HookLocalAction::ToggleAppFullscreen => StandaloneAppLocalAction::ToggleFullscreen,
                HookLocalAction::LocalShortcut(_) => return,
            };
            let _ = action_tx.send(mapped);
        });
        let hook = Arc::new(register_keyboard_capture_hook(
            shell_id,
            KeyboardCaptureMode::RemoteApp,
            hook_sender,
            hook_local,
        ));
        let hook_for_observer = Arc::clone(&hook);
        let generation_for_observer = Arc::clone(&generation_for_window);
        entity.update(cx, |view, _| {
            view.set_capture_policy_observer(move |policy| {
                hook_for_observer.update_capture_policy(
                    hwnd,
                    KeyboardCaptureMode::RemoteApp,
                    generation_for_observer.load(Ordering::Acquire),
                    policy,
                    false,
                );
            });
            let registry_for_cleanup = Rc::clone(&registry_for_close);
            view.set_close_hook(move || {
                closed_for_hook.set(true);
                crate::win_taskbar_identity::clear_session_window_taskbar_identity(&target);
                registry_for_cleanup
                    .borrow_mut()
                    .standalone_windows
                    .remove(&shell_id);
            });
        });
        let weak = entity.downgrade();
        let close_view = weak.clone();
        nndesk_ui::register_window_should_close(window, cx, move |window, app| {
            let _ = close_view.update(app, |view, _| view.close(window));
            true
        });
        let pump_view = weak.clone();
        let window_handle = window.window_handle();
        cx.spawn(async move |app| {
            loop {
                app.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                while let Ok(action) = action_rx.try_recv() {
                    if window_handle
                        .update(app, |_, window, app| {
                            pump_view.update(app, |view, cx| {
                                view.handle_local_action(action, window, cx);
                            })
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                let (binding, frame) = {
                    let stream = stream_for_pump.borrow();
                    (
                        stream.binding,
                        stream.frames.as_ref().and_then(|slot| slot.take_latest()),
                    )
                };
                if let (Some(slot), Some(frame)) = (binding.1, frame) {
                    if window_handle
                        .update(app, |_, _, app| {
                            pump_view.update(app, |view, cx| {
                                if let Err(error) = view
                                    .push_decoded_frame_owned(binding.0, slot, binding.2, frame, cx)
                                {
                                    warn!(%error, "应用窗口画面更新失败");
                                }
                            })
                        })
                        .is_err()
                    {
                        break;
                    }
                } else if pump_view.upgrade().is_none() {
                    break;
                }
            }
        })
        .detach();
        *built_window_for_build.borrow_mut() = Some(StandaloneWindow {
            handle: window.window_handle(),
            view: weak,
            target,
            icon,
            icon_png,
            stream,
            _hook: hook,
            bridge: shared_bridge_for_window,
            target_generation,
        });
        entity
    });
    let registry_after_open = Rc::clone(registry);
    cx.spawn(async move |app| {
        let opened = open_task.await;
        app.update(|cx| {
            let built = built_window.borrow_mut().take();
            let pending = {
                let mut guard = registry_after_open.borrow_mut();
                let pending = guard.opening_standalone_windows.remove(&shell_id);
                if opened.is_ok()
                    && !closed_before_ready.get()
                    && let Some(window_entry) = built
                {
                    guard.standalone_windows.insert(shell_id, window_entry);
                } else if let Some(mut discarded) = built {
                    crate::win_taskbar_identity::clear_session_window_taskbar_identity(
                        &discarded.target,
                    );
                    discarded.icon.take();
                }
                pending
            };
            if let Err(error) = opened {
                warn!(%error, "创建应用窗口失败");
                bridge_on_failure.detach_and_close();
                if let Some(pending) = pending
                    && let Some((_, pending_bridge, _)) = pending.latest_upsert
                {
                    pending_bridge.detach_and_close();
                }
                return;
            }
            if closed_before_ready.get() {
                return;
            }
            if let Some(pending) = pending {
                if pending.close_requested {
                    handle(
                        StandaloneCommand::Close { shell_id },
                        &registry_after_open,
                        cx,
                    );
                } else {
                    if let Some((snapshot, bridge, frames)) = pending.latest_upsert {
                        handle(
                            StandaloneCommand::Upsert {
                                shell_id,
                                snapshot: Box::new(snapshot),
                                bridge,
                                frames,
                            },
                            &registry_after_open,
                            cx,
                        );
                    }
                    if pending.focus_requested {
                        handle(
                            StandaloneCommand::Focus { shell_id },
                            &registry_after_open,
                            cx,
                        );
                    }
                }
            }
        });
    })
    .detach();
}

/// 已打开的应用窗必须随全局主题设置刷新，而无需重建会话或帧槽。
pub(super) fn refresh_themes(
    registry: &Rc<RefCell<WindowRegistry>>,
    preference: nndesk_session_core::ports::storage::ThemePreference,
    reduce_motion: bool,
    cx: &mut App,
) {
    let windows: Vec<_> = registry
        .borrow()
        .standalone_windows
        .values()
        .map(|entry| (entry.handle, entry.view.clone()))
        .collect();
    for (handle, view) in windows {
        if let Err(error) = handle.update(cx, |_, window, cx| {
            let appearance = window.appearance();
            let _ = view.update(cx, |_, cx| {
                nndesk_ui::theme::apply_theme_preference(preference, reduce_motion, appearance, cx);
                cx.notify();
            });
            window.refresh();
        }) {
            warn!(%error, "刷新应用窗口主题失败");
        }
    }
}

/// 界面语言切换后触发全部已打开独立应用窗口重绘（远端应用自身标题保持原样）。
pub(super) fn refresh_language(registry: &Rc<RefCell<WindowRegistry>>, cx: &mut App) {
    let windows: Vec<_> = registry
        .borrow()
        .standalone_windows
        .values()
        .map(|entry| (entry.handle, entry.view.clone()))
        .collect();
    for (handle, view) in windows {
        if let Err(error) = handle.update(cx, |_, window, cx| {
            let _ = view.update(cx, |_, cx| {
                cx.notify();
            });
            window.refresh();
        }) {
            warn!(%error, "刷新应用窗口语言失败");
        }
    }
}
