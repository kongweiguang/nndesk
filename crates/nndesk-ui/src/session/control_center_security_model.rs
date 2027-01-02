//! 控制中心「安全」分页门控与文案纯模型（自 `control_center_security.rs` 拆离）。
//!
//! @author kongweiguang

use nndesk_domain::{DeviceOs, PrivacyScreenMode};



/// 控制中心「安全」分页「启用高权限控制」常驻按钮的可用性门控结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteElevationActionGate {
    pub enabled: bool,
    /// 不可用时的 i18n 键名（区分未串流、仅观看、非 Windows 远端与请求在途四态）。
    pub disabled_reason: Option<&'static str>,
}

impl RemoteElevationActionGate {
    /// 将禁用原因键解析为当前语言的提示文案（保留字面量 `t(...)` 调用以通过词典孤儿键审计）。
    pub fn localized_disabled_reason(&self) -> Option<&'static str> {
        match self.disabled_reason? {
            "session.control_center.sec_elevation_not_streaming" => Some(crate::i18n::t(
                "session.control_center.sec_elevation_not_streaming",
            )),
            "session.control_center.sec_elevation_view_only" => Some(crate::i18n::t(
                "session.control_center.sec_elevation_view_only",
            )),
            "session.control_center.sec_elevation_unsupported_os" => Some(crate::i18n::t(
                "session.control_center.sec_elevation_unsupported_os",
            )),
            "session.control_center.sec_elevation_pending_toast" => Some(crate::i18n::t(
                "session.control_center.sec_elevation_pending_toast",
            )),
            other => Some(crate::i18n::t(other)),
        }
    }
}

/// 统一计算「启用高权限控制」常驻入口可用性：
/// - 仅在已串流、完全控制、远端为 Windows（或尚未上报 OS 的旧端）且无在途提权请求时可操作；
/// - 返回结构化 i18n 键名，便于外置回归测试与 UI 禁用提示共用同一真值源。
pub fn evaluate_remote_elevation_action_gate(
    streaming: bool,
    full_control: bool,
    remote_os: Option<DeviceOs>,
    pending: bool,
) -> RemoteElevationActionGate {
    let disabled_reason = if !streaming {
        Some("session.control_center.sec_elevation_not_streaming")
    } else if !full_control {
        Some("session.control_center.sec_elevation_view_only")
    } else if !matches!(remote_os, Some(DeviceOs::Windows) | None) {
        Some("session.control_center.sec_elevation_unsupported_os")
    } else if pending {
        Some("session.control_center.sec_elevation_pending_toast")
    } else {
        None
    };
    RemoteElevationActionGate {
        enabled: disabled_reason.is_none(),
        disabled_reason,
    }
}

/// 远端扬声器静音与「断开后恢复远端声音设置」开关的统一门控结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostAudioSwitchGate {
    pub mute_enabled: bool,
    pub restore_enabled: bool,
    /// 不可用时的清晰中文原因（仅观看/未串流/远端不支持）。
    pub disabled_reason: Option<String>,
    /// 仅断连恢复开关的附加门禁原因（例如能力矩阵尚未确认）。
    pub restore_disabled_reason: Option<String>,
}

/// 统一计算宿主音频相关开关可用性：
/// - 静音开关仅在「已串流 + 完整控制模式 + 远端支持静音 + 无在途静音请求」时可操作；
/// - 断连恢复开关同样要求已串流、完整控制、远端支持静音且无在途恢复请求，避免仅观看/不支持时仍显示可点开关。
pub fn evaluate_host_audio_switch_gates(
    streaming: bool,
    full_control: bool,
    supports_host_mute: bool,
    mute_pending: bool,
    restore_pending: bool,
) -> HostAudioSwitchGate {
    let disabled_reason = if !streaming {
        Some(crate::i18n::t("session.control_center.sec_audio_not_streaming").to_owned())
    } else if !full_control {
        Some(crate::i18n::t("session.control_center.sec_audio_view_only").to_owned())
    } else if !supports_host_mute {
        Some(crate::i18n::t("session.control_center.sec_audio_unsupported").to_owned())
    } else {
        None
    };
    HostAudioSwitchGate {
        mute_enabled: streaming && full_control && supports_host_mute && !mute_pending,
        restore_enabled: streaming && full_control && supports_host_mute && !restore_pending,
        disabled_reason,
        restore_disabled_reason: None,
    }
}

/// 在通用门禁之上，要求断连恢复必须取得明确的远端能力矩阵；旧版未知能力不影响静音开关兼容行为。
pub fn evaluate_host_audio_switch_gates_with_confirmation(
    streaming: bool,
    full_control: bool,
    supports_host_mute: bool,
    mute_pending: bool,
    restore_pending: bool,
    capability_confirmed: bool,
) -> HostAudioSwitchGate {
    let mut gate = evaluate_host_audio_switch_gates(
        streaming,
        full_control,
        supports_host_mute,
        mute_pending,
        restore_pending,
    );
    if !capability_confirmed {
        gate.restore_enabled = false;
        if gate.disabled_reason.is_none() {
            gate.restore_disabled_reason = Some(
                crate::i18n::t("session.control_center.sec_restore_audio_unconfirmed").to_owned(),
            );
        }
    }
    gate
}

