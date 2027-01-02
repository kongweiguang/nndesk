//! macOS 键盘修饰键追踪、权威 `CGEventFlags` 位图计算与键盘生命周期纯状态机。
//!
//! 设计原因：无平台 `cfg` 门控，使左右修饰键独立追踪、CapsLock 翻转与 `FlagsChanged`
//! 分派语义可在 Windows/Linux/macOS 确定性验证，并与 CoreGraphics FFI 薄层彻底隔离。
//!
//! @author kongweiguang

use std::collections::HashSet;

use nndesk_proto::{ModifierFlags, protocol::hid::usage};

/// Apple `CGEventFlags` 权威修饰键位掩码常量。
pub const CG_EVENT_FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;
pub const CG_EVENT_FLAG_SHIFT: u64 = 0x0002_0000;
pub const CG_EVENT_FLAG_CONTROL: u64 = 0x0004_0000;
pub const CG_EVENT_FLAG_ALTERNATE: u64 = 0x0008_0000;
pub const CG_EVENT_FLAG_COMMAND: u64 = 0x0010_0000;
pub const CG_EVENT_FLAG_NUMERIC_PAD: u64 = 0x0020_0000;
pub const CG_EVENT_FLAG_SECONDARY_FN: u64 = 0x0080_0000;

/// Apple `CGEventFlags` 低 16 位设备相关左右修饰键掩码常量（`NX_DEVICE*KEYMASK`）。
pub const NX_DEVICE_LCTL_MASK: u64 = 0x0000_0001;
pub const NX_DEVICE_LSHIFT_MASK: u64 = 0x0000_0002;
pub const NX_DEVICE_RSHIFT_MASK: u64 = 0x0000_0004;
pub const NX_DEVICE_LCMD_MASK: u64 = 0x0000_0008;
pub const NX_DEVICE_RCMD_MASK: u64 = 0x0000_0010;
pub const NX_DEVICE_LALT_MASK: u64 = 0x0000_0020;
pub const NX_DEVICE_RALT_MASK: u64 = 0x0000_0040;
pub const NX_DEVICE_RCTL_MASK: u64 = 0x0000_2000;

/// 左右独立修饰键位追踪器：
/// - 分别追踪 Left/Right Shift/Control/Option/Command，放开左侧 Shift 时若右侧 Shift 仍按下则保持 `SHIFT` 有效；
/// - 收到普通非修饰键时不盲目覆盖物理按下记录，仅在无物理按键记录时以事件 `ModifierFlags` 作为兜底；
///   普通键 KeyUp 只对兜底位做交集清理，避免滞后事件恢复已经释放的修饰键。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MacModifierTracker {
    left_shift: bool,
    right_shift: bool,
    left_ctrl: bool,
    right_ctrl: bool,
    left_alt: bool,
    right_alt: bool,
    left_meta: bool,
    right_meta: bool,
    fallback_flags: ModifierFlags,
}

impl MacModifierTracker {
    /// 更新一次键盘事件的修饰键状态并返回当前有效权威 `ModifierFlags`。
    pub fn on_key_event(
        &mut self,
        hid: u16,
        pressed: bool,
        event_modifiers: ModifierFlags,
    ) -> ModifierFlags {
        let mut is_modifier = true;
        match hid {
            usage::SHIFT_LEFT => self.left_shift = pressed,
            usage::SHIFT_RIGHT => self.right_shift = pressed,
            usage::CONTROL_LEFT => self.left_ctrl = pressed,
            usage::CONTROL_RIGHT => self.right_ctrl = pressed,
            usage::ALT_LEFT => self.left_alt = pressed,
            usage::ALT_RIGHT => self.right_alt = pressed,
            usage::META_LEFT => self.left_meta = pressed,
            usage::META_RIGHT => self.right_meta = pressed,
            _ => is_modifier = false,
        }
        if is_modifier {
            self.fallback_flags = self.physical_flags();
        } else if pressed {
            self.fallback_flags = event_modifiers;
        } else {
            // 普通键 KeyUp 只允许清除兜底位，不能把滞后事件中的旧修饰键重新置位。
            self.fallback_flags = ModifierFlags(self.fallback_flags.0 & event_modifiers.0);
        }
        self.effective_flags()
    }

