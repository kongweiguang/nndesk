//! USB HID Usage Page 0x07 唯一跨平台键盘枢纽：
//! 统一承载键名 / USB HID Usage ID ↔ Windows PS/2 Set-1 / macOS `CGKeyCode` / Linux `evdev` (X11 `+8/-8`)
//! 双向常量映射表，以及 Win/Linux ↔ macOS 可逆修饰键重映射策略。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

/// Linux `evdev` 键码转 X11 keycode 的标准偏移量（`x11 = evdev + 8`）。
pub const LINUX_EVDEV_TO_X11_OFFSET: u16 = 8;

/// 常用 USB HID Usage Page 0x07 键码常量（含全部 8 个左右修饰键与特殊控制键）。
pub mod usage {
    pub const A: u16 = 0x04;
    pub const Z: u16 = 0x1D;
    pub const DIGIT_1: u16 = 0x1E;
    pub const DIGIT_0: u16 = 0x27;
    pub const ENTER: u16 = 0x28;
    pub const ESCAPE: u16 = 0x29;
    pub const BACKSPACE: u16 = 0x2A;
    pub const TAB: u16 = 0x2B;
    pub const SPACE: u16 = 0x2C;
    pub const GRAVE: u16 = 0x35;
    pub const CAPS_LOCK: u16 = 0x39;
    pub const F1: u16 = 0x3A;
    pub const F12: u16 = 0x45;
    pub const PRINT_SCREEN: u16 = 0x46;
    pub const SCROLL_LOCK: u16 = 0x47;
    pub const PAUSE: u16 = 0x48;
    pub const INSERT: u16 = 0x49;
    pub const HOME: u16 = 0x4A;
    pub const PAGE_UP: u16 = 0x4B;
    pub const DELETE: u16 = 0x4C;
    pub const END: u16 = 0x4D;
    pub const PAGE_DOWN: u16 = 0x4E;
    pub const ARROW_RIGHT: u16 = 0x4F;
    pub const ARROW_LEFT: u16 = 0x50;
    pub const ARROW_DOWN: u16 = 0x51;
    pub const ARROW_UP: u16 = 0x52;
    pub const NUM_LOCK: u16 = 0x53;
    pub const NUMPAD_ENTER: u16 = 0x58;
    pub const INTL_BACKSLASH: u16 = 0x64;
    pub const CONTEXT_MENU: u16 = 0x65;
    pub const F13: u16 = 0x68;
    pub const F14: u16 = 0x69;
    pub const F15: u16 = 0x6A;
    pub const HELP: u16 = 0x75;
    pub const CONTROL_LEFT: u16 = 0xE0;
    pub const SHIFT_LEFT: u16 = 0xE1;
    pub const ALT_LEFT: u16 = 0xE2;
    pub const META_LEFT: u16 = 0xE3;
    pub const CONTROL_RIGHT: u16 = 0xE4;
    pub const SHIFT_RIGHT: u16 = 0xE5;
    pub const ALT_RIGHT: u16 = 0xE6;
    pub const META_RIGHT: u16 = 0xE7;
}

/// Windows PS/2 Set-1 硬件扫描码描述：对 `Pause/Break`、`PrintScreen`、`NumLock` 等特殊键保留 `vk_fallback`。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct WinScancode {
    /// 8 位基础扫描码（`0` 表示无稳定单字节 Set-1 扫描码，应优先使用 `vk_fallback`）。
    pub code: u16,
    /// 是否需要附加 `KEYEVENTF_EXTENDEDKEY`（`0xE0` 前缀）。
    pub extended: bool,
    /// Win32 虚拟键码兜底（如 `VK_PAUSE = 0x13`、`VK_SNAPSHOT = 0x2C`、`VK_NUMLOCK = 0x90`）。
    pub vk_fallback: Option<u16>,
}

impl WinScancode {
    /// 打包为协议层 `ReliableInputEvent::Key.scancode` 紧凑编码（扩展键高字节为 `0xE0`）。
    pub const fn to_wire_scancode(self) -> u32 {
        if self.code == 0 {
            0
        } else if self.extended {
            0xE000 | (self.code as u32)
        } else {
            self.code as u32
        }
    }
}

/// macOS 物理键盘布局差异标识，用于精确处理 ISO 键盘上的 `0x0A` (`kVK_ISO_Section`) 与 `0x32` (`kVK_ANSI_Grave`) 互换。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MacKeyboardLayout {
    #[default]
    Ansi,
    Iso,
}

