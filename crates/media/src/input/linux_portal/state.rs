//! Wayland RemoteDesktop Portal 常量表、自维护修饰键状态与剪贴板写入工具。
//!
//! 设计原因：Portal 协议不提供修饰键查询接口；将纯状态跟踪与外部剪贴板进程调用从
//! D-Bus 注入主流程拆出，降低 `linux_portal/mod.rs` 的复杂度与行数。
//!
//! @author kongweiguang

use std::{
    io::Write,
    process::{Command, Stdio},
};

use nndesk_protocol::ModifierFlags;

pub(super) const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
pub(super) const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
pub(super) const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";

pub(super) const PORTAL_KEY_RELEASED: u32 = 0;
pub(super) const PORTAL_KEY_PRESSED: u32 = 1;

pub(super) const EVDEV_BTN_LEFT: i32 = 272;
pub(super) const EVDEV_BTN_RIGHT: i32 = 273;
pub(super) const EVDEV_BTN_MIDDLE: i32 = 274;
pub(super) const EVDEV_BTN_SIDE: i32 = 275;
pub(super) const EVDEV_BTN_EXTRA: i32 = 276;

pub(super) const PORTAL_AXIS_VERTICAL: u32 = 0;
pub(super) const PORTAL_AXIS_HORIZONTAL: u32 = 1;

/// 全部 8 个标准修饰键的 Linux `evdev` 裸键码集合。
pub(super) const ALL_MODIFIER_EVDEV_CODES: [u16; 8] = [
    42,  // KEY_LEFTSHIFT
    54,  // KEY_RIGHTSHIFT
    29,  // KEY_LEFTCTRL
    97,  // KEY_RIGHTCTRL
    56,  // KEY_LEFTALT
    100, // KEY_RIGHTALT
    125, // KEY_LEFTMETA
    126, // KEY_RIGHTMETA
];

/// 自维护的 Wayland Portal 修饰键状态表（Portal 协议不提供键盘状态查询接口）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct PortalModifierState {
    shift_left: bool,
    shift_right: bool,
    ctrl_left: bool,
    ctrl_right: bool,
    alt_left: bool,
    alt_right: bool,
    meta_left: bool,
    meta_right: bool,
}

impl PortalModifierState {
    /// 按裸 Linux `evdev` 键码更新左右修饰键按下状态。
    pub(super) fn update(&mut self, evdev_code: u16, down: bool) {
        match evdev_code {
            42 => self.shift_left = down,
            54 => self.shift_right = down,
            29 => self.ctrl_left = down,
            97 => self.ctrl_right = down,
            56 => self.alt_left = down,
            100 => self.alt_right = down,
            125 => self.meta_left = down,
            126 => self.meta_right = down,
            _ => {}
        }
    }

    /// 将自维护的左右修饰键状态聚合为协议层 `ModifierFlags` 位图，供诊断与释放校验使用。
    pub(super) fn to_flags(self) -> ModifierFlags {
        let mut bits = 0u8;
        if self.shift_left || self.shift_right {
            bits |= ModifierFlags::SHIFT;
        }
        if self.ctrl_left || self.ctrl_right {
            bits |= ModifierFlags::CTRL;
        }
        if self.alt_left || self.alt_right {
            bits |= ModifierFlags::ALT;
        }
        if self.meta_left || self.meta_right {
            bits |= ModifierFlags::META;
        }
        ModifierFlags(bits)
    }

    /// 清除全部修饰键状态。
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
}


/// 通过 `wl-copy`（Wayland 优先）或 `xclip` 将文本写入剪贴板，供 `Shift+Insert` 原子粘贴。
pub(super) fn write_wayland_clipboard_text(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &["--type", "text/plain;charset=utf-8"]),
        ("xclip", &["-selection", "clipboard", "-in"]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    false
}
