//! 顶栏安全盾牌浮层卡片渲染（自 `security_popover.rs` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString, Window, assets::IconName,
    component::Icon, div, prelude::*, px,
};
use nndesk_proto::AccessMode;

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center_security::evaluate_host_audio_switch_gates,
    },
    theme::{
        ThemeTokens,
        ui_popup::{PopupSwitchRowSpec, popup_surface, popup_switch_row},
    },
};

use super::security_popover::{
    PrivacyPopoverSubtitleInput, current_security_status, format_input_lock_popover_subtitle,
    format_privacy_popover_subtitle, render_security_shield_emblem,
    resolve_privacy_popover_click_target, security_badge_colors,
};

/// 渲染点击顶栏盾牌图标弹出的「安全状态」快捷防护卡片：
/// 全部开关行整行可点、禁用项点击明确反馈中文原因，并自动钳制高度防紧凑小窗裁切。
pub fn render_security_popover(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let status = current_security_status(view);
    let (status_color, pill_bg, pill_border) = security_badge_colors(status.level, theme);
    let control_ack = view.control_ack_snapshot();
    let privacy_enabled = control_ack.privacy_screen_enabled;
    let privacy_mode = control_ack.privacy_mode;
    let privacy_pending = control_ack.pending_privacy_screen.is_some();
    let privacy_reconcile = control_ack.privacy_reconcile_required();
    let privacy_recovery_pending = control_ack.privacy_recovery_pending;
    let host_muted = control_ack.host_muted;
    let mute_pending = control_ack.pending_host_mute.is_some();
    let remote_input_locked = control_ack.remote_input_locked;
    let lock_input_pending = control_ack.pending_remote_input_lock.is_some();
    let input_lock_reconcile = control_ack.input_lock_reconcile_required();
    let input_lock_recovery_pending = control_ack.input_lock_recovery_pending;
    let privacy_cap = view.feature_capability(SessionFeature::PrivacyScreen);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let mute_cap = view.feature_capability(SessionFeature::HostMute);
    let lock_input_cap = view.feature_capability(SessionFeature::LockRemoteInput);

    let privacy_reason = privacy_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| crate::i18n::t("session.security.privacy_unsupported").to_owned());
    let privacy_subtitle = format_privacy_popover_subtitle(PrivacyPopoverSubtitleInput {
        privacy_supported: privacy_cap.enabled,
        privacy_pending,
        reconcile_required: privacy_reconcile,
        recovery_pending: privacy_recovery_pending,
        privacy_mode,
        remote_os: view.snapshot.remote_os,
        vd_supported: vd_cap.enabled,
        disabled_reason: privacy_cap.disabled_reason.as_deref(),
    });

    let lock_input_reason = lock_input_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| crate::i18n::t("session.actions.lock_input_unsupported").to_owned());
    let lock_input_subtitle = format_input_lock_popover_subtitle(
        lock_input_cap.enabled,
        lock_input_pending,
        input_lock_reconcile,
        input_lock_recovery_pending,
        remote_input_locked,
        lock_input_cap.disabled_reason.as_deref(),
    );

    let mute_reason = mute_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| crate::i18n::t("session.security.mute_unsupported").to_owned());
    let mute_gate = evaluate_host_audio_switch_gates(
        view.is_streaming(),
        view.effective_access_mode() == AccessMode::FullControl,
        mute_cap.enabled,
        mute_pending,
        mute_pending,
    );
    let mute_subtitle = if mute_pending {
        crate::i18n::t("session.security.waiting_remote_ack").to_owned()
    } else if !mute_cap.enabled {
        mute_reason.clone()
    } else if let Some(reason) = mute_gate.disabled_reason.clone() {
        reason
    } else if host_muted {
        crate::i18n::t("session.security.mute_on_sub").to_owned()
    } else {
        crate::i18n::t("session.security.mute_off_sub").to_owned()
    };

    let privacy_disabled = !privacy_cap.enabled || privacy_pending;
    let lock_input_disabled = !lock_input_cap.enabled || lock_input_pending;
    let mute_disabled = !mute_gate.mute_enabled;
    let priv_toast = if privacy_pending {
        crate::i18n::t("session.security.privacy_pending_toast").to_owned()
    } else {
        privacy_reason
    };
    let lock_input_toast = if lock_input_pending {
        crate::i18n::t("session.security.lock_pending_toast").to_owned()
    } else {
        lock_input_reason
    };
    let mute_toast = if mute_pending {
        crate::i18n::t("session.security.mute_pending_toast").to_owned()
    } else {
        mute_gate
            .disabled_reason
            .clone()
            .or_else(|| mute_cap.disabled_reason.clone())
            .unwrap_or_else(|| crate::i18n::t("session.security.mute_unsupported").to_owned())
    };
    let max_body_height = (f32::from(window.viewport_size().height) - 48.0).max(80.0);

    let panel = div()
        .id("session-security-popover-scroll")
        .flex()
        .flex_col()
        .p(px(12.0))
        .gap(px(4.0))
        .max_h(px(max_body_height))
        .overflow_y_scroll()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .px(px(4.0))
                .pb(px(9.0))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(render_security_shield_emblem(status, theme, 24.0, 14.0))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(crate::i18n::t("session.security.header")),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded_full()
                        .border_1()
                        .border_color(pill_border)
                        .bg(pill_bg)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(status_color)
                        .child(status.badge_label),
                ),
        )
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sec-pop-privacy",
                label: SharedString::from(crate::i18n::t("session.security.row_privacy")),
                subtitle: Some(SharedString::from(privacy_subtitle)),
                checked: privacy_enabled,
                disabled: privacy_disabled,
                border_bottom: true,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                let ack = view.control_ack_snapshot();
                let target = resolve_privacy_popover_click_target(
                    *checked,
                    ack.privacy_reconcile_required(),
                    ack.privacy_recovery_pending,
                );
                view.set_privacy_mode(target, cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, priv_toast.clone(), cx);
            }))),
        ))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sec-pop-lock-input",
                label: SharedString::from(crate::i18n::t("session.security.row_lock_input")),
                subtitle: Some(SharedString::from(lock_input_subtitle)),
                checked: remote_input_locked,
                disabled: lock_input_disabled,
                border_bottom: true,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_lock_remote_input(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, lock_input_toast.clone(), cx);
            }))),
        ))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sec-pop-mute",
                label: SharedString::from(crate::i18n::t("session.security.row_mute_host")),
                subtitle: Some(SharedString::from(mute_subtitle)),
                checked: host_muted,
                disabled: mute_disabled,
                border_bottom: true,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_host_muted(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, mute_toast.clone(), cx);
            }))),
        ))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sec-pop-autolock",
                label: SharedString::from(crate::i18n::t("session.security.row_autolock")),
                subtitle: Some(SharedString::from(if view.lock_on_disconnect {
                    crate::i18n::t("session.security.autolock_on_sub")
                } else {
                    crate::i18n::t("session.security.autolock_off_sub")
                })),
                checked: view.lock_on_disconnect,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_lock_on_disconnect(*checked, cx);
            }),
            None,
        ))
        .child(
            div()
                .flex_shrink_0()
                .mt(px(2.0))
                .pt(px(8.0))
                .px(px(6.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(px(11.0))
                .text_color(theme.subtle)
                .child(Icon::new(IconName::Lock).size(px(11.0)))
                .child(crate::i18n::t("session.security.tls_footer")),
        );

    div()
        .id("session-security-popover")
        .occlude()
        .pt(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            popup_surface(theme, px(316.0))
                .padding(px(0.0))
                .child(panel),
        )
        .into_any_element()
}