    /// 返回当前实际物理按住的修饰键聚合掩码。
    pub fn physical_flags(&self) -> ModifierFlags {
        let mut mask = 0u8;
        if self.left_shift || self.right_shift {
            mask |= ModifierFlags::SHIFT;
        }
        if self.left_ctrl || self.right_ctrl {
            mask |= ModifierFlags::CTRL;
        }
        if self.left_alt || self.right_alt {
            mask |= ModifierFlags::ALT;
        }
        if self.left_meta || self.right_meta {
            mask |= ModifierFlags::META;
        }
        ModifierFlags(mask)
    }

    /// 返回权威有效修饰键位图：物理追踪位与事件兜底位取并集（优先保持真实物理按住状态不断裂）。
    pub fn effective_flags(&self) -> ModifierFlags {
        ModifierFlags(self.physical_flags().0 | self.fallback_flags.0)
    }

    /// 清空全部修饰键状态（用于 `release_all_modifiers` 与断连防卡键）。
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// 在保留全部高位 device-independent 掩码基础上，精准写入左右 `NX_DEVICE_*` 设备相关位；
/// 若某修饰键仅在 `fallback_flags` 中置位且物理左右位均未按下，则兜底补左侧位。
///
/// 设计原因：部分 macOS AppKit / 终端 / 输入法路径会校验低 16 位 `NX_DEVICE*KEYMASK`，
/// 仅设置高位 `CG_EVENT_FLAG_SHIFT` 而不设置 `NX_DEVICE_LSHIFT_MASK` 可能导致大小写与快捷键失灵。
pub fn build_authoritative_cg_flags_for_tracker(
    tracker: &MacModifierTracker,
    caps_lock_on: bool,
    mac_keycode: Option<u16>,
) -> u64 {
    let effective = tracker.effective_flags();
    let mut flags = build_authoritative_cg_flags(effective, caps_lock_on, mac_keycode);
    if tracker.left_shift {
        flags |= NX_DEVICE_LSHIFT_MASK;
    }
    if tracker.right_shift {
        flags |= NX_DEVICE_RSHIFT_MASK;
    }
    if !tracker.left_shift && !tracker.right_shift && effective.contains(ModifierFlags::SHIFT) {
        flags |= NX_DEVICE_LSHIFT_MASK;
    }
    if tracker.left_ctrl {
        flags |= NX_DEVICE_LCTL_MASK;
    }
    if tracker.right_ctrl {
        flags |= NX_DEVICE_RCTL_MASK;
    }
    if !tracker.left_ctrl && !tracker.right_ctrl && effective.contains(ModifierFlags::CTRL) {
        flags |= NX_DEVICE_LCTL_MASK;
    }
    if tracker.left_alt {
        flags |= NX_DEVICE_LALT_MASK;
    }
    if tracker.right_alt {
        flags |= NX_DEVICE_RALT_MASK;
    }
    if !tracker.left_alt && !tracker.right_alt && effective.contains(ModifierFlags::ALT) {
        flags |= NX_DEVICE_LALT_MASK;
    }
    if tracker.left_meta {
        flags |= NX_DEVICE_LCMD_MASK;
    }
    if tracker.right_meta {
        flags |= NX_DEVICE_RCMD_MASK;
    }
    if !tracker.left_meta && !tracker.right_meta && effective.contains(ModifierFlags::META) {
        flags |= NX_DEVICE_LCMD_MASK;
    }
    flags
}

/// 判断给定 macOS `CGKeyCode` 是否为左右修饰键或 CapsLock（共 9 个键码）。
pub const fn is_mac_modifier_or_lock_keycode(kc: u16) -> bool {
    matches!(kc, 0x36..=0x3E)
}

/// macOS 键盘 `CGEvent` 事件类型分类（修饰键与 CapsLock 必须投递 `FlagsChanged` 而非 `KeyDown`/`KeyUp`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacKeyEventKind {
    KeyDown,
    KeyUp,
    FlagsChanged,
}

/// 单次键盘注入动作的纯数据执行计划，便于跨平台回归测试直接校验事件类型、键码、标志位与系统锁目标。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacKeyEventPlan {
    pub kind: MacKeyEventKind,
    pub keycode: u16,
    pub flags: u64,
    /// 非 `None` 时指示 macOS FFI 薄层通过 `IOHIDSetModifierLockState` 同步硬件级 CapsLock 状态。
    pub target_caps_lock: Option<bool>,
}