/// 单条 USB HID 0x07 跨平台映射表记录。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HidKeyEntry {
    pub hid: u16,
    pub canonical_name: &'static str,
    pub win: Option<WinScancode>,
    pub mac_ansi: Option<u16>,
    pub linux_evdev: Option<u16>,
    /// 指示该条目在 macOS 反向查表（`CGKeyCode -> HID`）中是否为规范主键（例如 `0x69` 归属 `F13` 而非 `PrintScreen`）。
    pub mac_reverse_canonical: bool,
}

/// 构造 Windows PS/2 Set-1 扫描码表项，保持常量表紧凑可读。
pub(crate) const fn win(
    code: u16,
    extended: bool,
    vk_fallback: Option<u16>,
) -> Option<WinScancode> {
    Some(WinScancode {
        code,
        extended,
        vk_fallback,
    })
}

/// 构造单条 USB HID 跨平台键码映射记录。
pub(crate) const fn key(
    hid: u16,
    canonical_name: &'static str,
    win: Option<WinScancode>,
    mac_ansi: Option<u16>,
    linux_evdev: Option<u16>,
    mac_reverse_canonical: bool,
) -> HidKeyEntry {
    HidKeyEntry {
        hid,
        canonical_name,
        win,
        mac_ansi,
        linux_evdev,
        mac_reverse_canonical,
    }
}

pub use crate::protocol::hid_table::HID_KEY_TABLE;

/// 按 USB HID Usage ID 查找完整映射条目。
pub fn lookup_hid_entry(hid: u16) -> Option<&'static HidKeyEntry> {
    HID_KEY_TABLE.iter().find(|entry| entry.hid == hid)
}

/// 将全角 ASCII（`！..～` / `０..９` / `Ａ..Ｚ` / `ａ..ｚ`）与中日文输入法常见物理标点键
/// 归一化为对应的标准 ASCII 键名，避免 macOS / Windows 处于中文输入法态时 `,` (`，`)、`.` (`。`) 等物理键被丢弃。
fn normalize_fullwidth_or_cjk_key(key_name: &str) -> Option<String> {
    let mapped = match key_name {
        "\u{3000}" => "space",            // 全角空格
        "。" | "》" | "〉" => ".",        // 中文句号 / 右书名号 / 右单书名号
        "《" | "〈" => ",",               // 左书名号 / 左单书名号
        "、" => "\\",                     // 顿号（中文输入法下对应物理反斜杠键）
        "【" | "「" | "『" | "〔" => "[", // 左方头括号 / 左直角引号 / 左龟甲括号
        "】" | "」" | "』" | "〕" => "]", // 右方头括号 / 右直角引号 / 右龟甲括号
        "‘" | "’" | "“" | "”" => "'",     // 中文单/双引号（物理单引号键）
        "·" | "\u{301C}" => "`",          // 间隔号 / 波浪号（中文或日文输入法对应物理反引号键）
        "￥" | "¥" => "4",                // 人民币/日元符号（ANSI 键盘中文输入法 Shift+4）
        "……" | "…" => "6",                // 省略号（中文输入法 Shift+6）
        "——" | "—" => "-",                // 破折号（中文输入法 Shift+-）
        _ => {
            let mut chars = key_name.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            // Unicode Fullwidth ASCII 区间 U+FF01 ('！')..=U+FF5E ('～') -> ASCII 0x21..=0x7E
            let code = ch as u32;
            if (0xFF01..=0xFF5E).contains(&code) {
                let ascii = (code - 0xFEE0) as u8 as char;
                return Some(ascii.to_ascii_lowercase().to_string());
            }
            return None;
        }
    };
    Some(mapped.to_owned())
}