/// 恢复开关与动作共用的唯一门禁；当前已勾选状态绝不能绕过不可用原因。
pub fn restore_host_audio_switch_disabled(
    gate: &HostAudioSwitchGate,
    _restore_host_audio: bool,
) -> bool {
    !gate.restore_enabled
}

/// 生成隐私防窥模式卡片底部的可读状态与行为说明（纯函数，便于外置回归测试校验双平台真熄屏与回退口径）。
///
/// 设计原因：
/// - `MonitorPowerOff` 在 Windows 已升级为「虚拟屏接管 + CCD 断开物理屏真熄屏（无驱动平滑回退纯黑幕布）」，
///   在 macOS 已升级为「两阶段零泄密防捕获黑幕 + 全黑 Gamma 真熄屏」；
/// - 统一以宿主机真实下发的 `HostPlatformCapabilities`（防窥与虚拟屏能力）与 `remote_os` 给出诚实、清晰、
///   含物理紧急退出快捷键（`Ctrl+Alt+P` / `⌃⌥P`）的人性化说明。
pub fn format_privacy_mode_hint(
    mode: PrivacyScreenMode,
    remote_os: Option<DeviceOs>,
    supports_virtual_display: bool,
    privacy_supported: bool,
    privacy_pending: bool,
    disabled_reason: Option<&str>,
) -> String {
    if !privacy_supported {
        return disabled_reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| crate::i18n::t("session.control_center.sec_privacy_unsupported"))
            .to_owned();
    }
    if privacy_pending {
        return crate::i18n::t("session.control_center.sec_privacy_pending").to_owned();
    }
    match (mode, remote_os) {
        (PrivacyScreenMode::Off, Some(DeviceOs::Windows)) if supports_virtual_display => {
            crate::i18n::t("session.control_center.sec_priv_hint_off_win_vd").to_owned()
        }
        (PrivacyScreenMode::Off, Some(DeviceOs::Windows)) => {
            crate::i18n::t("session.control_center.sec_priv_hint_off_win_novd").to_owned()
        }
        (PrivacyScreenMode::Off, Some(DeviceOs::MacOs)) => {
            crate::i18n::t("session.control_center.sec_priv_hint_off_mac").to_owned()
        }
        (PrivacyScreenMode::Off, _) => {
            crate::i18n::t("session.control_center.sec_priv_hint_off_other").to_owned()
        }
        (PrivacyScreenMode::BlackoutCurtain, Some(DeviceOs::MacOs)) => {
            crate::i18n::t("session.control_center.sec_priv_hint_curtain_mac").to_owned()
        }
        (PrivacyScreenMode::BlackoutCurtain, _) => {
            crate::i18n::t("session.control_center.sec_priv_hint_curtain_other").to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::Windows))
            if supports_virtual_display =>
        {
            crate::i18n::t("session.control_center.sec_priv_hint_poweroff_win_vd").to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::Windows)) => {
            crate::i18n::t("session.control_center.sec_priv_hint_poweroff_win_novd").to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::MacOs)) => {
            crate::i18n::t("session.control_center.sec_priv_hint_poweroff_mac").to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, _) => {
            crate::i18n::t("session.control_center.sec_priv_hint_poweroff_other").to_owned()
        }
    }
}

/// 在防窥模式处于待对账或恢复未完成态时生成控制中心优先恢复提示，引导用户点击「关闭」完成恢复。
pub fn format_privacy_recovery_hint(
    privacy_supported: bool,
    privacy_pending: bool,
    reconcile_required: bool,
    recovery_pending: bool,
) -> Option<&'static str> {
    if !privacy_supported || privacy_pending {
        return None;
    }
    if recovery_pending {
        Some(crate::i18n::t(
            "session.control_center.sec_privacy_recovery_hint",
        ))
    } else if reconcile_required {
        Some(crate::i18n::t(
            "session.control_center.sec_privacy_reconcile_hint",
        ))
    } else {
        None
    }
}

/// 生成控制中心「锁定远端键鼠」开关行副标题，如实反映等待确认、恢复未完成与待对账态。
pub fn format_control_center_input_lock_subtitle(
    pending: bool,
    reconcile_required: bool,
    recovery_pending: bool,
) -> &'static str {
    if pending {
        crate::i18n::t("session.control_center.waiting_remote_ack")
    } else if recovery_pending {
        crate::i18n::t("session.control_center.sec_lock_recovery_sub")
    } else if reconcile_required {
        crate::i18n::t("session.control_center.sec_lock_reconcile_sub")
    } else {
        crate::i18n::t("session.control_center.sec_lock_idle_sub")
    }
}

