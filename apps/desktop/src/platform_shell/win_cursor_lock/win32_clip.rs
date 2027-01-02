//! Windows 客户区光标围栏（`ClipCursor`）与回中几何计算辅助子模块（`win_cursor_lock` 内部模块）。
//!
//! 区分桌面绝对坐标围栏（`0px` 内缩，保留四角与全屏顶部感应区可达）与相对锁鼠围栏（`8px` 安全内缩并回中）。
//!
//! @author kongweiguang

use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::ClientToScreen,
    UI::WindowsAndMessaging::{
        ClipCursor, GetClientRect, GetForegroundWindow, IsIconic, IsWindow, SetCursorPos,
    },
};

use super::PointerLockMode;

const SAFE_CLIP_INSET_PX: i32 = 8;

/// 计算精确客户区屏幕坐标（`0px` 内缩），仅调用 `ClipCursor` 围栏而不调用 `SetCursorPos`；
/// 约束：远端四角及全屏顶部 `4px` 悬浮栏感应区必须可达，因此不能引入内缩边距。
pub(super) fn clip_hwnd_exact(hwnd: HWND) -> bool {
    // SAFETY: 校验窗口有效、未最小化且前台聚焦后，通过 `GetClientRect` + `ClientToScreen` 转换边界。
    unsafe {
        if IsWindow(hwnd) == 0 || IsIconic(hwnd) != 0 || GetForegroundWindow() != hwnd {
            return false;
        }
        let mut client: RECT = std::mem::zeroed();
        if GetClientRect(hwnd, &mut client) == 0
            || client.right <= client.left
            || client.bottom <= client.top
        {
            return false;
        }
        let mut top_left = POINT {
            x: client.left,
            y: client.top,
        };
        let mut bottom_right = POINT {
            x: client.right,
            y: client.bottom,
        };
        if ClientToScreen(hwnd, &mut top_left) == 0 || ClientToScreen(hwnd, &mut bottom_right) == 0
        {
            return false;
        }
        let clip = RECT {
            left: top_left.x,
            top: top_left.y,
            right: bottom_right.x,
            bottom: bottom_right.y,
        };
        if clip.right <= clip.left || clip.bottom <= clip.top {
            return false;
        }
        ClipCursor(&clip) != 0
    }
}

/// 计算带 `8px` 安全内缩的客户区屏幕坐标，将隐藏光标回中并刷新 `ClipCursor` 边界，专供 `RelativeRaw`。
pub(super) fn recenter_and_clip_hwnd(hwnd: HWND) -> bool {
    // SAFETY: 校验窗口有效、未最小化且前台聚焦；通过 `GetClientRect` + `ClientToScreen` 精确转换坐标。
    unsafe {
        if IsWindow(hwnd) == 0 || IsIconic(hwnd) != 0 || GetForegroundWindow() != hwnd {
            return false;
        }
        let mut client: RECT = std::mem::zeroed();
        if GetClientRect(hwnd, &mut client) == 0 {
            return false;
        }
        let width = client.right - client.left;
        let height = client.bottom - client.top;
        if width <= SAFE_CLIP_INSET_PX * 2 || height <= SAFE_CLIP_INSET_PX * 2 {
            return false;
        }
        let mut top_left = POINT {
            x: client.left,
            y: client.top,
        };
        let mut bottom_right = POINT {
            x: client.right,
            y: client.bottom,
        };
        if ClientToScreen(hwnd, &mut top_left) == 0 || ClientToScreen(hwnd, &mut bottom_right) == 0
        {
            return false;
        }
        let clip = RECT {
            left: top_left.x + SAFE_CLIP_INSET_PX,
            top: top_left.y + SAFE_CLIP_INSET_PX,
            right: bottom_right.x - SAFE_CLIP_INSET_PX,
            bottom: bottom_right.y - SAFE_CLIP_INSET_PX,
        };
        if clip.right <= clip.left || clip.bottom <= clip.top {
            return false;
        }
        let center_x = (clip.left + clip.right) / 2;
        let center_y = (clip.top + clip.bottom) / 2;
        let _ = ClipCursor(&clip);
        let _ = SetCursorPos(center_x, center_y);
        true
    }
}

/// 按槽位当前模式刷新对应光标围栏；若窗口已失焦或最小化导致刷新失败，立即解除 `ClipCursor`。
pub(super) fn refresh_clip_for_mode(hwnd: HWND, mode: PointerLockMode) {
    let ok = match mode {
        PointerLockMode::Off => return,
        PointerLockMode::ConfineToWindow => clip_hwnd_exact(hwnd),
        PointerLockMode::RelativeRaw => recenter_and_clip_hwnd(hwnd),
    };
    if !ok {
        unsafe {
            let _ = ClipCursor(std::ptr::null());
        }
    }
}
