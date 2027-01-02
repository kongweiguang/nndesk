//! 权威唯一的主控端扩展界面偏好持久化模型（消除 `PersistedUiPrefs` DTO 镜像与双 `From` 胶水）。
//!
//! 设计原因与约束：
//! - 严格保持与既有 `ui_preferences.json` 磁盘键名和默认值的 100% 向后兼容；
//! - `AssistAuthMode`、`MacModifierPref` 与 `ClientUiPrefs` 直接派生 `serde` 并配 `#[serde(default)]`，
//!   避免为同一组字段再维护一层 `PersistedUiPrefs` 镜像结构体。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

/// 默认布尔真值，供旧版缺少新字段的 `ui_preferences.json` 兼容反序列化。
const fn default_true() -> bool {
    true
}

/// 默认 macOS Win 键映射。
const fn default_mac_win() -> MacModifierPref {
    MacModifierPref::Command
}

/// 默认 macOS Alt 键映射。
const fn default_mac_alt() -> MacModifierPref {
    MacModifierPref::Option
}

/// 默认 macOS Ctrl 键映射。
const fn default_mac_ctrl() -> MacModifierPref {
    MacModifierPref::Control
}

/// 远程协助验证方式策略：唯一持久化定义源（snake_case 与现网 JSON 逐字兼容）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistAuthMode {
    #[default]
    PinOnly,
    UnattendedOnly,
    Both,
}

/// macOS 远端修饰键映射目标（snake_case 与现网 JSON 逐字兼容）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacModifierPref {
    Command,
    Option,
    Control,
}

impl MacModifierPref {
    /// 解析可能含旧别名或大小写变体的字符串，无法识别时回退指定默认值。
    pub fn from_legacy_str(raw: &str, default: Self) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "command" | "cmd" | "super" => Self::Command,
            "option" | "opt" | "alt" => Self::Option,
            "control" | "ctrl" => Self::Control,
            _ => default,
        }
    }
}

/// macOS 修饰键三元组偏好。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacKeyMappingPrefs {
    pub win_key: MacModifierPref,
    pub alt_key: MacModifierPref,
    pub ctrl_key: MacModifierPref,
}

impl Default for MacKeyMappingPrefs {
    /// 返回与 `MacKeyMapping::default()` 一致的默认映射。
    fn default() -> Self {
        Self {
            win_key: MacModifierPref::Command,
            alt_key: MacModifierPref::Option,
            ctrl_key: MacModifierPref::Control,
        }
    }
}

/// 归一化驱动偏好标识：去除首尾空白并将空串或 `"auto"` 折叠为 `None`（自动选择）。
pub fn normalize_driver_pref(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
        .map(str::to_owned)
}

/// 桌面与移动端共享的规范化扩展界面偏好磁盘模型（直接序列化为 `ui_preferences.json`）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClientUiPrefs {
    #[serde(default)]
    pub prevent_sleep: bool,
    #[serde(default = "default_true")]
    pub clipboard_assist_auto_detect: bool,
    #[serde(default = "default_true")]
    pub allow_same_account_control: bool,
    #[serde(default)]
    pub assist_auth_mode: Option<AssistAuthMode>,
    #[serde(default = "default_true")]
    pub allow_assist_file_transfer: bool,
    #[serde(default = "default_mac_win")]
    pub mac_win: MacModifierPref,
    #[serde(default = "default_mac_alt")]
    pub mac_alt: MacModifierPref,
    #[serde(default = "default_mac_ctrl")]
    pub mac_ctrl: MacModifierPref,
    #[serde(default)]
    pub server_url: String,
    #[serde(default)]
    pub preferred_virtual_display_driver: Option<String>,
    #[serde(default)]
    pub preferred_virtual_audio_driver: Option<String>,
    #[serde(default = "default_true")]
    pub hardware_codec_enabled: bool,
    #[serde(default)]
    pub keep_virtual_displays_on_disconnect: bool,
    #[serde(default)]
    pub show_telemetry_hud: bool,
    #[serde(default)]
    pub auto_lock_input_in_fullscreen: bool,
}

impl Default for ClientUiPrefs {
    /// 返回遵循最小权限原则与既有默认值的扩展偏好。
    fn default() -> Self {
        Self {
            prevent_sleep: false,
            clipboard_assist_auto_detect: true,
            allow_same_account_control: true,
            assist_auth_mode: None,
            allow_assist_file_transfer: true,
            mac_win: default_mac_win(),
            mac_alt: default_mac_alt(),
            mac_ctrl: default_mac_ctrl(),
            server_url: String::new(),
            preferred_virtual_display_driver: None,
            preferred_virtual_audio_driver: None,
            hardware_codec_enabled: true,
            keep_virtual_displays_on_disconnect: false,
            show_telemetry_hud: false,
            auto_lock_input_in_fullscreen: false,
        }
    }
}

impl ClientUiPrefs {
    /// 解析有效协助鉴权模式（缺失字段时回退默认 `PinOnly`）。
    pub fn effective_assist_auth_mode(&self) -> AssistAuthMode {
        self.assist_auth_mode.unwrap_or(AssistAuthMode::PinOnly)
    }

    /// 归一化驱动偏好字段，防止空字符串或 `"auto"` 被持久化为具体驱动标识。
    pub fn normalize(&mut self) {
        self.preferred_virtual_display_driver =
            normalize_driver_pref(self.preferred_virtual_display_driver.as_deref());
        self.preferred_virtual_audio_driver =
            normalize_driver_pref(self.preferred_virtual_audio_driver.as_deref());
    }
}
