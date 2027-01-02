//! 本机协助凭证卡子区块：票据展示、6 位临时 PIN、无人值守专用槽位与底部主动作按钮。
//!
//! @author kongweiguang

use super::banner_spec;
use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px, relative,
};

use crate::{
    console::{
        MainConsoleView,
        quick_assist::{compact_ticket, format_pin},
        settings_tabs::{SettingStatusTone, setting_status_indicator},
    },
    theme::{ThemeTokens, ui_surface::status_dot},
};

use super::{
    model, render_alert_banner, render_credential_box, render_field_section, slot_container,
    small_icon_button,
};
use model::*;

/// 渲染「本机协助票据 (Iroh P2P)」及中继在线状态与单键复制按钮，复制前二次校验委派服务与票据有效性。
pub(super) fn render_ticket_block(
    view: &MainConsoleView,
    presentation: &LocalAssistCardPresentation,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let relay_ready = presentation.host_service_ready && view.node_status.ready;
    let status_summary = if !presentation.host_service_ready && view.node_status.ready {
        presentation.status_tag.to_owned()
    } else {
        view.node_status.path_summary.clone()
    };
    let ticket_display = if view.share_ticket.trim().is_empty() {
        crate::i18n::t("console.assist_local.generating_ticket").to_owned()
    } else {
        compact_ticket(&view.share_ticket)
    };
    let header_status = div()
        .flex()
        .items_center()
        .gap(px(5.0))
        .text_size(theme.text_xs)
        .text_color(if relay_ready {
            theme.muted
        } else {
            theme.warning_text
        })
        .child(status_dot(theme, relay_ready))
        .child(status_summary)
        .into_any_element();
    let copy_btn = small_icon_button(
        "assist-copy-ticket",
        IconName::Copy,
        crate::i18n::t("console.assist_local.copy_ticket_tooltip"),
        presentation.copy_ticket_disabled,
        cx.listener(|v, _, _, cx| {
            super::actions::copy_verified_ticket(
                v,
                crate::i18n::t("console.assist_local.copied_ticket_notice"),
                cx,
            )
        }),
    )
    .into_any_element();
    let body = render_credential_box(
        40.0,
        ticket_display,
        13.5,
        FontWeight::SEMIBOLD,
        true,
        copy_btn,
        theme,
    );
    render_field_section(
        crate::i18n::t("console.assist_local.ticket_label"),
        header_status,
        body,
        theme,
    )
    .into_any_element()
}

/// 渲染 6 位临时验证码槽位及轮换策略/混合模式副说明、复制、显隐、刷新按钮与初始化轻提示。
pub(super) fn render_temp_pin_block(
    view: &MainConsoleView,
    presentation: &LocalAssistCardPresentation,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let pin_display = if view.pin_visible {
        format_pin(&view.temporary_pin)
    } else {
        "••• •••".to_owned()
    };
    let note = temp_pin_header_note(
        view.settings_draft.access_policy.pin_rotation,
        presentation.temp_pin_secondary_note,
    );
    let header_note = div()
        .text_size(theme.text_xs)
        .text_color(theme.subtle)
        .child(note)
        .into_any_element();
    let copy_btn = small_icon_button(
        "assist-copy-pin",
        IconName::Copy,
        crate::i18n::t("console.assist_local.copy_pin_tooltip"),
        presentation.copy_pin_disabled,
        cx.listener(|v, _, _, cx| super::actions::copy_verified_pin(v, cx)),
    );
    let eye_btn = small_icon_button(
        "assist-toggle-pin-visibility",
        if view.pin_visible {
            IconName::EyeOff
        } else {
            IconName::Eye
        },
        if view.pin_visible {
            crate::i18n::t("console.assist_local.hide_pin_tooltip")
        } else {
            crate::i18n::t("console.assist_local.show_pin_tooltip")
        },
        false,
        cx.listener(|v, _, _, cx| {
            v.pin_visible = !v.pin_visible;
            cx.notify();
        }),
    );
    let refresh_btn = small_icon_button(
        "assist-refresh-pin",
        IconName::RefreshCw,
        crate::i18n::t("console.assist_local.refresh_pin_tooltip"),
        presentation.refresh_pin_disabled || view.pin_refresh_busy,
        cx.listener(|v, _, _, cx| super::actions::refresh_temporary_pin_async(v, cx)),
    );
    let actions = div()
        .flex()
        .items_center()
        .gap(px(2.0))
        .child(copy_btn)
        .child(eye_btn)
        .child(refresh_btn)
        .into_any_element();
    let body = render_credential_box(
        44.0,
        pin_display,
        17.0,
        FontWeight::BOLD,
        false,
        actions,
        theme,
    );
    render_field_section(
        crate::i18n::t("console.assist_local.temp_pin_label"),
        header_note,
        body,
        theme,
    )
    .when(presentation.show_credential_initializing_hint, |col| {
        col.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::i18n::t("console.assist_local.pin_initializing")),
        )
    })
    .into_any_element()
}

