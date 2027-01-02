//! Windows 输入桌面跟随节流状态机与 `INPUT` 结构体底层编码工具。
//!
//! 设计原因：与专用零窗口工作线程生命周期解耦，使节流/重试闭环与键盘/鼠标/Unicode
//! 编码契约独立维护，控制 `win_sendinput_worker` 模块规模。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::AppError;
use nndesk_protocol::MouseButton;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
        KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VSC_TO_VK_EX, MOUSE_EVENT_FLAGS,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
        MapVirtualKeyW, VIRTUAL_KEY,
    },
    WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
    },
};

use crate::input::{DesktopRect, NNDESK_INJECTED_EXTRA_INFO, VirtualDesktopBounds};

/// 专用线程主动跟随当前活动输入桌面的节流间隔（200ms），兼顾切桌面响应速度与 240Hz 鼠标微秒级低开销。
pub const INPUT_DESKTOP_SYNC_INTERVAL: Duration = Duration::from_millis(200);
/// `OpenInputDesktop` 连续失败时（如非 SYSTEM 进程面对 UAC 安全桌面）的短冷却窗口（50ms），避免 240Hz 鼠标触发无效系统调用风暴。
const INPUT_DESKTOP_SYNC_FAIL_COOLDOWN: Duration = Duration::from_millis(50);

/// UIPI 或安全桌面拦截时返回的标准权限错误文案，供上层边沿同步至主控端展示提权引导条。
pub(crate) const UIPI_PERMISSION_DENIED_MSG: &str =
    "SendInput 被系统 UIPI 拦截（可能处于 UAC 安全桌面、系统截屏覆盖层或管理员提权窗口）";

/// 专用输入线程桌面同步节流状态机：跟踪上次同步及失败冷却时间戳，支持纯确定性时间推进测试。
#[derive(Clone, Debug)]
pub struct DesktopSyncThrottle {
    interval: Duration,
    last_sync_at: Option<Instant>,
    last_failed_sync_at: Option<Instant>,
}

impl Default for DesktopSyncThrottle {
    fn default() -> Self {
        Self::new(INPUT_DESKTOP_SYNC_INTERVAL)
    }
}

impl DesktopSyncThrottle {
    /// 按给定主动同步节流周期构造节流器（初始处于“尚未同步”态，首帧必然触发主动附着）。
    pub const fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_sync_at: None,
            last_failed_sync_at: None,
        }
    }

    /// 判断在当前时刻 `now` 是否到达主动执行 `OpenInputDesktop + SetThreadDesktop` 的节流窗口。
    pub fn should_proactive_sync(&self, now: Instant) -> bool {
        match self.last_sync_at {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= self.interval,
        }
    }

    /// 判断在 `SendInput == 0` 失败重试路径中是否允许立刻再次执行 `sync_desktop`：
    /// 正常态允许无视 200ms 周期立刻重同步；若刚才 `OpenInputDesktop` 本身失败，则遵守 50ms 短冷却避免系统调用风暴。
    fn should_retry_sync(&self, now: Instant) -> bool {
        match self.last_failed_sync_at {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= INPUT_DESKTOP_SYNC_FAIL_COOLDOWN,
        }
    }

    /// 记录最近一次桌面同步尝试完成的时间戳。
    pub fn mark_synced(&mut self, now: Instant) {
        self.last_sync_at = Some(now);
        self.last_failed_sync_at = None;
    }

    /// 记录桌面同步尝试时间戳及成败状态，用于控制失败短冷却。
    pub(super) fn mark_synced_result(&mut self, now: Instant, succeeded: bool) {
        self.last_sync_at = Some(now);
        self.last_failed_sync_at = if succeeded { None } else { Some(now) };
    }
}

/// 在专用输入线程上下文内执行多元素切片输入批次的桌面跟随、部分注入推进与失败重试闭环：
/// 1. 若尚未同步或距上次同步已满节流窗口（200ms），先主动执行 `sync_desktop` 跟随最新活动输入桌面；
/// 2. 循环下发剩余切片 `&inputs[offset..]`，遇部分注入（`0 < sent < remaining`）只推进 `offset += sent`，
///    绝不重复注入前缀，也绝不静默丢弃尾部修饰键抬起或 UTF-16 代理对；
/// 3. 若某步返回 `0`，按失败冷却规则重同步桌面并仅重试剩余切片一次；仍返回 `0` 则返回 `AppError::PermissionDenied`。
pub fn run_input_slice_with_desktop_follow<FSync, FSend>(
    throttle: &mut DesktopSyncThrottle,
    now: Instant,
    total_len: usize,
    mut sync_desktop: FSync,
    mut send_from_offset: FSend,
) -> Result<(), AppError>
where
    FSync: FnMut() -> bool,
    FSend: FnMut(usize) -> u32,
{
    if total_len == 0 {
        return Ok(());
    }
    if throttle.should_proactive_sync(now) {
        let ok = sync_desktop();
        throttle.mark_synced_result(now, ok);
    }
    let mut offset = 0usize;
    while offset < total_len {
        let remaining = total_len - offset;
        let sent = (send_from_offset(offset) as usize).min(remaining);
        if sent > 0 {
            offset += sent;
            continue;
        }
        if throttle.should_retry_sync(now) {
            let ok = sync_desktop();
            throttle.mark_synced_result(now, ok);
            let retry_sent = (send_from_offset(offset) as usize).min(remaining);
            if retry_sent > 0 {
                offset += retry_sent;
                continue;
            }
        }
        return Err(AppError::PermissionDenied(
            UIPI_PERMISSION_DENIED_MSG.to_owned(),
        ));
    }
    Ok(())
}

