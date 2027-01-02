//! 远程会话顶栏「安全状态」单一真值模型、精致双色盾牌徽章与快捷防护卡片。
//!
//! 设计原因与约束：
//! - 顶栏盾牌图标与弹层头部共用 `resolve_security_status`，彻底根治 macOS/Linux 上顶栏中性灰、
//!   展开弹层却误亮橙色「需关注」告警的状态分裂；
//! - 采用 `ShieldCheck` / `ShieldAlert` / `ShieldKeyhole` 三态语义矢量图标叠加微透明同色系描边底徽章，
//!   在浅/深双主题下兼具精致质感与克制信息层级，零硬编码色值。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Hsla, MouseButton,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_domain::{DeviceOs, PrivacyScreenMode};

use crate::{
    session::{
        RemoteSessionView,
        ack_tracker::SystemControlAckTracker,
        capabilities::SessionFeature,
        capture_policy::can_open_session_topbar_popovers,
    },
    theme::ThemeTokens,
    window_drag::TitlebarInteractiveExt,
};

/// 远程会话安全状态三态等级（顶栏徽章与安全弹层共享唯一真值）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SecurityStatusLevel {
    /// 已开启防窥模式、断开自动锁屏或锁定远端键鼠中的任意一项主动防护。
    Protected,
    /// 被控端支持防窥模式（按宿主机真实能力矩阵上报），但尚未开启任何主动会话防护项。
    Attention,
    /// 端到端 TLS 1.3 加密通道已就绪，且被控端当前未启用防窥能力时保持克制中性态。
    Standard,
}

/// 顶栏安全盾牌与弹层头部共用的纯展示决策快照。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecurityStatusSummary {
    pub level: SecurityStatusLevel,
    pub icon: IconName,
    pub badge_label: &'static str,
    pub tooltip: &'static str,
}

/// 安全状态解析输入快照，集中表达已确认防护项、平台能力与 ACK 超时/恢复未完成态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SecurityStatusInput {
    pub privacy_enabled: bool,
    pub lock_on_disconnect: bool,
    pub remote_input_locked: bool,
    pub privacy_supported: bool,
    pub privacy_reconcile_required: bool,
    pub privacy_recovery_pending: bool,
    pub input_lock_reconcile_required: bool,
    pub input_lock_recovery_pending: bool,
}

/// 结合 ACK 待对账与恢复未完成态解析安全状态单一真值：
/// 只要存在任一未对账或恢复未完成态，最高优先级返回警示态 `Attention`，绝不误显绿色「已防护」。
pub fn resolve_security_status_detailed(input: SecurityStatusInput) -> SecurityStatusSummary {
    if input.privacy_recovery_pending || input.input_lock_recovery_pending {
        SecurityStatusSummary {
            level: SecurityStatusLevel::Attention,
            icon: IconName::ShieldAlert,
            badge_label: crate::i18n::t("session.security.badge_recovery_pending"),
            tooltip: crate::i18n::t("session.security.tooltip_recovery_pending"),
        }
    } else if input.privacy_reconcile_required || input.input_lock_reconcile_required {
        SecurityStatusSummary {
            level: SecurityStatusLevel::Attention,
            icon: IconName::ShieldAlert,
            badge_label: crate::i18n::t("session.security.badge_reconcile"),
            tooltip: crate::i18n::t("session.security.tooltip_reconcile"),
        }
    } else if input.privacy_enabled || input.lock_on_disconnect || input.remote_input_locked {
        SecurityStatusSummary {
            level: SecurityStatusLevel::Protected,
            icon: IconName::ShieldCheck,
            badge_label: crate::i18n::t("session.security.badge_protected"),
            tooltip: crate::i18n::t("session.security.tooltip_protected"),
        }
    } else if input.privacy_supported {
        SecurityStatusSummary {
            level: SecurityStatusLevel::Attention,
            icon: IconName::ShieldAlert,
            badge_label: crate::i18n::t("session.security.badge_attention"),
            tooltip: crate::i18n::t("session.security.tooltip_attention"),
        }
    } else {
        SecurityStatusSummary {
            level: SecurityStatusLevel::Standard,
            icon: IconName::ShieldKeyhole,
            badge_label: crate::i18n::t("session.security.badge_standard"),
            tooltip: crate::i18n::t("session.security.tooltip_standard"),
        }
    }
}

/// 直接从会话 ACK 状态机、断开自动锁屏及防窥能力解析安全状态，供视图与回归测试共用。
pub fn resolve_security_status_from_tracker(
    tracker: &SystemControlAckTracker,
    lock_on_disconnect: bool,
    privacy_supported: bool,
) -> SecurityStatusSummary {
    resolve_security_status_detailed(SecurityStatusInput {
        privacy_enabled: tracker.privacy_screen_enabled,
        lock_on_disconnect,
        remote_input_locked: tracker.remote_input_locked,
        privacy_supported,
        privacy_reconcile_required: tracker.privacy_reconcile_required(),
        privacy_recovery_pending: tracker.privacy_recovery_pending,
        input_lock_reconcile_required: tracker.input_lock_reconcile_required(),
        input_lock_recovery_pending: tracker.input_lock_recovery_pending,
    })
}

