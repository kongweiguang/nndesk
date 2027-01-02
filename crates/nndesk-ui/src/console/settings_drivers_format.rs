//! 虚拟外设驱动状态文案格式化与动作决策逻辑（自 `settings_drivers.rs` 拆离）。
//!
//! @author kongweiguang

use super::settings_drivers::{
    AudioDriverAction, DisplayDriverAction, DriverActionTarget, DriverBusyState,
};
use crate::bridge::PeripheralDriverSnapshot;
use crate::{
    bridge::{DriverReadiness, VirtualAudioDriverSummary, VirtualDisplayDriverSummary},
    i18n::{t, tf},
};

/// 将虚拟显示器驱动摘要格式化为克制、无重复前缀的实时状态说明文案。
pub fn format_virtual_display_status(summary: &VirtualDisplayDriverSummary) -> String {
    let label = summary.driver_label.trim();
    let detail = summary.detail.trim();
    match summary.readiness {
        DriverReadiness::Ready => {
            if !detail.is_empty() && has_active_or_fallback_prefix(detail) {
                detail.to_owned()
            } else if !label.is_empty() && !has_ready_prefix(label) {
                tf(
                    "settings.drivers.status_ready_with_label",
                    &[("label", label)],
                )
            } else if !detail.is_empty() {
                detail.to_owned()
            } else {
                t("settings.drivers.status_ready").to_owned()
            }
        }
        DriverReadiness::NeedsInstall => {
            if detail.is_empty() {
                t("settings.drivers.display_needs_install_default").to_owned()
            } else if has_not_installed_prefix(detail) {
                detail.to_owned()
            } else {
                tf(
                    "settings.drivers.status_needs_install_with_detail",
                    &[("detail", detail)],
                )
            }
        }
        DriverReadiness::ActionAvailable => {
            if !detail.is_empty() {
                detail.to_owned()
            } else if !label.is_empty() {
                tf(
                    "settings.drivers.status_repairable_with_label",
                    &[("label", label)],
                )
            } else {
                t("settings.drivers.display_action_available_default").to_owned()
            }
        }
        DriverReadiness::Unsupported => {
            if !detail.is_empty() {
                detail.to_owned()
            } else {
                t("settings.drivers.display_unsupported_default").to_owned()
            }
        }
    }
}

/// 将虚拟麦克风驱动摘要格式化为克制、无重复前缀的实时状态说明文案；
/// `Ready` 态保留 `detail` 中的完整采集设备名与回退提示，不再丢弃括号信息。
pub fn format_virtual_audio_status(summary: &VirtualAudioDriverSummary) -> String {
    let label = summary.driver_label.trim();
    let detail = summary.detail.trim();
    match summary.readiness {
        DriverReadiness::Ready => {
            if !detail.is_empty() {
                if has_ready_prefix(detail) || has_active_or_fallback_prefix(detail) {
                    detail.to_owned()
                } else {
                    tf(
                        "settings.drivers.status_ready_with_label",
                        &[("label", detail)],
                    )
                }
            } else if !label.is_empty() && !has_ready_prefix(label) {
                tf(
                    "settings.drivers.status_ready_with_label",
                    &[("label", label)],
                )
            } else if !label.is_empty() {
                label.to_owned()
            } else {
                t("settings.drivers.status_ready").to_owned()
            }
        }
        DriverReadiness::ActionAvailable => {
            if !detail.is_empty() {
                detail.to_owned()
            } else if summary.can_enable_steam_audio {
                t("settings.drivers.audio_steam_available_default").to_owned()
            } else {
                t("settings.drivers.audio_action_available_default").to_owned()
            }
        }
        DriverReadiness::NeedsInstall => {
            if detail.is_empty() {
                t("settings.drivers.audio_needs_install_default").to_owned()
            } else if has_not_configured_or_installed_prefix(detail) {
                detail.to_owned()
            } else {
                tf(
                    "settings.drivers.audio_needs_install_with_detail",
                    &[("detail", detail)],
                )
            }
        }
        DriverReadiness::Unsupported => {
            if !detail.is_empty() {
                detail.to_owned()
            } else {
                t("settings.drivers.audio_unsupported_default").to_owned()
            }
        }
    }
}

