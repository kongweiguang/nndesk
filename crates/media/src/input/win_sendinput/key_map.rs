//! Windows 键位解析、修饰键全释放规划、滚轮微步换算与 UTF-16 Unicode 序列编码。
//!
//! 设计原因：将无状态键鼠事件规划函数从 `WinSendInputInjector` 宿主状态机拆出，
//! 保持每模块职责单一且不超过 500 行。
//!
//! @author kongweiguang

use nndesk_proto::protocol::hid::{hid_to_win_scancode, usage as hid_usage};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
        VIRTUAL_KEY,
    },
    WindowsAndMessaging::WHEEL_DELTA,
};

use super::{build_keyboard_input, scancode_to_virtual_key};

/// Win32 `VK_PAUSE` 虚拟键码：替代三字节 Set-1 扫描码的 `Pause/Break`，避免被误判为 `NumLock (0x45)`。
pub const VK_PAUSE_CODE: u16 = 0x13;
/// Win32 `VK_SNAPSHOT` 虚拟键码：`PrintScreen` 必须以虚拟键注入才能可靠触发系统截屏与 Snipping Tool 钩子。
pub const VK_SNAPSHOT_CODE: u16 = 0x2C;
/// Win32 `VK_SCROLL` 虚拟键码：`ScrollLock` 走虚拟键切换锁定指示态，避免与 `Ctrl+Break` 扫描码冲突。
pub const VK_SCROLL_CODE: u16 = 0x91;
/// Win32 `VK_LWIN` / `VK_RWIN` 虚拟键码。
const VK_LWIN_CODE: u16 = 0x5B;
const VK_RWIN_CODE: u16 = 0x5C;
/// Win32 未分配无害虚拟键码（`0xFF`），用于在释放 Win 键前轻击以抑制 Windows 开始菜单弹出。
pub const VK_START_MENU_SUPPRESS_MASK: u16 = 0xFF;

/// 解析后的 Windows 物理键注入目标：常规键走硬件扫描码（同步填充 `wVk`），系统特殊键走虚拟键码。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ResolvedWinKey {
    /// PS/2 Set-1 硬件扫描码（`KEYEVENTF_SCANCODE`，按需附加 `KEYEVENTF_EXTENDEDKEY` 并填充 `wVk`）。
    Scancode { code: u16, extended: bool },
    /// Win32 虚拟键码（不置 `KEYEVENTF_SCANCODE`，用于 `Pause` / `PrintScreen` / `ScrollLock` 等特殊键）。
    VirtualKey { vk: u16, extended: bool },
}

impl ResolvedWinKey {
    /// 判断该键是否为左右 Windows 徽标键（用于 `release_all_modifiers` 决定是否注入开始菜单抑制掩码）。
    pub const fn is_win_key(self) -> bool {
        matches!(
            self,
            Self::Scancode {
                code: 0x5B | 0x5C,
                extended: true
            } | Self::VirtualKey {
                vk: VK_LWIN_CODE | VK_RWIN_CODE,
                ..
            }
        )
    }
}

/// 单条待下发至 `SendInput` 的键盘动作描述（便于外部回归测试直接校验释放顺序、双键码与掩码注入）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WinKeyAction {
    pub key: ResolvedWinKey,
    pub pressed: bool,
}

/// 构造编译期硬件扫描码键位常量，供标准修饰键全释放表复用。
pub(super) const fn sc_key(code: u16, extended: bool) -> ResolvedWinKey {
    ResolvedWinKey::Scancode { code, extended }
}

/// 全部标准 Windows 修饰键集合（LShift / RShift / LCtrl / RCtrl / LAlt / RAlt / LWin / RWin）。
pub(super) const ALL_MODIFIER_KEYS: [ResolvedWinKey; 8] = [
    sc_key(0x2A, false),
    sc_key(0x36, false),
    sc_key(0x1D, false),
    sc_key(0x1D, true),
    sc_key(0x38, false),
    sc_key(0x38, true),
    sc_key(0x5B, true),
    sc_key(0x5C, true),
];

/// 按滚轮协议契约计算 Win32 `MOUSEINPUT.mouseData` 有符号滚动量：
/// - `high_resolution == false`：`delta` 为离散滚轮格数（`±1`），乘以标准 `WHEEL_DELTA (120)`；
/// - `high_resolution == true`：`delta` 已为 `1/120` 精细微步值，直接透传，根治 120×120 倍率错误。
pub fn compute_wheel_mouse_data(delta: i16, high_resolution: bool) -> i32 {
    let scale = if high_resolution {
        1i32
    } else {
        WHEEL_DELTA as i32
    };
    i32::from(delta).saturating_mul(scale)
}