/// macOS 键盘修饰键、CapsLock 与已按键生命周期纯状态机（无平台 `cfg` 门控）。
///
/// 设计原因：将 CapsLock 翻转语义、左右修饰键 `FlagsChanged` 分派与防卡键释放序列收敛至跨平台状态机，
/// 彻底隔离 `CoreGraphics`/`IOKit` 薄 FFI 并允许在 Windows/Linux/macOS 直接单测锁死。
#[derive(Clone, Debug, Default)]
pub struct MacKeyboardLifecycle {
    modifier_tracker: MacModifierTracker,
    caps_lock_on: bool,
    pressed_keycodes: HashSet<u16>,
}

impl MacKeyboardLifecycle {
    /// 以当前观察到的系统 CapsLock 初始状态创建键盘生命周期状态机。
    pub fn new(caps_lock_on: bool) -> Self {
        Self {
            modifier_tracker: MacModifierTracker::default(),
            caps_lock_on,
            pressed_keycodes: HashSet::new(),
        }
    }

    /// 返回状态机当前维护的 CapsLock 镜像状态。
    pub const fn caps_lock_on(&self) -> bool {
        self.caps_lock_on
    }

    /// 返回当前权威聚合修饰键标志。
    pub fn modifier_flags(&self) -> ModifierFlags {
        self.modifier_tracker.effective_flags()
    }

    /// 计算供鼠标/滚轮事件使用的完整权威 `CGEventFlags`（含左右 `NX_DEVICE_*` 与 `ALPHA_SHIFT`）。
    pub fn mouse_cg_flags(&self) -> u64 {
        build_authoritative_cg_flags_for_tracker(&self.modifier_tracker, self.caps_lock_on, None)
    }

    /// 根据一次可靠键盘事件更新内部状态并产出精确的 `MacKeyEventPlan`。
    ///
    /// 约束：
    /// - `CAPS_LOCK` 仅在按下边缘翻转 `caps_lock_on` 并回填 `target_caps_lock`，释放边缘不重复翻转；
    /// - 全部 9 个修饰/锁键统一输出 `MacKeyEventKind::FlagsChanged`；
    /// - 普通键按 `pressed` 输出 `KeyDown`/`KeyUp` 并携带完整权威标志位。
    pub fn plan_key_event(
        &mut self,
        hid: u16,
        mac_kc: u16,
        pressed: bool,
        event_modifiers: ModifierFlags,
    ) -> MacKeyEventPlan {
        self.modifier_tracker
            .on_key_event(hid, pressed, event_modifiers);
        if hid == usage::CAPS_LOCK {
            let target_caps_lock = if pressed {
                self.caps_lock_on = !self.caps_lock_on;
                Some(self.caps_lock_on)
            } else {
                None
            };
            let flags = build_authoritative_cg_flags_for_tracker(
                &self.modifier_tracker,
                self.caps_lock_on,
                Some(mac_kc),
            );
            return MacKeyEventPlan {
                kind: MacKeyEventKind::FlagsChanged,
                keycode: mac_kc,
                flags,
                target_caps_lock,
            };
        }
        if pressed {
            self.pressed_keycodes.insert(mac_kc);
        } else {
            self.pressed_keycodes.remove(&mac_kc);
        }
        let kind = if is_mac_modifier_or_lock_keycode(mac_kc) {
            MacKeyEventKind::FlagsChanged
        } else if pressed {
            MacKeyEventKind::KeyDown
        } else {
            MacKeyEventKind::KeyUp
        };
        let flags = build_authoritative_cg_flags_for_tracker(
            &self.modifier_tracker,
            self.caps_lock_on,
            Some(mac_kc),
        );
        MacKeyEventPlan {
            kind,
            keycode: mac_kc,
            flags,
            target_caps_lock: None,
        }
    }