/// 依据快照与按块隔离的本地操作态解析虚拟显示器驱动主维护动作。
pub fn resolve_display_driver_action(
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
) -> DisplayDriverAction {
    if let Some(busy) = active_busy_label(snapshot, local_busy, DriverActionTarget::VirtualDisplay)
    {
        return DisplayDriverAction::Busy(busy);
    }
    let display = &snapshot.virtual_display;
    match display.readiness {
        DriverReadiness::Ready => DisplayDriverAction::Refresh,
        DriverReadiness::NeedsInstall => {
            if display.can_install_bundled {
                DisplayDriverAction::InstallBundled
            } else if let Some(url) = non_empty_url(display.download_url.as_deref()) {
                DisplayDriverAction::OpenDownloadPage(url.to_owned())
            } else {
                DisplayDriverAction::Refresh
            }
        }
        DriverReadiness::ActionAvailable => {
            if display.can_install_bundled {
                DisplayDriverAction::RepairBundled
            } else if let Some(url) = non_empty_url(display.download_url.as_deref()) {
                DisplayDriverAction::OpenDownloadPage(url.to_owned())
            } else {
                DisplayDriverAction::Refresh
            }
        }
        DriverReadiness::Unsupported => DisplayDriverAction::None,
    }
}

/// 依据快照与按块隔离的本地操作态解析虚拟麦克风驱动主维护动作。
pub fn resolve_audio_driver_action(
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
) -> AudioDriverAction {
    if let Some(busy) = active_busy_label(snapshot, local_busy, DriverActionTarget::VirtualAudio) {
        return AudioDriverAction::Busy(busy);
    }
    let audio = &snapshot.virtual_audio;
    match audio.readiness {
        DriverReadiness::Ready => AudioDriverAction::RefreshOnly,
        DriverReadiness::NeedsInstall | DriverReadiness::ActionAvailable => {
            if audio.can_enable_steam_audio {
                AudioDriverAction::EnableSteamAudio
            } else if let Some(url) = non_empty_url(audio.vb_cable_url.as_deref()) {
                AudioDriverAction::OpenVbCable(url.to_owned())
            } else {
                AudioDriverAction::RefreshOnly
            }
        }
        DriverReadiness::Unsupported => AudioDriverAction::None,
    }
}

/// 提取非空裁剪后的外部驱动链接。
pub(crate) fn non_empty_url(url: Option<&str>) -> Option<&str> {
    url.map(str::trim).filter(|u| !u.is_empty())
}

/// 判断驱动详情文本是否已带「当前生效 / 原选回退」语义前缀（兼容中英文，避免重复拼接）。
pub(super) fn has_active_or_fallback_prefix(text: &str) -> bool {
    text.starts_with("当前生效")
        || text.starts_with("原选驱动")
        || text.starts_with("原选声卡")
        || text.starts_with("Active")
        || text.starts_with("Preferred ")
}

/// 判断驱动标签或详情是否已带「已就绪」语义前缀（兼容中英文）。
pub(super) fn has_ready_prefix(text: &str) -> bool {
    text.starts_with("已就绪") || text.starts_with("Ready")
}

/// 判断驱动详情是否已带「未安装」语义前缀（兼容中英文）。
pub(super) fn has_not_installed_prefix(text: &str) -> bool {
    text.starts_with("未安装") || text.starts_with("Not installed")
}

/// 判断音频驱动详情是否已带「未配置 / 未安装」语义前缀（兼容中英文）。
pub(super) fn has_not_configured_or_installed_prefix(text: &str) -> bool {
    has_not_installed_prefix(text)
        || text.starts_with("未配置")
        || text.starts_with("Not configured")
}

/// 提取当前针对指定块生效的进行中动作提示文案（本地按块态优先；本地另一块忙碌时不误伤本块）。
pub(super) fn active_busy_label(
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
    row: DriverActionTarget,
) -> Option<String> {
    if let Some(busy) = local_busy {
        return busy.label_for(row).map(str::to_owned);
    }
    snapshot
        .busy_action
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}
