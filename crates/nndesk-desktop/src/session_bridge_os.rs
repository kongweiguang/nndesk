//! 会话窗口主线程识别、跨平台本地系统光标引用计数可见性同步与控制回执类型映射（`session_bridge` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, ThreadId},
};

use nndesk_application::{ControlMessage, SystemControlKind};

/// Windows `ShowCursor` 幂等归零对齐循环上限，防止极端驱动状态导致无限循环。
#[cfg(windows)]
const MAX_SHOW_CURSOR_ITERS: u32 = 32;

/// 进程级当前要求隐藏本地系统光标的会话持有者计数：多会话并行时仅在 `0 <-> 1` 边缘切换系统光标。
pub(super) static HIDDEN_CURSOR_OWNERS: AtomicUsize = AtomicUsize::new(0);

/// 记录当前进程已向操作系统实际下发的系统光标隐藏态。
static OS_CURSOR_HIDDEN_APPLIED: AtomicBool = AtomicBool::new(false);

/// 记录 GPUI 前台主线程 ID，用于在跨线程 Drop 会话或 UI 桥接调用时精确识别主渲染线程。
static GUI_THREAD_ID: Mutex<Option<ThreadId>> = Mutex::new(None);

/// 记录当前线程为 GPUI 主 UI 线程（在 `run_native_windows` 入口调用）。
pub fn record_gui_thread() {
    *GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner()) = Some(thread::current().id());
}

/// 判断当前线程是否属于已登记的 GPUI 主 UI 线程；若尚未登记（如纯后台单元测试），默认返回 `true` 以兼容光标测试。
pub fn is_gui_thread() -> bool {
    match *GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner()) {
        Some(gui_id) => thread::current().id() == gui_id,
        None => true,
    }
}

/// 严格判断当前线程是否为真实已启动的 GPUI 主窗口渲染线程（未启动窗口系统的无头测试线程返回 `false`）。
pub fn is_real_gui_thread() -> bool {
    (*GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner())) == Some(thread::current().id())
}

/// 返回当前进程级正在隐藏本地系统光标的活跃会话数量。
pub fn hidden_cursor_owner_count() -> usize {
    HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire)
}

/// 在 GPUI 主线程依据进程级 `HIDDEN_CURSOR_OWNERS` 幂等对齐本地系统光标可见性。
pub fn sync_system_cursor_visibility() {
    let should_hide = HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire) > 0;
    let prev_applied = OS_CURSOR_HIDDEN_APPLIED.swap(should_hide, Ordering::AcqRel);
    if prev_applied != should_hide {
        set_system_cursor_visible(!should_hide);
    }
}

/// 原子递减进程级光标隐藏持有者计数并返回递减前数值。
pub(super) fn decrement_hidden_cursor_owners() -> usize {
    HIDDEN_CURSOR_OWNERS
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            Some(current.saturating_sub(1))
        })
        .unwrap_or(0)
}

/// 将需要被控端回执的 `ControlMessage` 映射到对应 `SystemControlKind`。
pub(super) fn control_message_to_system_kind(
    message: &ControlMessage,
) -> Option<SystemControlKind> {
    match message {
        ControlMessage::PrivacyScreen { .. } | ControlMessage::SetPrivacyMode { .. } => {
            Some(SystemControlKind::PrivacyScreen)
        }
        ControlMessage::LockRemoteInput { .. } => Some(SystemControlKind::LockRemoteInput),
        ControlMessage::MuteHostAudio { .. } => Some(SystemControlKind::MuteHostAudio),
        ControlMessage::RequestVirtualDisplay { .. }
        | ControlMessage::AttachVirtualDisplay { .. }
        | ControlMessage::DetachVirtualDisplay { .. } => Some(SystemControlKind::VirtualDisplay),
        ControlMessage::RestoreDisplays => Some(SystemControlKind::RestoreDisplays),
        ControlMessage::PowerAction(action) => Some(SystemControlKind::PowerAction(*action)),
        ControlMessage::SetMicPassthrough { .. } => Some(SystemControlKind::MicPassthrough),
        ControlMessage::SetDisplayMode { .. } => Some(SystemControlKind::DisplayMode),
        ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
            Some(SystemControlKind::DisplayScale)
        }
        ControlMessage::LaunchRemoteApp { .. } => Some(SystemControlKind::LaunchApp),
        ControlMessage::SetHardwareCodec { .. } => Some(SystemControlKind::HardwareCodec),
        _ => None,
    }
}

/// 切换本地系统光标可见性（Windows 有界 `ShowCursor` 幂等归零对齐 / macOS `CGDisplayHideCursor`）。
fn set_system_cursor_visible(visible: bool) {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn ShowCursor(b_show: i32) -> i32;
        }
        unsafe {
            if visible {
                for _ in 0..MAX_SHOW_CURSOR_ITERS {
                    if ShowCursor(1) >= 0 {
                        break;
                    }
                }
            } else {
                for _ in 0..MAX_SHOW_CURSOR_ITERS {
                    if ShowCursor(0) < 0 {
                        break;
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        const K_CG_NULL_DIRECT_DISPLAY: u32 = 0;
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGDisplayHideCursor(display: u32) -> i32;
            fn CGDisplayShowCursor(display: u32) -> i32;
        }
        unsafe {
            if visible {
                let _ = CGDisplayShowCursor(K_CG_NULL_DIRECT_DISPLAY);
            } else {
                let _ = CGDisplayHideCursor(K_CG_NULL_DIRECT_DISPLAY);
            }
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = visible;
    }
}