/// 将 GPUI / W3C / 常见逻辑键名（大小写不敏感，兼容全角及中日文输入法标点）解析为 USB HID Usage Page 0x07 键码。
pub fn key_name_to_hid(key_name: &str) -> Option<u16> {
    let normalized = normalize_fullwidth_or_cjk_key(key_name);
    let lower = normalized
        .as_deref()
        .map_or_else(|| key_name.to_ascii_lowercase(), str::to_owned);
    let alias = match lower.as_str() {
        "!" => "1",
        "@" => "2",
        "#" => "3",
        "$" => "4",
        "%" => "5",
        "^" => "6",
        "&" => "7",
        "*" => "8",
        "(" => "9",
        ")" => "0",
        "_" | "minus" => "-",
        "+" | "equal" | "equals" => "=",
        "{" | "bracketleft" => "[",
        "}" | "bracketright" => "]",
        "|" | "backslash" => "\\",
        ":" | "semicolon" => ";",
        "\"" | "quote" => "'",
        "~" | "backquote" | "grave" => "`",
        "<" | "comma" => ",",
        ">" | "period" => ".",
        "?" | "slash" => "/",
        " " | "spacebar" => "space",
        "esc" => "escape",
        "return" => "enter",
        "caps_lock" => "capslock",
        "num_lock" | "clear" | "keypadclear" => "numlock",
        "scroll_lock" => "scrolllock",
        "print_screen" | "print" | "prtsc" | "sysrq" => "printscreen",
        "break" => "pause",
        "del" | "forwarddelete" => "delete",
        "ins" => "insert",
        "page_up" | "pgup" => "pageup",
        "page_down" | "pgdn" => "pagedown",
        "arrowup" => "up",
        "arrowdown" => "down",
        "arrowleft" => "left",
        "arrowright" => "right",
        "menu" | "apps" | "application" => "contextmenu",
        "ctrl" | "control" | "lcontrol" | "lctrl" | "ctrlleft" => "controlleft",
        "rcontrol" | "rctrl" | "ctrlright" => "controlright",
        "shift" | "lshift" => "shiftleft",
        "rshift" => "shiftright",
        "alt" | "option" | "lalt" | "loption" | "optionleft" => "altleft",
        "ralt" | "roption" | "altgr" | "optionright" => "altright",
        "meta" | "win" | "super" | "cmd" | "command" | "lmeta" | "lwin" | "lsuper"
        | "commandleft" => "metaleft",
        "rmeta" | "rwin" | "rsuper" | "commandright" => "metaright",
        "kp_0" => "numpad0",
        "kp_1" => "numpad1",
        "kp_2" => "numpad2",
        "kp_3" => "numpad3",
        "kp_4" => "numpad4",
        "kp_5" => "numpad5",
        "kp_6" => "numpad6",
        "kp_7" => "numpad7",
        "kp_8" => "numpad8",
        "kp_9" => "numpad9",
        "kp_decimal" | "kp_dot" => "numpaddecimal",
        "kp_divide" | "kp_slash" => "numpaddivide",
        "kp_multiply" => "numpadmultiply",
        "kp_subtract" | "kp_minus" => "numpadsubtract",
        "kp_add" | "kp_plus" => "numpadadd",
        "kp_enter" => "numpadenter",
        "kp_equal" => "numpadequal",
        "mute" => "audiovolumemute",
        "volumeup" => "audiovolumeup",
        "volumedown" => "audiovolumedown",
        other => other,
    };
    HID_KEY_TABLE
        .iter()
        .find(|entry| entry.canonical_name == alias)
        .map(|entry| entry.hid)
}

/// 将 USB HID Usage ID 转换为规范小写键名。
pub fn hid_to_key_name(hid: u16) -> Option<&'static str> {
    lookup_hid_entry(hid).map(|entry| entry.canonical_name)
}

/// 将 USB HID Usage ID 转换为 Windows PS/2 Set-1 扫描码（含 `extended` 与 `vk_fallback`）。
pub fn hid_to_win_scancode(hid: u16) -> Option<WinScancode> {
    lookup_hid_entry(hid).and_then(|entry| entry.win)
}

/// 将协议层 Windows PS/2 Set-1 扫描码（兼容 `0xE0xx`/`0xE1xx` 及 Win32 `0x0100_0000` 扩展位）反向映射为 USB HID Usage ID。
pub fn win_scancode_to_hid(scancode: u32) -> Option<u16> {
    let low = (scancode & 0xFF) as u16;
    if low == 0 {
        return None;
    }
    let prefix = (scancode >> 8) & 0xFF;
    let extended = prefix == 0xE0 || (scancode & 0x0100_0000) != 0;
    // PS/2 Pause/Break 在部分客户端以 `0xE11D` 或 `0xE145` 上报，统一归并为 HID Pause (`0x48`)。
    if prefix == 0xE1 && (low == 0x1D || low == 0x45) {
        return Some(usage::PAUSE);
    }
    HID_KEY_TABLE
        .iter()
        .find(|entry| {
            entry
                .win
                .is_some_and(|w| w.code != 0 && w.code == low && w.extended == extended)
        })
        .map(|entry| entry.hid)
}

