//! 独立应用窗口异步创建、键盘钩子挂载与有界动作/画面泵（P3-8）。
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
    App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions,
    component::TitleBar, px, size,
};
use nndesk_proto::SessionId;
use nndesk_session_core::ReliableInputEvent;
use nndesk_ui::{
    AppWindowInputEvent, StandaloneAppLocalAction, StandaloneAppWindowBridge,
    StandaloneAppWindowSnapshot, StandaloneAppWindowView,
};
use tracing::warn;

use super::{
    FrameSlot, PendingStandalone, PresentedStream, StandaloneCommand, StandaloneWindow, handle,
};
use crate::{
    win_key_hook::{HookLocalAction, KeyboardCaptureMode, register_keyboard_capture_hook},
    win_window_icon::WindowIconGuard,
    win_window_ops::SessionWindowTarget,
    windowing::{
        SESSION_HEIGHT, SESSION_MIN_HEIGHT, SESSION_MIN_WIDTH, SESSION_WIDTH, WindowRegistry,
    },
};

/// 钩子本地快捷动作通道显式有界容量（P3-8）。
const LOCAL_ACTION_CHANNEL_CAPACITY: usize = 32;

/// 使用实体及句柄的同一生命周期管理原生图标、解绑和图像资源。
pub(super) fn open(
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
        let (action_tx, action_rx) =
            std_mpsc::sync_channel::<StandaloneAppLocalAction>(LOCAL_ACTION_CHANNEL_CAPACITY);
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
            let _ = action_tx.try_send(mapped);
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
