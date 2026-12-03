//! Windows 鼠标指针限制句柄（`ClipCursor`）：在开启相对鼠标/游戏模式指针锁定时，
//! 将系统光标约束在当前 NNDesk 前台窗口客户区内；停用或 Drop 时立即无条件释放光标约束，确保零泄漏。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// 全局活跃指针锁计数，确保最后一个持有者释放或任意主动解锁时准确解除 `ClipCursor`。
static ACTIVE_LOCK_COUNT: AtomicUsize = AtomicUsize::new(0);

/// 单个远控会话持有的光标限制句柄；可安全重入调用并在 `Drop` 时自动解除限制。
pub struct PointerLockHandle {
    active: AtomicBool,
}

impl PointerLockHandle {
    /// 启用或停用当前前台 NNDesk 窗口的光标范围约束；若前台窗口不属于本进程则安全忽略而不误锁系统光标。
    pub fn set_active(&self, active: bool) {
        if active {
            if apply_foreground_clip() {
                if !self.active.swap(true, Ordering::AcqRel) {
                    ACTIVE_LOCK_COUNT.fetch_add(1, Ordering::AcqRel);
                }
            } else {
                self.release_if_held();
            }
        } else {
            self.release_if_held();
        }
    }

    /// 若当前句柄持有光标锁，则递减计数并在无其余活跃锁时调用系统解锁。
    fn release_if_held(&self) {
        if self.active.swap(false, Ordering::AcqRel) {
            let prev = ACTIVE_LOCK_COUNT.fetch_sub(1, Ordering::AcqRel);
            if prev <= 1 {
                release_cursor_clip();
            }
        }
    }
}

impl Drop for PointerLockHandle {
    /// 句柄销毁时立即解除其持有的光标限制，防止异常退出或窗口关闭导致用户鼠标卡死。
    fn drop(&mut self) {
        self.release_if_held();
    }
}

/// 创建一个新的未激活光标限制句柄。
pub fn new_pointer_lock_handle() -> PointerLockHandle {
    PointerLockHandle {
        active: AtomicBool::new(false),
    }
}

/// 将系统光标限制到本进程当前前台窗口的安全内部矩形；成功返回 `true`。
#[cfg(windows)]
fn apply_foreground_clip() -> bool {
    use windows_sys::Win32::{
        Foundation::RECT,
        UI::WindowsAndMessaging::{
            ClipCursor, GetClientRect, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
        },
    };

    const SAFE_INSET_PX: i32 = 8;

    // SAFETY: 标准 Win32 窗口几何与光标限制调用；先核验前台窗口归属本进程，避免误锁他进程窗口。
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return false;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid != std::process::id() {
            return false;
        }

        let mut win_rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut win_rect) == 0 {
            return false;
        }
        let mut client_rect: RECT = std::mem::zeroed();
        let has_client = GetClientRect(hwnd, &mut client_rect) != 0;

        let win_w = win_rect.right - win_rect.left;
        let win_h = win_rect.bottom - win_rect.top;
        if win_w <= SAFE_INSET_PX * 2 || win_h <= SAFE_INSET_PX * 2 {
            return false;
        }

        // 利用窗口外框与客户区宽高差估算非客户区边框与标题栏高度，无需额外 GDI 依赖即可精准收窄到客户区。
        let (side_border, top_chrome, bottom_border) = if has_client {
            let client_w = (client_rect.right - client_rect.left).max(0);
            let client_h = (client_rect.bottom - client_rect.top).max(0);
            let side = ((win_w - client_w) / 2).max(0);
            let top = (win_h - client_h - side).max(0);
            (side, top, side)
        } else {
            (0, 0, 0)
        };

        let mut clip_rect = RECT {
            left: win_rect.left + side_border + SAFE_INSET_PX,
            top: win_rect.top + top_chrome + SAFE_INSET_PX,
            right: win_rect.right - side_border - SAFE_INSET_PX,
            bottom: win_rect.bottom - bottom_border - SAFE_INSET_PX,
        };
        if clip_rect.right <= clip_rect.left || clip_rect.bottom <= clip_rect.top {
            clip_rect = RECT {
                left: win_rect.left + SAFE_INSET_PX,
                top: win_rect.top + SAFE_INSET_PX,
                right: win_rect.right - SAFE_INSET_PX,
                bottom: win_rect.bottom - SAFE_INSET_PX,
            };
        }
        ClipCursor(&clip_rect) != 0
    }
}

/// 解除全局光标限制（`ClipCursor(NULL)`）。
#[cfg(windows)]
fn release_cursor_clip() {
    use windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor;

    // SAFETY: 传入空指针是 Win32 `ClipCursor` 解除光标约束的标准约定。
    unsafe {
        let _ = ClipCursor(std::ptr::null());
    }
}

/// 非 Windows 平台占位实现：不执行系统光标约束，返回 `false` 保持状态诚实。
#[cfg(not(windows))]
fn apply_foreground_clip() -> bool {
    false
}

/// 非 Windows 平台占位实现：无系统约束需要释放。
#[cfg(not(windows))]
fn release_cursor_clip() {}