/// 优先经 `nndesk_proto::protocol::hid::hid_to_win_scancode` 解析 Windows 注入键位，缺失或未收录时回退到 `scancode`。
///
/// 设计原因与特殊键约束：
/// - `PAUSE (0x48)` -> `VirtualKey { vk: VK_PAUSE (0x13), extended: false }`，避免单字节 `0x45` 误触 `NumLock`；
/// - `PRINT_SCREEN (0x46)` -> `VirtualKey { vk: VK_SNAPSHOT (0x2C), extended: true }`，因纯 `KEYEVENTF_SCANCODE` 无法触发系统截屏钩子；
/// - `SCROLL_LOCK (0x47)` -> `VirtualKey { vk: VK_SCROLL (0x91), extended: false }`，保证系统滚动锁定状态可靠切换。
pub fn resolve_win_key(scancode: u32, hid_usage_opt: Option<u16>) -> Option<ResolvedWinKey> {
    if let Some(hid) = hid_usage_opt.filter(|usage| *usage != 0)
        && let Some(win_sc) = hid_to_win_scancode(hid)
    {
        let special = match hid {
            hid_usage::PAUSE => Some((win_sc.vk_fallback.unwrap_or(VK_PAUSE_CODE), false)),
            hid_usage::PRINT_SCREEN => Some((win_sc.vk_fallback.unwrap_or(VK_SNAPSHOT_CODE), true)),
            hid_usage::SCROLL_LOCK => Some((win_sc.vk_fallback.unwrap_or(VK_SCROLL_CODE), false)),
            _ => None,
        };
        if let Some((vk, extended)) = special {
            return Some(ResolvedWinKey::VirtualKey { vk, extended });
        }
        if win_sc.code == 0 {
            return win_sc.vk_fallback.map(|vk| ResolvedWinKey::VirtualKey {
                vk,
                extended: win_sc.extended,
            });
        }
        return Some(ResolvedWinKey::Scancode {
            code: win_sc.code,
            extended: win_sc.extended,
        });
    }

    if scancode != 0 {
        let prefix = (scancode >> 8) & 0xFF;
        let low = (scancode & 0xFF) as u16;
        if prefix == 0xE1 && (low == 0x1D || low == 0x45) {
            return Some(ResolvedWinKey::VirtualKey {
                vk: VK_PAUSE_CODE,
                extended: false,
            });
        }
        if low != 0 {
            let extended = prefix == 0xE0 || prefix == 0xE1 || (scancode & 0x0100_0000) != 0;
            return Some(ResolvedWinKey::Scancode {
                code: low,
                extended,
            });
        }
    }
    None
}

/// 规划 UTF-8 文本对应的 Win32 `KEYEVENTF_UNICODE` 码元与按下/抬起序列 `(utf16_unit, pressed)`：
/// - 单码元 BMP 字符输出 `[(u0, true), (u0, false)]`；
/// - 双码元 UTF-16 代理对（如 Emoji `🚀` 或扩展汉字）连续输出 `[(high, true), (low, true), (low, false), (high, false)]`，
///   严禁在高低代理之间插入 `KEYUP`，防止破坏 Win32 `TranslateMessage` / `WM_CHAR` 代理对重组。
pub fn plan_unicode_text_inputs(text: &str) -> Vec<(u16, bool)> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut plan = Vec::with_capacity(text.len() * 2);
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        match *ch.encode_utf16(&mut buf) {
            [u0] => {
                plan.push((u0, true));
                plan.push((u0, false));
            }
            [high, low] => {
                plan.push((high, true));
                plan.push((low, true));
                plan.push((low, false));
                plan.push((high, false));
            }
            _ => {}
        }
    }
    plan
}

/// 生成 `release_all_modifiers` 的确定性键位释放计划：
/// 1. 若检测到 `LWin` / `RWin` 处于按下态，先注入无害 `VK=0xFF`（Down + Up）抑制开始菜单弹出；
/// 2. 先释放所有已按下的非修饰普通键，防止快捷键状态残留；
/// 3. 最后统一释放全部 8 个标准左右修饰键，彻底杜绝卡键。
pub fn plan_release_all_modifiers(held: &[ResolvedWinKey]) -> Vec<WinKeyAction> {
    let has_win = held.iter().any(|key| key.is_win_key());
    let mut plan = Vec::with_capacity(held.len() + ALL_MODIFIER_KEYS.len() + 2);
    if has_win {
        let mask = ResolvedWinKey::VirtualKey {
            vk: VK_START_MENU_SUPPRESS_MASK,
            extended: false,
        };
        for pressed in [true, false] {
            plan.push(WinKeyAction { key: mask, pressed });
        }
    }
    for &key in held {
        if !ALL_MODIFIER_KEYS.contains(&key) {
            plan.push(WinKeyAction {
                key,
                pressed: false,
            });
        }
    }
    for modifier in ALL_MODIFIER_KEYS {
        plan.push(WinKeyAction {
            key: modifier,
            pressed: false,
        });
    }
    plan
}

/// 将单条 `WinKeyAction` 编码为 Win32 `INPUT` 结构体：
/// 扫描码路径调用 `MapVirtualKeyW(..., MAPVK_VSC_TO_VK_EX)` 同步填充 `wVk`，同时保留 `wScan` 与 `KEYEVENTF_SCANCODE`，
/// 兼顾 DirectX 游戏硬件扫描码读取与 Win32 / UWP / 任务管理器 / 输入法对 `wVk` 的依赖。
pub fn win_key_action_to_input(action: WinKeyAction) -> INPUT {
    match action.key {
        ResolvedWinKey::Scancode { code, extended } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !action.pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            let vk = scancode_to_virtual_key(code, extended);
            build_keyboard_input(vk, code, flags)
        }
        ResolvedWinKey::VirtualKey { vk, extended } => {
            let mut flags = KEYBD_EVENT_FLAGS(0);
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !action.pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            build_keyboard_input(VIRTUAL_KEY(vk), 0, flags)
        }
    }
}