/// 渲染「仅无人值守密码」模式下的专用状态槽；入站暂停或委派服务未就绪时降级为中性说明，避免双告警或误导性绿点。
pub(super) fn render_unattended_only_slot(
    credentials_active: bool,
    ready: bool,
    theme: ThemeTokens,
) -> AnyElement {
    let header_note = div()
        .text_size(theme.text_xs)
        .text_color(theme.subtle)
        .child(crate::i18n::t("console.assist_local.unattended_e2ee_note"))
        .into_any_element();
    let body = if !ready && credentials_active {
        let mut spec = banner_spec(
            "assist-unattended-only-slot",
            theme.warning,
            IconName::CircleAlert,
            theme.warning,
            crate::i18n::t("console.assist_local.unattended_missing_banner"),
            theme.foreground,
        );
        spec.min_h = Some(px(44.0));
        spec.px_pad = 12.0;
        render_alert_banner(spec, theme)
    } else {
        let slot = slot_container("assist-unattended-only-slot", 12.0, theme.border, theme)
            .min_h(px(44.0))
            .flex()
            .flex_col()
            .justify_center();
        if ready {
            let desc = div()
                .text_size(theme.text_xs)
                .line_height(relative(1.35))
                .text_color(theme.muted)
                .child(crate::i18n::t("console.assist_local.unattended_only_desc"));
            slot.gap(px(4.0))
                .child(setting_status_indicator(
                    crate::i18n::t("console.assist_local.unattended_only_indicator"),
                    if credentials_active {
                        SettingStatusTone::Success
                    } else {
                        SettingStatusTone::Muted
                    },
                    theme,
                ))
                .child(desc)
                .into_any_element()
        } else {
            slot.text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::i18n::t(
                    "console.assist_local.unattended_missing_short",
                ))
                .into_any_element()
        }
    };
    render_field_section(
        crate::i18n::t("console.assist_local.auth_method_label"),
        header_note,
        body,
        theme,
    )
    .into_any_element()
}

/// 渲染底部全宽主动作按钮，保持稳定 ID `assist-copy-and-share` 并统一收口前往安全设置与凭证复制动作。
pub(super) fn render_primary_action_button(
    presentation: &LocalAssistCardPresentation,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let action = presentation.primary_action;
    let icon = match action {
        LocalAssistPrimaryAction::CopyShareBundle => IconName::Share2,
        LocalAssistPrimaryAction::CopyTicketOnly => IconName::Copy,
        LocalAssistPrimaryAction::GoToSecuritySettings => IconName::Settings,
    };
    let btn = Button::new("assist-copy-and-share")
        .w_full()
        .small()
        .disabled(presentation.primary_button_disabled)
        .icon(icon)
        .label(presentation.primary_button_label);
    let btn = if action == LocalAssistPrimaryAction::GoToSecuritySettings {
        btn.primary()
    } else {
        btn
    };

    btn.on_click(cx.listener(move |v, _, w, cx| match action {
        LocalAssistPrimaryAction::CopyShareBundle => {
            super::actions::copy_verified_share_bundle(v, cx)
        }
        LocalAssistPrimaryAction::CopyTicketOnly => super::actions::copy_verified_ticket(
            v,
            crate::i18n::t("console.assist_local.copied_ticket_unattended_notice"),
            cx,
        ),
        LocalAssistPrimaryAction::GoToSecuritySettings => {
            super::actions::open_security_settings_tab(v, true, w, cx)
        }
    }))
    .into_any_element()
}
