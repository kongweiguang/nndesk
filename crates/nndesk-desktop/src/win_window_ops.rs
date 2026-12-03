//! Windows 原生窗口属性操作（置顶、半透明透明度、紧凑迷你窗模式）：
//! 所有操作严格先核验 `GetForegroundWindow()` 属于当前 NNDesk 进程，避免误改其他应用窗口。
//!
//! @author kongweiguang

use nndesk_domain::SessionId;

#[cfg(windows)]
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

/// 迷你窗逻辑尺寸（96 DPI 基准，与 `windowing.rs` 中 `SESSION_MIN_WIDTH` / `SESSION_MIN_HEIGHT` 对齐）。
const MINI_WINDOW_WIDTH: i32 = 520;
const MINI_WINDOW_HEIGHT: i32 = 340;
/// Windows 100% 缩放标准基准 DPI。
const STANDARD_DPI: f32 = 96.0;

/// 按窗口实际 DPI 计算迷你窗物理像素尺寸（`dpi == 0` 时回退 `1.0` 倍率），
/// 保证 100%/125%/150%/200% 缩放下迷你窗视觉尺寸一致且不被 `WM_GETMINMAXINFO` 夹死。
pub fn scale_mini_window_size_for_dpi(dpi: u32) -> (i32, i32) {
    let scale = if dpi > 0 {
        dpi as f32 / STANDARD_DPI
    } else {
        1.0
    };
    let width = ((MINI_WINDOW_WIDTH as f32) * scale).round() as i32;
    let height = ((MINI_WINDOW_HEIGHT as f32) * scale).round() as i32;
    (width.max(1), height.max(1))
}

/// 读取指定窗口当前 DPI 并换算迷你窗物理宽高（查询失败返回 0 时自动回退 `1.0` 倍率）。
#[cfg(windows)]
fn mini_window_physical_size(hwnd: windows_sys::Win32::Foundation::HWND) -> (i32, i32) {
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    // SAFETY: `hwnd` 已校验归属本进程，`GetDpiForWindow` 为只读 DPI 查询 API。
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    scale_mini_window_size_for_dpi(dpi)
}

/// 窗口屏幕坐标矩形四元组 `(left, top, right, bottom)`。
#[cfg(windows)]
type SavedWindowRect = (i32, i32, i32, i32);

/// 按会话保存进入迷你窗前的原始窗口屏幕矩形 `(left, top, right, bottom)`，便于退出时无损恢复。
#[cfg(windows)]
static SAVED_MINI_RECTS: OnceLock<Mutex<HashMap<SessionId, SavedWindowRect>>> = OnceLock::new();

#[cfg(windows)]
fn saved_mini_rects() -> &'static Mutex<HashMap<SessionId, SavedWindowRect>> {
    SAVED_MINI_RECTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 设置当前本进程前台窗口是否置顶（`HWND_TOPMOST` / `HWND_NOTOPMOST`）。
#[cfg(windows)]
pub fn set_foreground_window_always_on_top(enabled: bool) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };

    let hwnd = foreground_own_window()?;
    let insert_after = if enabled {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    // SAFETY: `hwnd` 已校验归属本进程；仅修改 Z-Order，不移动或激活窗口。
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    };
    if ok == 0 {
        return Err("设置窗口置顶状态失败（SetWindowPos 返回 0）".to_string());
    }
    Ok(())
}

/// 设置当前本进程前台窗口的整体不透明度（安全夹紧至 `0.4..=1.0`），并在 1.0 时卸载 `WS_EX_LAYERED`。
#[cfg(windows)]
pub fn set_foreground_window_opacity(opacity: f32) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongW, LWA_ALPHA, SetLayeredWindowAttributes, SetWindowLongW,
        WS_EX_LAYERED,
    };

    let hwnd = foreground_own_window()?;
    let clamped = if opacity.is_finite() {
        opacity.clamp(0.4, 1.0)
    } else {
        1.0
    };
    let alpha = (clamped * 255.0).round().clamp(0.0, 255.0) as u8;

    // SAFETY: `hwnd` 已校验归属本进程；按 Win32 分层窗口协议切换 `WS_EX_LAYERED` 并设置 Alpha 通道。
    unsafe {
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let layered_bit = WS_EX_LAYERED as i32;
        if alpha < 255 {
            if (ex_style & layered_bit) == 0 {
                SetWindowLongW(hwnd, GWL_EXSTYLE, ex_style | layered_bit);
            }
            if SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA) == 0 {
                return Err("应用窗口透明度失败（SetLayeredWindowAttributes 返回 0）".to_string());
            }
        } else if (ex_style & layered_bit) != 0 {
            let _ = SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
            SetWindowLongW(hwnd, GWL_EXSTYLE, ex_style & !layered_bit);
        }
    }
    Ok(())
}