/// 按当前已确认防护状态与平台能力解析安全状态单一真值，杜绝顶栏与弹层口径不一致。
pub fn resolve_security_status(
    privacy_enabled: bool,
    lock_on_disconnect: bool,
    remote_input_locked: bool,
    privacy_supported: bool,
) -> SecurityStatusSummary {
    resolve_security_status_detailed(SecurityStatusInput {
        privacy_enabled,
        lock_on_disconnect,
        remote_input_locked,
        privacy_supported,
        privacy_reconcile_required: false,
        privacy_recovery_pending: false,
        input_lock_reconcile_required: false,
        input_lock_recovery_pending: false,
    })
}

/// 解析快捷安全弹层中「防窥黑屏」开关点击目标：
/// 处于待对账或恢复未完成态时强制收敛为 `PrivacyScreenMode::Off` 安全恢复，绝不反向发送开启请求遭拦截。
pub const fn resolve_privacy_popover_click_target(
    requested_checked: bool,
    reconcile_required: bool,
    recovery_pending: bool,
) -> PrivacyScreenMode {
    if reconcile_required || recovery_pending {
        PrivacyScreenMode::Off
    } else if requested_checked {
        PrivacyScreenMode::BlackoutCurtain
    } else {
        PrivacyScreenMode::Off
    }
}

/// 计算「锁定远端键鼠」快捷开关的下一目标态：处于待对账或恢复未完成时强制收敛为解锁 `false` 安全恢复。
pub const fn next_input_lock_toggle_target(
    remote_input_locked: bool,
    reconcile_required: bool,
    recovery_pending: bool,
) -> bool {
    if reconcile_required || recovery_pending {
        false
    } else {
        !remote_input_locked
    }
}

/// 快捷安全弹层「防窥黑屏」副标题解析参数包，避免多布尔参数漂移并满足参数上限约束。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrivacyPopoverSubtitleInput<'a> {
    pub privacy_supported: bool,
    pub privacy_pending: bool,
    pub reconcile_required: bool,
    pub recovery_pending: bool,
    pub privacy_mode: PrivacyScreenMode,
    pub remote_os: Option<DeviceOs>,
    pub vd_supported: bool,
    pub disabled_reason: Option<&'a str>,
}

/// 生成快捷弹层「防窥黑屏」行副标题，如实反映待对账与恢复未完成态。
pub fn format_privacy_popover_subtitle(input: PrivacyPopoverSubtitleInput<'_>) -> String {
    if !input.privacy_supported {
        return input
            .disabled_reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| crate::i18n::t("session.security.privacy_unsupported"))
            .to_owned();
    }
    if input.privacy_pending {
        return crate::i18n::t("session.security.waiting_remote_ack").to_owned();
    }
    if input.recovery_pending {
        return crate::i18n::t("session.security.privacy_recovery_sub").to_owned();
    }
    if input.reconcile_required {
        return crate::i18n::t("session.security.privacy_reconcile_sub").to_owned();
    }
    match (input.privacy_mode, input.remote_os) {
        (PrivacyScreenMode::BlackoutCurtain, _) => {
            crate::i18n::t("session.security.privacy_curtain_on").to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::Windows)) if input.vd_supported => {
            crate::i18n::t("session.security.privacy_poweroff_win_vd").to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::Windows)) => {
            crate::i18n::t("session.security.privacy_poweroff_win_novd").to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::MacOs)) => {
            crate::i18n::t("session.security.privacy_poweroff_mac").to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, _) => {
            crate::i18n::t("session.security.privacy_poweroff_other").to_owned()
        }
        (PrivacyScreenMode::Off, _) => {
            crate::i18n::t("session.security.privacy_off_sub").to_owned()
        }
    }
}

/// 生成快捷弹层「锁定键鼠」行副标题，如实反映待对账与恢复未完成态。
pub fn format_input_lock_popover_subtitle(
    supported: bool,
    pending: bool,
    reconcile_required: bool,
    recovery_pending: bool,
    remote_input_locked: bool,
    disabled_reason: Option<&str>,
) -> String {
    if !supported {
        return disabled_reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| crate::i18n::t("session.actions.lock_input_unsupported"))
            .to_owned();
    }
    if pending {
        crate::i18n::t("session.security.waiting_remote_ack")
    } else if recovery_pending {
        crate::i18n::t("session.security.lock_recovery_sub")
    } else if reconcile_required {
        crate::i18n::t("session.security.lock_reconcile_sub")
    } else if remote_input_locked {
        crate::i18n::t("session.security.lock_on_sub")
    } else {
        crate::i18n::t("session.security.lock_off_sub")
    }
    .to_owned()
}

