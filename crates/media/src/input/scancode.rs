//! 硬件扫描码解码与 USB HID Keyboard Usage ID（Page 0x07）到 PS/2 Set-1 扫描码映射表。
//!
//! 设计原因：将大体积静态映射表从 `input/mod.rs` 独立拆出，避免核心入口文件膨胀。
//!
//! @author kongweiguang

/// 解析后的硬件扫描码与扩展键标志（供 `SendInput` `KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY` 使用）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HardwareScancode {
    pub code: u16,
    pub extended: bool,
}

/// 解析协议层传入的 `scancode`（兼容 `0xE0xx` / `0xE1xx` 扩展前缀及常见 USB HID Usage 兜底）。
pub fn decode_hardware_scancode(scancode: u32, hid_usage: Option<u16>) -> Option<HardwareScancode> {
    if scancode != 0 {
        let prefix = (scancode >> 8) & 0xFF;
        let low = (scancode & 0xFF) as u16;
        if low != 0 {
            let extended = prefix == 0xE0 || prefix == 0xE1 || (scancode & 0x0100_0000) != 0;
            return Some(HardwareScancode {
                code: low,
                extended,
            });
        }
    }
    hid_usage.and_then(hid_usage_to_ps2_scancode)
}

/// 将常用 USB HID Keyboard Usage ID（Usage Page 0x07）映射为 Windows PS/2 Set-1 扫描码。
pub const fn hid_usage_to_ps2_scancode(usage: u16) -> Option<HardwareScancode> {
    let (code, extended) = match usage {
        0x04 => (0x1E, false), // A
        0x05 => (0x30, false), // B
        0x06 => (0x2E, false), // C
        0x07 => (0x20, false), // D
        0x08 => (0x12, false), // E
        0x09 => (0x21, false), // F
        0x0A => (0x22, false), // G
        0x0B => (0x23, false), // H
        0x0C => (0x17, false), // I
        0x0D => (0x24, false), // J
        0x0E => (0x25, false), // K
        0x0F => (0x26, false), // L
        0x10 => (0x32, false), // M
        0x11 => (0x31, false), // N
        0x12 => (0x18, false), // O
        0x13 => (0x19, false), // P
        0x14 => (0x10, false), // Q
        0x15 => (0x13, false), // R
        0x16 => (0x1F, false), // S
        0x17 => (0x14, false), // T
        0x18 => (0x16, false), // U
        0x19 => (0x2F, false), // V
        0x1A => (0x11, false), // W
        0x1B => (0x2D, false), // X
        0x1C => (0x15, false), // Y
        0x1D => (0x2C, false), // Z
        0x1E => (0x02, false), // 1
        0x1F => (0x03, false), // 2
        0x20 => (0x04, false), // 3
        0x21 => (0x05, false), // 4
        0x22 => (0x06, false), // 5
        0x23 => (0x07, false), // 6
        0x24 => (0x08, false), // 7
        0x25 => (0x09, false), // 8
        0x26 => (0x0A, false), // 9
        0x27 => (0x0B, false), // 0
        0x28 => (0x1C, false), // Enter
        0x29 => (0x01, false), // Escape
        0x2A => (0x0E, false), // Backspace
        0x2B => (0x0F, false), // Tab
        0x2C => (0x39, false), // Space
        0x2D => (0x0C, false), // -
        0x2E => (0x0D, false), // =
        0x2F => (0x1A, false), // [
        0x30 => (0x1B, false), // ]
        0x31 => (0x2B, false), // \
        0x33 => (0x27, false), // ;
        0x34 => (0x28, false), // '
        0x35 => (0x29, false), // `
        0x36 => (0x33, false), // ,
        0x37 => (0x34, false), // .
        0x38 => (0x35, false), // /
        0x39 => (0x3A, false), // CapsLock
        0x3A => (0x3B, false), // F1
        0x3B => (0x3C, false), // F2
        0x3C => (0x3D, false), // F3
        0x3D => (0x3E, false), // F4
        0x3E => (0x3F, false), // F5
        0x3F => (0x40, false), // F6
        0x40 => (0x41, false), // F7
        0x41 => (0x42, false), // F8
        0x42 => (0x43, false), // F9
        0x43 => (0x44, false), // F10
        0x44 => (0x57, false), // F11
        0x45 => (0x58, false), // F12
        0x46 => (0x37, true),  // PrintScreen
        0x47 => (0x46, false), // ScrollLock
        0x48 => (0x45, false), // Pause
        0x49 => (0x52, true),  // Insert
        0x4A => (0x47, true),  // Home
        0x4B => (0x49, true),  // PageUp
        0x4C => (0x53, true),  // Delete
        0x4D => (0x4F, true),  // End
        0x4E => (0x51, true),  // PageDown
        0x4F => (0x4D, true),  // Right
        0x50 => (0x4B, true),  // Left
        0x51 => (0x50, true),  // Down
        0x52 => (0x48, true),  // Up
        0x53 => (0x45, true),  // NumLock
        0x54 => (0x35, true),  // NumpadDivide
        0x55 => (0x37, false), // NumpadMultiply
        0x56 => (0x4A, false), // NumpadSubtract
        0x57 => (0x4E, false), // NumpadAdd
        0x58 => (0x1C, true),  // NumpadEnter
        0x59 => (0x4F, false), // Numpad1
        0x5A => (0x50, false), // Numpad2
        0x5B => (0x51, false), // Numpad3
        0x5C => (0x4B, false), // Numpad4
        0x5D => (0x4C, false), // Numpad5
        0x5E => (0x4D, false), // Numpad6
        0x5F => (0x47, false), // Numpad7
        0x60 => (0x48, false), // Numpad8
        0x61 => (0x49, false), // Numpad9
        0x62 => (0x52, false), // Numpad0
        0x63 => (0x53, false), // NumpadDecimal
        0x64 => (0x56, false), // IntlBackslash
        0x65 => (0x5D, true),  // ContextMenu
        0x67 => (0x59, false), // NumpadEqual
        0x68 => (0x64, false), // F13
        0x69 => (0x65, false), // F14
        0x6A => (0x66, false), // F15
        0x6B => (0x67, false), // F16
        0x6C => (0x68, false), // F17
        0x6D => (0x69, false), // F18
        0x6E => (0x6A, false), // F19
        0x6F => (0x6B, false), // F20
        0x70 => (0x6C, false), // F21
        0x71 => (0x6D, false), // F22
        0x72 => (0x6E, false), // F23
        0x73 => (0x76, false), // F24
        0x7F => (0x20, true),  // AudioVolumeMute
        0x80 => (0x30, true),  // AudioVolumeUp
        0x81 => (0x2E, true),  // AudioVolumeDown
        0x85 => (0x7E, false), // NumpadComma
        0x87 => (0x73, false), // IntlRo
        0x89 => (0x7D, false), // IntlYen
        0xE0 => (0x1D, false), // Left Control
        0xE1 => (0x2A, false), // Left Shift
        0xE2 => (0x38, false), // Left Alt
        0xE3 => (0x5B, true),  // Left Win/Meta
        0xE4 => (0x1D, true),  // Right Control
        0xE5 => (0x36, false), // Right Shift
        0xE6 => (0x38, true),  // Right Alt
        0xE7 => (0x5C, true),  // Right Win/Meta
        _ => return None,
    };
    Some(HardwareScancode { code, extended })
}