/// 统一解析协议键盘事件的 USB HID Usage ID：优先使用显式 `hid_usage`，缺失时按 Windows Set-1 `scancode` 兜底反查。
pub fn resolve_hid_usage(scancode: u32, hid_usage: Option<u16>) -> Option<u16> {
    hid_usage
        .filter(|usage| *usage != 0)
        .or_else(|| win_scancode_to_hid(scancode))
}

/// 将 USB HID Usage ID 转换为 ANSI macOS `CGKeyCode`（常用默认入口）。
pub fn hid_to_mac_keycode(hid: u16) -> Option<u16> {
    hid_to_mac_keycode_for_layout(hid, MacKeyboardLayout::Ansi)
}

/// 按 ANSI / ISO 物理键盘布局将 USB HID Usage ID 转换为 macOS `CGKeyCode`（ISO 下正确互换 `0x0A` 与 `0x32`）。
pub fn hid_to_mac_keycode_for_layout(hid: u16, layout: MacKeyboardLayout) -> Option<u16> {
    if layout == MacKeyboardLayout::Iso {
        match hid {
            usage::GRAVE => return Some(0x0A),
            usage::INTL_BACKSLASH => return Some(0x32),
            _ => {}
        }
    }
    lookup_hid_entry(hid).and_then(|entry| entry.mac_ansi)
}

/// 将 ANSI macOS `CGKeyCode` 反向映射为规范 USB HID Usage ID。
pub fn mac_keycode_to_hid(keycode: u16) -> Option<u16> {
    mac_keycode_to_hid_for_layout(keycode, MacKeyboardLayout::Ansi)
}

/// 按 ANSI / ISO 物理键盘布局将 macOS `CGKeyCode` 反向映射为规范 USB HID Usage ID。
pub fn mac_keycode_to_hid_for_layout(keycode: u16, layout: MacKeyboardLayout) -> Option<u16> {
    if layout == MacKeyboardLayout::Iso {
        match keycode {
            0x0A => return Some(usage::GRAVE),
            0x32 => return Some(usage::INTL_BACKSLASH),
            _ => {}
        }
    }
    HID_KEY_TABLE
        .iter()
        .find(|entry| entry.mac_reverse_canonical && entry.mac_ansi == Some(keycode))
        .or_else(|| {
            HID_KEY_TABLE
                .iter()
                .find(|entry| entry.mac_ansi == Some(keycode))
        })
        .map(|entry| entry.hid)
}

/// 将 USB HID Usage ID 转换为 Linux `evdev` 键码（Wayland Portal / uinput 直接使用，**不加 8**）。
pub fn hid_to_linux_evdev(hid: u16) -> Option<u16> {
    lookup_hid_entry(hid).and_then(|entry| entry.linux_evdev)
}

/// 将 Linux `evdev` 键码反向映射为 USB HID Usage ID。
pub fn linux_evdev_to_hid(evdev_code: u16) -> Option<u16> {
    HID_KEY_TABLE
        .iter()
        .find(|entry| entry.linux_evdev == Some(evdev_code))
        .map(|entry| entry.hid)
}

/// 将 Linux `evdev` 键码转换为 X11 keycode（统一 `+8`）。
pub const fn evdev_to_x11_keycode(evdev_code: u16) -> u16 {
    evdev_code.saturating_add(LINUX_EVDEV_TO_X11_OFFSET)
}

/// 将 X11 keycode 转换回 Linux `evdev` 键码（统一 `-8`，小于 8 返回 `None` 防止下溢）。
pub const fn x11_keycode_to_evdev(x11_keycode: u16) -> Option<u16> {
    x11_keycode.checked_sub(LINUX_EVDEV_TO_X11_OFFSET)
}

/// 将 USB HID Usage ID 转换为 X11 keycode（`hid_to_linux_evdev + 8`）。
pub fn hid_to_x11_keycode(hid: u16) -> Option<u16> {
    hid_to_linux_evdev(hid).map(evdev_to_x11_keycode)
}

/// 将 X11 keycode 反向映射为 USB HID Usage ID（`x11 - 8 -> evdev -> hid`）。
pub fn x11_keycode_to_hid(x11_keycode: u16) -> Option<u16> {
    x11_keycode_to_evdev(x11_keycode).and_then(linux_evdev_to_hid)
}

/// 远控 macOS 时本地修饰键的映射目标。
pub use crate::protocol::hid_modifiers::{MacKeyMapping, MacModifierTarget, ModifierMappingPolicy};