    /// 生成防卡键全释放序列：先释放所有按住的普通键（保留 `caps_lock_on` 对应位），
    /// 清空修饰追踪器后为曾按住的修饰键（或非空 `fallback_flags`）补发 `FlagsChanged` 清零事件。
    pub fn plan_release_all(&mut self) -> Vec<MacKeyEventPlan> {
        let mut normal_keys = Vec::new();
        let mut held_mods = Vec::new();
        for kc in self.pressed_keycodes.drain() {
            if is_mac_modifier_or_lock_keycode(kc) {
                if kc != 0x39 {
                    held_mods.push(kc);
                }
            } else {
                normal_keys.push(kc);
            }
        }
        normal_keys.sort_unstable();
        held_mods.sort_unstable();
        let had_fallback_mods = self.modifier_tracker.effective_flags().0 != 0;
        self.modifier_tracker.reset();

        let mut plans = Vec::with_capacity(normal_keys.len() + held_mods.len().max(1));
        for kc in normal_keys {
            plans.push(MacKeyEventPlan {
                kind: MacKeyEventKind::KeyUp,
                keycode: kc,
                flags: build_authoritative_cg_flags_for_tracker(
                    &self.modifier_tracker,
                    self.caps_lock_on,
                    Some(kc),
                ),
                target_caps_lock: None,
            });
        }
        if !held_mods.is_empty() {
            for kc in held_mods {
                plans.push(MacKeyEventPlan {
                    kind: MacKeyEventKind::FlagsChanged,
                    keycode: kc,
                    flags: build_authoritative_cg_flags_for_tracker(
                        &self.modifier_tracker,
                        self.caps_lock_on,
                        Some(kc),
                    ),
                    target_caps_lock: None,
                });
            }
        } else if had_fallback_mods {
            plans.push(MacKeyEventPlan {
                kind: MacKeyEventKind::FlagsChanged,
                keycode: 0x38,
                flags: build_authoritative_cg_flags_for_tracker(
                    &self.modifier_tracker,
                    self.caps_lock_on,
                    None,
                ),
                target_caps_lock: None,
            });
        }
        plans
    }
}

/// 根据远控端维护的权威修饰键、CapsLock 状态与目标 `CGKeyCode` 计算干净的 `CGEventFlags` 位图：
/// 始终显式覆写事件标志位，彻底防止 macOS 在锁屏快捷键（Ctrl+Cmd+Q）后将旧修饰位污染到后续事件。
pub const fn build_authoritative_cg_flags(
    modifiers: ModifierFlags,
    caps_lock_on: bool,
    mac_keycode: Option<u16>,
) -> u64 {
    let mut flags = 0u64;
    if caps_lock_on {
        flags |= CG_EVENT_FLAG_ALPHA_SHIFT;
    }
    if modifiers.contains(ModifierFlags::SHIFT) {
        flags |= CG_EVENT_FLAG_SHIFT;
    }
    if modifiers.contains(ModifierFlags::CTRL) {
        flags |= CG_EVENT_FLAG_CONTROL;
    }
    if modifiers.contains(ModifierFlags::ALT) {
        flags |= CG_EVENT_FLAG_ALTERNATE;
    }
    if modifiers.contains(ModifierFlags::META) {
        flags |= CG_EVENT_FLAG_COMMAND;
    }
    if let Some(kc) = mac_keycode {
        if is_mac_function_or_nav_keycode(kc) {
            flags |= CG_EVENT_FLAG_SECONDARY_FN;
        }
        if is_mac_numpad_or_arrow_keycode(kc) {
            flags |= CG_EVENT_FLAG_NUMERIC_PAD;
        }
    }
    flags
}

/// 判断给定 macOS `CGKeyCode` 是否为功能键/导航键（如 F1-F20、Home/End/PgUp/PgDn/ForwardDelete），需携带 `SecondaryFn`。
const fn is_mac_function_or_nav_keycode(kc: u16) -> bool {
    matches!(
        kc,
        0x40 | 0x4F
            | 0x50
            | 0x5A
            | 0x60..=0x65
            | 0x67
            | 0x69..=0x6B
            | 0x6D
            | 0x6F
            | 0x71..=0x7A
            | 0x7B..=0x7E
    )
}

/// 判断给定 macOS `CGKeyCode` 是否为小键盘或方向键，按 macOS 事件规范附带 `NumericPad` 标志位。
const fn is_mac_numpad_or_arrow_keycode(kc: u16) -> bool {
    matches!(
        kc,
        0x41 | 0x43
            | 0x45
            | 0x47
            | 0x4B
            | 0x4C
            | 0x4E
            | 0x51..=0x59
            | 0x5B
            | 0x5C
            | 0x5F
            | 0x7B..=0x7E
    )
}
