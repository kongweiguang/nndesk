//! macOS 原物理屏活动窗口就地自适应后端（`ApplicationServices` `AXUIElement` FFI）。
//!
//! 约束与取舍：
//! - macOS 平台操作前必须先检查 `AXIsProcessTrusted()`，并为每个 `AXUIElement` 设置 `0.15s`
//!   `AXUIElementSetMessagingTimeout` 超时，避免无响应进程阻塞宿主；
//! - 窗口句柄采用 `((pid as u32 as u64) << 32) | u64::from(cg_window_id)` 精确编码，禁止无 ID 时退化为首个窗口；
//! - 非 macOS 平台保留同名类型与编解码纯函数，后端写操作返回 `Unsupported`。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
mod ax_ffi;

use crate::{
    error::InfraError,
    platform::viewport_ledger::{WindowFitBackend, WindowRect, WindowState},
};

/// macOS `AXUIElementSetMessagingTimeout` 统一超时（秒）：150ms 足以完成本机 IPC 且不会拖死主流程。
pub const MAC_AX_MESSAGING_TIMEOUT_SECS: f32 = 0.15;

/// 将 macOS 进程 `pid` 与 `CGWindowID` 编码为跨平台 `WindowFitBackend` 使用的 `u64` 句柄。
///
/// 约束：`pid` 必须大于 0 且 `cg_window_id` 非零，拒绝模糊句柄以免误移多窗口应用中的其他窗口。
pub const fn encode_mac_window_id(pid: i32, cg_window_id: u32) -> Option<u64> {
    if pid <= 0 || cg_window_id == 0 {
        return None;
    }
    Some(((pid as u32 as u64) << 32) | (cg_window_id as u64))
}

/// 将 `u64` 句柄还原为 `(pid, cg_window_id)`；非法或空句柄返回 `None`。
pub const fn decode_mac_window_id(window_id: u64) -> Option<(i32, u32)> {
    let pid = (window_id >> 32) as i32;
    let wid = (window_id & 0xFFFF_FFFF) as u32;
    if pid <= 0 || wid == 0 {
        return None;
    }
    Some((pid, wid))
}

/// macOS `AXUIElement` 窗口就地自适应后端。
#[derive(Debug, Default, Clone, Copy)]
pub struct MacWindowFitBackend;

impl MacWindowFitBackend {
    /// 构造 macOS 窗口后端实例（无状态零开销）。
    pub const fn new() -> Self {
        Self
    }

    /// 非 macOS 平台统一的不可用错误。
    #[cfg(not(target_os = "macos"))]
    fn unsupported() -> InfraError {
        InfraError::Unsupported {
            feature: "mac_window_fit",
            reason: "MacWindowFitBackend 仅在 macOS 平台可用".to_owned(),
        }
    }

    /// 校验辅助功能权限并按编码句柄解析目标窗口的 `(app_ax, win_ax)`。
    #[cfg(target_os = "macos")]
    fn resolve_live_window(
        window_id: u64,
        action: &'static str,
    ) -> Result<(ax_ffi::CfOwned, ax_ffi::CfOwned), InfraError> {
        ax_ffi::ensure_accessibility_trusted()?;
        let (pid, wid) = decode_mac_window_id(window_id)
            .ok_or_else(|| InfraError::invalid_input("window_id", "macOS 窗口句柄编码无效"))?;
        ax_ffi::find_window_element(pid, wid).ok_or_else(|| InfraError::SystemControl {
            action,
            reason: format!("未找到目标 macOS 窗口（pid={pid}, wid={wid}）"),
        })
    }
}

