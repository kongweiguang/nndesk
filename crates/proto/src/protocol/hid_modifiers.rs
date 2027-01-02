//! macOS 修饰键重映射策略与左/右物理键位转换。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::{
    domain::DeviceOs,
    protocol::{hid::usage, input::ModifierFlags},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MacModifierTarget {
    Command,
    Option,
    Control,
}

/// Win/Linux 与 macOS 之间的三键修饰键映射配置（Win / Alt / Ctrl ↔ Command / Option / Control）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct MacKeyMapping {
    pub win_key: MacModifierTarget,
    pub alt_key: MacModifierTarget,
    pub ctrl_key: MacModifierTarget,
}

impl Default for MacKeyMapping {
    /// 默认直觉映射：Win→Command、Alt→Option、Ctrl→Control。
    fn default() -> Self {
        Self {
            win_key: MacModifierTarget::Command,
            alt_key: MacModifierTarget::Option,
            ctrl_key: MacModifierTarget::Control,
        }
    }
}

impl MacKeyMapping {
    /// 办公快捷键互换预设：Ctrl→Command、Win→Control、Alt→Option，让 Windows/Linux 习惯 `Ctrl+C/V` 无缝操作 macOS。
    pub const fn ctrl_command_swap() -> Self {
        Self {
            win_key: MacModifierTarget::Control,
            alt_key: MacModifierTarget::Option,
            ctrl_key: MacModifierTarget::Command,
        }
    }

    /// 判断当前三键配置是否为严格双射（Command/Option/Control 各出现一次），确保双向重映射完全可逆。
    pub const fn is_bijective(self) -> bool {
        let mut mask = 0u8;
        mask |= target_bit(self.win_key);
        mask |= target_bit(self.alt_key);
        mask |= target_bit(self.ctrl_key);
        mask == 0b111
    }
}

/// 跨操作系统修饰键重映射策略：支持透传、Win/Linux→macOS 与 macOS→Win/Linux 双向转换。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ModifierMappingPolicy {
    #[default]
    Identity,
    ToMacOs(MacKeyMapping),
    FromMacOs(MacKeyMapping),
}

impl ModifierMappingPolicy {
    /// 按主控端与被控端操作系统组合自动推导修饰键映射方向；同构平台保持 `Identity`。
    pub const fn for_os_pair(
        local_os: DeviceOs,
        remote_os: DeviceOs,
        mac_mapping: MacKeyMapping,
    ) -> Self {
        match (local_os, remote_os) {
            (DeviceOs::Windows | DeviceOs::Linux, DeviceOs::MacOs) => Self::ToMacOs(mac_mapping),
            (DeviceOs::MacOs, DeviceOs::Windows | DeviceOs::Linux) => Self::FromMacOs(mac_mapping),
            _ => Self::Identity,
        }
    }

    /// 返回当前策略的逆向策略，便于双向端到端验证与对称重映射。
    pub const fn inverse(self) -> Self {
        match self {
            Self::Identity => Self::Identity,
            Self::ToMacOs(mapping) => Self::FromMacOs(mapping),
            Self::FromMacOs(mapping) => Self::ToMacOs(mapping),
        }
    }

    /// 对单个 USB HID Usage ID 执行修饰键重映射，严格保留左右手区分，普通键与 Shift 透传不变。
    pub const fn remap_hid_usage(self, hid_usage: u16) -> u16 {
        match self {
            Self::Identity => hid_usage,
            Self::ToMacOs(mapping) => match hid_usage {
                usage::CONTROL_LEFT => mac_target_to_hid(mapping.ctrl_key, false),
                usage::CONTROL_RIGHT => mac_target_to_hid(mapping.ctrl_key, true),
                usage::ALT_LEFT => mac_target_to_hid(mapping.alt_key, false),
                usage::ALT_RIGHT => mac_target_to_hid(mapping.alt_key, true),
                usage::META_LEFT => mac_target_to_hid(mapping.win_key, false),
                usage::META_RIGHT => mac_target_to_hid(mapping.win_key, true),
                other => other,
            },
            Self::FromMacOs(mapping) => match hid_usage {
                usage::META_LEFT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Command, false)
                }
                usage::META_RIGHT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Command, true)
                }
                usage::ALT_LEFT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Option, false)
                }
                usage::ALT_RIGHT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Option, true)
                }
                usage::CONTROL_LEFT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Control, false)
                }
                usage::CONTROL_RIGHT => {
                    inverse_mac_target_to_hid(mapping, MacModifierTarget::Control, true)
                }
                other => other,
            },
        }
    }

    /// 对协议层 `ModifierFlags` 位图执行与 `remap_hid_usage` 一致的修饰键位重映射。
    pub const fn remap_modifier_flags(self, flags: ModifierFlags) -> ModifierFlags {
        match self {
            Self::Identity => flags,
            Self::ToMacOs(mapping) => {
                let mut out = if flags.contains(ModifierFlags::SHIFT) {
                    ModifierFlags::SHIFT
                } else {
                    0
                };
                if flags.contains(ModifierFlags::CTRL) {
                    out |= mac_target_to_flag(mapping.ctrl_key);
                }
                if flags.contains(ModifierFlags::ALT) {
                    out |= mac_target_to_flag(mapping.alt_key);
                }
                if flags.contains(ModifierFlags::META) {
                    out |= mac_target_to_flag(mapping.win_key);
                }
                ModifierFlags(out)
            }
            Self::FromMacOs(mapping) => {
                let mut out = if flags.contains(ModifierFlags::SHIFT) {
                    ModifierFlags::SHIFT
                } else {
                    0
                };
                if flags.contains(ModifierFlags::META) {
                    out |= inverse_mac_target_to_flag(mapping, MacModifierTarget::Command);
                }
                if flags.contains(ModifierFlags::ALT) {
                    out |= inverse_mac_target_to_flag(mapping, MacModifierTarget::Option);
                }
                if flags.contains(ModifierFlags::CTRL) {
                    out |= inverse_mac_target_to_flag(mapping, MacModifierTarget::Control);
                }
                ModifierFlags(out)
            }
        }
    }
}

