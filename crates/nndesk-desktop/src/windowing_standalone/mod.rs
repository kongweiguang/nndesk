//! 独立应用窗口线程命令入口与生命周期/主题/语言刷新。
//! @author kongweiguang

mod open;

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use gpui_kit::{AnyWindowHandle, App, WeakEntity};
use nndesk_media::AtomicLatestFrameSlot;
use nndesk_proto::SessionId;
use nndesk_session_core::ports::media::DecodedFrame;
use nndesk_ui::{StandaloneAppWindowBridge, StandaloneAppWindowSnapshot, StandaloneAppWindowView};
use tracing::warn;

use super::WindowRegistry;
use crate::{
    win_key_hook::KeyboardHookHandle, win_window_icon::WindowIconGuard,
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

pub(super) type FrameSlot = Arc<AtomicLatestFrameSlot<DecodedFrame>>;

/// 槽位与窗口绑定在 GUI 线程一起替换，不将异步消息中的旧帧贴上新代次。
pub(super) struct PresentedStream {
    pub(super) binding: (u64, Option<u16>, u64),
    pub(super) frames: Option<FrameSlot>,
}

/// 独立应用窗口异步创建期间的在途命令合批状态，防止 `open_window` 尚未落地时丢失更新、聚焦或关闭请求。
#[derive(Default)]
pub(crate) struct PendingStandalone {
    pub(super) latest_upsert: Option<(
        StandaloneAppWindowSnapshot,
        Arc<dyn StandaloneAppWindowBridge>,
        Option<FrameSlot>,
    )>,
    pub(super) focus_requested: bool,
    pub(super) close_requested: bool,
}

pub(crate) struct StandaloneWindow {
    pub(super) handle: AnyWindowHandle,
    pub(super) view: WeakEntity<StandaloneAppWindowView>,
    pub(super) target: SessionWindowTarget,
    pub(super) icon: Option<WindowIconGuard>,
    pub(super) icon_png: Option<Arc<[u8]>>,
    pub(super) stream: Rc<RefCell<PresentedStream>>,
    pub(super) _hook: Arc<KeyboardHookHandle>,
    pub(super) bridge: Arc<Mutex<Arc<dyn StandaloneAppWindowBridge>>>,
    pub(super) target_generation: Arc<AtomicU64>,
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
            open::open(shell_id, snapshot, bridge, frames, registry, cx);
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