#[cfg(target_os = "macos")]
impl WindowFitBackend for MacWindowFitBackend {
    /// 读取前台应用的焦点窗口句柄；未授予辅助功能权限时返回 `PermissionDenied`。
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        let Some((pid, wid)) = ax_ffi::foreground_window_pid_and_id()? else {
            return Ok(None);
        };
        Ok(encode_mac_window_id(pid, wid))
    }

    /// 读取窗口的全局点坐标、最小化与全屏态；窗口已关闭返回 `Ok(None)`。
    fn window_state(&self, window_id: u64) -> Result<Option<WindowState>, InfraError> {
        ax_ffi::ensure_accessibility_trusted()?;
        let Some((pid, wid)) = decode_mac_window_id(window_id) else {
            return Ok(None);
        };
        let Some((_app, win)) = ax_ffi::find_window_element(pid, wid) else {
            return Ok(None);
        };
        let Some(rect) = ax_ffi::read_window_rect(win.as_ptr()) else {
            return Ok(None);
        };
        let minimized = ax_ffi::read_bool_attr(win.as_ptr(), "AXMinimized");
        let maximized = ax_ffi::read_bool_attr(win.as_ptr(), "AXFullScreen");
        Ok(Some(WindowState {
            pid: pid as u32,
            rect,
            maximized,
            minimized,
        }))
    }

    /// 调整窗口位置与尺寸（内部执行 `AXSize` → `AXPosition` → `AXSize` 三步防跨屏钳制）。
    fn set_rect(&self, window_id: u64, rect: WindowRect) -> Result<(), InfraError> {
        let (_app, win) = Self::resolve_live_window(window_id, "mac_set_rect")?;
        ax_ffi::set_window_rect(win.as_ptr(), rect)
    }

    /// 恢复窗口为普通态：取消最小化，若处于原生全屏则退出全屏。
    fn restore_normal(&self, window_id: u64) -> Result<(), InfraError> {
        let (_app, win) = Self::resolve_live_window(window_id, "mac_restore_normal")?;
        if ax_ffi::read_bool_attr(win.as_ptr(), "AXMinimized") {
            ax_ffi::set_bool_attr(win.as_ptr(), "AXMinimized", false, "mac_restore_normal")?;
        }
        if ax_ffi::read_bool_attr(win.as_ptr(), "AXFullScreen") {
            ax_ffi::set_bool_attr(win.as_ptr(), "AXFullScreen", false, "mac_restore_normal")?;
        }
        Ok(())
    }

    /// 将窗口恢复为 macOS 原生全屏态（对应账本的 `was_maximized`）。
    fn set_maximized(&self, window_id: u64) -> Result<(), InfraError> {
        let (_app, win) = Self::resolve_live_window(window_id, "mac_set_maximized")?;
        ax_ffi::set_bool_attr(win.as_ptr(), "AXFullScreen", true, "mac_set_maximized")
    }

    /// 将窗口恢复为最小化态。
    fn set_minimized(&self, window_id: u64) -> Result<(), InfraError> {
        let (_app, win) = Self::resolve_live_window(window_id, "mac_set_minimized")?;
        ax_ffi::set_bool_attr(win.as_ptr(), "AXMinimized", true, "mac_set_minimized")
    }

    /// 向目标窗口发送 `Cmd+=` / `Cmd+-` 字号调节按键。
    fn send_zoom_steps(&self, window_id: u64, steps: i32) -> Result<(), InfraError> {
        if steps == 0 {
            return Ok(());
        }
        let (app, win) = Self::resolve_live_window(window_id, "mac_send_zoom_steps")?;
        ax_ffi::send_cmd_zoom_steps(app.as_ptr(), win.as_ptr(), steps)
    }
}

#[cfg(not(target_os = "macos"))]
impl WindowFitBackend for MacWindowFitBackend {
    /// 非 macOS 平台无 AX 前台窗口，返回 `Ok(None)`。
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        Ok(None)
    }

    /// 非 macOS 平台无 AX 窗口状态，返回 `Ok(None)`。
    fn window_state(&self, _window_id: u64) -> Result<Option<WindowState>, InfraError> {
        Ok(None)
    }

    /// 非 macOS 平台拒绝执行 macOS 改窗。
    fn set_rect(&self, _window_id: u64, _rect: WindowRect) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// 非 macOS 平台拒绝执行 macOS 还原。
    fn restore_normal(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// 非 macOS 平台拒绝执行 macOS 全屏恢复。
    fn set_maximized(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// 非 macOS 平台拒绝执行 macOS 最小化恢复。
    fn set_minimized(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// 非 macOS 平台拒绝执行 macOS 字号注入。
    fn send_zoom_steps(&self, _window_id: u64, _steps: i32) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }
}