/// 将 macOS 修饰键目标转为位掩码，用于快速校验三键配置是否为双射。
const fn target_bit(target: MacModifierTarget) -> u8 {
    match target {
        MacModifierTarget::Command => 1 << 0,
        MacModifierTarget::Option => 1 << 1,
        MacModifierTarget::Control => 1 << 2,
    }
}

/// 将 macOS 修饰键目标与左右手标志转换为对应 USB HID 修饰键 Usage ID。
const fn mac_target_to_hid(target: MacModifierTarget, right: bool) -> u16 {
    match (target, right) {
        (MacModifierTarget::Command, false) => usage::META_LEFT,
        (MacModifierTarget::Command, true) => usage::META_RIGHT,
        (MacModifierTarget::Option, false) => usage::ALT_LEFT,
        (MacModifierTarget::Option, true) => usage::ALT_RIGHT,
        (MacModifierTarget::Control, false) => usage::CONTROL_LEFT,
        (MacModifierTarget::Control, true) => usage::CONTROL_RIGHT,
    }
}

/// 按正向 `MacKeyMapping` 反求 macOS 修饰键应映射回的 Win/Linux USB HID 修饰键（保留左右手）。
const fn inverse_mac_target_to_hid(
    mapping: MacKeyMapping,
    target: MacModifierTarget,
    right: bool,
) -> u16 {
    if matches_target(mapping.ctrl_key, target) {
        if right {
            usage::CONTROL_RIGHT
        } else {
            usage::CONTROL_LEFT
        }
    } else if matches_target(mapping.alt_key, target) {
        if right {
            usage::ALT_RIGHT
        } else {
            usage::ALT_LEFT
        }
    } else if matches_target(mapping.win_key, target) {
        if right {
            usage::META_RIGHT
        } else {
            usage::META_LEFT
        }
    } else {
        mac_target_to_hid(target, right)
    }
}

/// 将 macOS 修饰键目标转换为 `ModifierFlags` 对应位。
const fn mac_target_to_flag(target: MacModifierTarget) -> u8 {
    match target {
        MacModifierTarget::Command => ModifierFlags::META,
        MacModifierTarget::Option => ModifierFlags::ALT,
        MacModifierTarget::Control => ModifierFlags::CTRL,
    }
}

/// 按正向 `MacKeyMapping` 反求 macOS 修饰键在 Win/Linux 侧对应的 `ModifierFlags` 位。
const fn inverse_mac_target_to_flag(mapping: MacKeyMapping, target: MacModifierTarget) -> u8 {
    if matches_target(mapping.ctrl_key, target) {
        ModifierFlags::CTRL
    } else if matches_target(mapping.alt_key, target) {
        ModifierFlags::ALT
    } else if matches_target(mapping.win_key, target) {
        ModifierFlags::META
    } else {
        mac_target_to_flag(target)
    }
}

/// 在 `const fn` 上下文中比较两个 `MacModifierTarget` 是否相等。
const fn matches_target(a: MacModifierTarget, b: MacModifierTarget) -> bool {
    matches!(
        (a, b),
        (MacModifierTarget::Command, MacModifierTarget::Command)
            | (MacModifierTarget::Option, MacModifierTarget::Option)
            | (MacModifierTarget::Control, MacModifierTarget::Control)
    )
}