/// 根据当前视图实时状态构造 `SecurityStatusSummary`。
pub fn current_security_status(view: &RemoteSessionView) -> SecurityStatusSummary {
    let privacy_supported = view
        .feature_capability(SessionFeature::PrivacyScreen)
        .enabled;
    let control_ack = view.control_ack_snapshot();
    resolve_security_status_from_tracker(&control_ack, view.lock_on_disconnect, privacy_supported)
}

/// 解析安全盾牌在浅/深双主题下的语义文字前景色、柔和徽章底色与细描边色（文字严格满足 WCAG AA，零硬编码色值）。
pub(super) fn security_badge_colors(level: SecurityStatusLevel, theme: ThemeTokens) -> (Hsla, Hsla, Hsla) {
    let dark = theme.is_dark();
    match level {
        SecurityStatusLevel::Protected => (
            theme.success_text,
            theme.success.opacity(if dark { 0.16 } else { 0.10 }),
            theme.success.opacity(if dark { 0.36 } else { 0.26 }),
        ),
        SecurityStatusLevel::Attention => (
            theme.warning_text,
            theme.warning.opacity(if dark { 0.16 } else { 0.10 }),
            theme.warning.opacity(if dark { 0.36 } else { 0.26 }),
        ),
        SecurityStatusLevel::Standard => (
            theme.muted,
            theme.surface,
            if dark {
                theme.border_strong
            } else {
                theme.border
            },
        ),
    }
}

/// 渲染精致双色盾牌徽章内核（供顶栏触发器与安全状态弹层头部共用）。
pub(super) fn render_security_shield_emblem(
    status: SecurityStatusSummary,
    theme: ThemeTokens,
    box_size: f32,
    icon_size: f32,
) -> AnyElement {
    let (fg, bg, border) = security_badge_colors(status.level, theme);
    div()
        .w(px(box_size))
        .h(px(box_size))
        .rounded(px(7.0))
        .border_1()
        .border_color(border)
        .bg(bg)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .text_color(fg)
        .child(Icon::new(status.icon).size(px(icon_size)))
        .into_any_element()
}

/// 渲染顶栏右侧紧邻控制中心的「安全状态」精致盾牌徽章触发器，内置悬停提亮、展开态高亮与会话终态禁用保护；
/// 精确命中框 `.titlebar_occlude()` 防止外层整条顶栏拖动区抢占点击。
pub fn render_security_status_trigger(
    view: &RemoteSessionView,
    open: bool,
    compact_bar: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let disabled = !can_open_session_topbar_popovers(view.snapshot.phase);
    let status = current_security_status(view);
    let (fg, rest_bg, rest_border) = security_badge_colors(status.level, theme);
    let hover_bg = match status.level {
        SecurityStatusLevel::Protected => {
            theme
                .success
                .opacity(if theme.is_dark() { 0.24 } else { 0.16 })
        }
        SecurityStatusLevel::Attention => {
            theme
                .warning
                .opacity(if theme.is_dark() { 0.24 } else { 0.16 })
        }
        SecurityStatusLevel::Standard => theme.hover,
    };
    let hover_fg = match status.level {
        SecurityStatusLevel::Standard => theme.foreground,
        _ => fg,
    };
    let active_bg = if open { theme.selected } else { rest_bg };
    let active_border = if open {
        match status.level {
            SecurityStatusLevel::Standard => theme.accent,
            _ => fg.opacity(0.65),
        }
    } else {
        rest_border
    };

    div()
        .id("session-security-status-trigger")
        .titlebar_occlude()
        .w(px(if compact_bar { 26.0 } else { 28.0 }))
        .h(px(26.0))
        .flex_shrink_0()
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(active_border)
        .bg(active_bg)
        .flex()
        .items_center()
        .justify_center()
        .text_color(fg)
        .when(!disabled, |btn| {
            btn.cursor_pointer().hover(move |style| {
                style
                    .bg(if open { theme.selected } else { hover_bg })
                    .border_color(if open {
                        active_border
                    } else {
                        fg.opacity(0.45)
                    })
                    .text_color(hover_fg)
            })
        })
        .when(disabled, |btn| btn.opacity(0.45).cursor_not_allowed())
        .when(!open, |btn| {
            let tip = if disabled {
                crate::i18n::t("session.security.ended_tooltip")
            } else {
                status.tooltip
            };
            btn.tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |view, _, window, cx| {
            if !disabled {
                view.toggle_security_popover(window, cx);
            }
            cx.stop_propagation();
        }))
        .child(Icon::new(status.icon).size(px(14.5)))
        .into_any_element()
}

pub use super::security_popover_panel::render_security_popover;