/// 单元素/整体输入批次便捷封装，委托至 `run_input_slice_with_desktop_follow` 复用统一桌面跟随与重试策略。
pub fn run_input_batch_with_desktop_follow<FSync, FSend>(
    throttle: &mut DesktopSyncThrottle,
    now: Instant,
    sync_desktop: FSync,
    mut send_fn: FSend,
) -> Result<(), AppError>
where
    FSync: FnMut() -> bool,
    FSend: FnMut() -> u32,
{
    run_input_slice_with_desktop_follow(throttle, now, 1, sync_desktop, |_| send_fn())
}

/// 构造单个写入 `NNDESK_INJECTED_EXTRA_INFO` 自注入标识的 Win32 键盘 `INPUT` 结构。
pub fn build_keyboard_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: NNDESK_INJECTED_EXTRA_INFO,
            },
        },
    }
}

/// 构造单个写入 `NNDESK_INJECTED_EXTRA_INFO` 自注入标识的 Win32 鼠标 `INPUT` 结构。
pub fn build_mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: NNDESK_INJECTED_EXTRA_INFO,
            },
        },
    }
}

/// 通过 `MapVirtualKeyW(..., MAPVK_VSC_TO_VK_EX)` 将硬件扫描码（含 `0xE000` 扩展前缀）解析为虚拟键码；
/// 若当前键盘布局无对应映射则返回 `VIRTUAL_KEY(0)`。
pub fn scancode_to_virtual_key(code: u16, extended: bool) -> VIRTUAL_KEY {
    let vsc = if extended {
        0xE000 | u32::from(code)
    } else {
        u32::from(code)
    };
    // SAFETY: `MapVirtualKeyW` 为线程安全的只读当前键盘布局查询 API。
    let mapped = unsafe { MapVirtualKeyW(vsc, MAPVK_VSC_TO_VK_EX) };
    if mapped != 0 && mapped <= u32::from(u16::MAX) {
        VIRTUAL_KEY(mapped as u16)
    } else {
        VIRTUAL_KEY(0)
    }
}

/// 将规划好的 `(utf16_unit, pressed)` Unicode 码元序列批量编码为 `KEYEVENTF_UNICODE` `INPUT` 数组。
pub(crate) fn build_unicode_input_batch(plan: &[(u16, bool)]) -> Vec<INPUT> {
    plan.iter()
        .map(|&(unit, pressed)| {
            let flags = if pressed {
                KEYEVENTF_UNICODE
            } else {
                KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
            };
            build_keyboard_input(VIRTUAL_KEY(0), unit, flags)
        })
        .collect()
}

/// 将协议层 `MouseButton` 与按下/抬起状态映射为 Win32 `(MOUSE_EVENT_FLAGS, mouseData)`。
pub(crate) fn encode_mouse_button_flags(
    button: MouseButton,
    pressed: bool,
) -> (MOUSE_EVENT_FLAGS, u32) {
    match button {
        MouseButton::Left => (
            if pressed {
                MOUSEEVENTF_LEFTDOWN
            } else {
                MOUSEEVENTF_LEFTUP
            },
            0,
        ),
        MouseButton::Right => (
            if pressed {
                MOUSEEVENTF_RIGHTDOWN
            } else {
                MOUSEEVENTF_RIGHTUP
            },
            0,
        ),
        MouseButton::Middle => (
            if pressed {
                MOUSEEVENTF_MIDDLEDOWN
            } else {
                MOUSEEVENTF_MIDDLEUP
            },
            0,
        ),
        MouseButton::Back => (
            if pressed {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            u32::from(XBUTTON1),
        ),
        MouseButton::Forward => (
            if pressed {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            u32::from(XBUTTON2),
        ),
    }
}

/// 将指定显示器内的归一化坐标（`0..=65535`）换算为 Windows 虚拟桌面整数像素坐标，供 `WindowFromPoint` 定位窗口。
pub(crate) fn map_normalized_to_screen_pixel(
    display: DesktopRect,
    x_norm: u16,
    y_norm: u16,
) -> (i32, i32) {
    let px = display.left
        + ((u64::from(x_norm) * u64::from(display.width.saturating_sub(1)) + 32_767)
            / u64::from(u16::MAX)) as i32;
    let py = display.top
        + ((u64::from(y_norm) * u64::from(display.height.saturating_sub(1)) + 32_767)
            / u64::from(u16::MAX)) as i32;
    (px, py)
}

/// 读取当前 Windows 多显示器虚拟桌面边界。
pub(crate) fn query_virtual_desktop_bounds() -> VirtualDesktopBounds {
    // SAFETY: `GetSystemMetrics` 为线程安全的只读 Win32 API。
    unsafe {
        VirtualDesktopBounds {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32,
        }
    }
}