/// 切换当前本进程前台窗口的紧凑迷你窗模式（按当前窗口 DPI 缩放的 520×340 + 置顶），并按 `session_id` 记忆和还原原窗口尺寸位置。
#[cfg(windows)]
pub fn set_foreground_window_mini_mode(enabled: bool, session_id: SessionId) -> Result<(), String> {
    use windows_sys::Win32::{
        Foundation::RECT,
        UI::WindowsAndMessaging::{
            GetWindowRect, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SetWindowPos,
        },
    };

    let hwnd = foreground_own_window()?;
    let (mini_width, mini_height) = mini_window_physical_size(hwnd);

    if enabled {
        // SAFETY: `hwnd` 已校验归属本进程，读取当前外框坐标用于退出迷你窗时还原。
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return Err("读取当前窗口位置失败（GetWindowRect 返回 0）".to_string());
        }
        if let Ok(mut guard) = saved_mini_rects().lock() {
            guard
                .entry(session_id)
                .or_insert((rect.left, rect.top, rect.right, rect.bottom));
        }
        // SAFETY: 按窗口实际 DPI 缩放后的物理像素尺寸调整窗口并置顶，保持左上角锚点不跳动。
        let ok = unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                rect.left,
                rect.top,
                mini_width,
                mini_height,
                SWP_NOACTIVATE,
            )
        };
        if ok == 0 {
            return Err("切换迷你窗模式失败（SetWindowPos 返回 0）".to_string());
        }
    } else {
        let saved = saved_mini_rects()
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&session_id));
        let ok = if let Some((left, top, right, bottom)) = saved {
            let width = (right - left).max(mini_width);
            let height = (bottom - top).max(mini_height);
            // SAFETY: 还原进入迷你窗前记录的屏幕位置与宽高，并取消置顶。
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_NOTOPMOST,
                    left,
                    top,
                    width,
                    height,
                    SWP_NOACTIVATE,
                )
            }
        } else {
            // SAFETY: 未记录原矩形时仅取消置顶，保持当前位置尺寸不变。
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
            }
        };
        if ok == 0 {
            return Err("退出迷你窗模式失败（SetWindowPos 返回 0）".to_string());
        }
    }
    Ok(())
}

/// 获取并校验当前 Windows 前台窗口是否属于本 NNDesk 进程。
#[cfg(windows)]
fn foreground_own_window() -> Result<windows_sys::Win32::Foundation::HWND, String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    // SAFETY: 只读查询当前前台窗口及其所属进程 PID。
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return Err("当前不存在活跃的前台窗口".to_string());
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid != std::process::id() {
            return Err("当前前台窗口不属于 NNDesk 进程，已拒绝修改窗口属性".to_string());
        }
        Ok(hwnd)
    }
}

/// 非 Windows 平台占位实现：明确返回不支持说明，不静默假成功。
#[cfg(not(windows))]
pub fn set_foreground_window_always_on_top(_enabled: bool) -> Result<(), String> {
    Err("当前平台暂不支持原生窗口置顶操作".to_string())
}

/// 非 Windows 平台占位实现：明确返回不支持说明，不静默假成功。
#[cfg(not(windows))]
pub fn set_foreground_window_opacity(_opacity: f32) -> Result<(), String> {
    Err("当前平台暂不支持原生窗口透明度调节".to_string())
}

/// 非 Windows 平台占位实现：明确返回不支持说明，不静默假成功。
#[cfg(not(windows))]
pub fn set_foreground_window_mini_mode(
    _enabled: bool,
    _session_id: SessionId,
) -> Result<(), String> {
    Err("当前平台暂不支持原生迷你窗模式".to_string())
}
