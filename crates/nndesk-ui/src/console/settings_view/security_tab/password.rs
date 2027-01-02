//! 安全页无人值守密码配置与清除确认区块（自 `security_tab` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::AssistAuthMode,
    console::{
        MainConsoleView, PendingUnattendedPasswordOp,
        modals::ConsoleModal,
        settings_tabs::{
            SettingStatusTone,
            setting_status_indicator,
        },
    },
    i18n::t,
    theme::ThemeTokens,
};

use super::{SecurityAuthSectionPresentation, unattended_password_button_label};

/// 渲染「清除…」按钮，在清除忙碌期切换自身文案为「清除中…」并禁用交互。
pub(super) fn render_clear_password_button(
    id: &'static str,
    auth_mode: AssistAuthMode,
    pending: Option<PendingUnattendedPasswordOp>,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let busy = pending.is_some();
    let clearing_busy = pending.is_some_and(|op| op.clearing);
    Button::new(id)
        .ghost()
        .small()
        .disabled(busy)
        .label(if clearing_busy {
            t("settings.security.pwd_btn_clearing")
        } else {
            t("settings.security.pwd_btn_clear")
        })
        .on_click(cx.listener(move |view, _, window, cx| {
            view.open_confirm_modal(
                ConsoleModal::ConfirmClearUnattendedPassword {
                    fallback_to_pin_only: auth_mode == AssistAuthMode::UnattendedOnly,
                },
                window,
                cx,
            );
        }))
        .into_any_element()
}

/// 渲染无人值守密码配置区块：状态指示 +「清除…」按钮、等高小号输入框与主按钮、以及就近长度校验提示。
pub(super) fn render_unattended_password_section(
    view: &MainConsoleView,
    auth_mode: AssistAuthMode,
    presentation: &SecurityAuthSectionPresentation,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let pending = view.unattended_password_pending;
    let busy = pending.is_some();
    let saving_busy = pending.is_some_and(|op| !op.clearing);
    let trimmed_len = view
        .unattended_password_input
        .read(cx)
        .value()
        .trim()
        .chars()
        .count();
    let input_empty = trimmed_len == 0;
    let too_short = !input_empty && trimmed_len < 6;
    let status_tone = if view.unattended_password_configured {
        SettingStatusTone::Success
    } else if presentation.password_status_is_warning {
        SettingStatusTone::Warning
    } else {
        SettingStatusTone::Muted
    };
    let header_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(setting_status_indicator(
            presentation.password_status_label,
            status_tone,
            theme,
        ))
        .when(presentation.show_clear_button, |row| {
            row.child(render_clear_password_button(
                "settings-clear-unattended-pwd",
                auth_mode,
                pending,
                cx,
            ))
        });
    let input_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .child(
            div().flex_1().min_w(px(180.0)).child(
                Input::new(&view.unattended_password_input)
                    .small()
                    .disabled(busy),
            ),
        )
        .child(
            Button::new("settings-save-unattended-pwd")
                .primary()
                .small()
                .disabled(busy || input_empty || too_short)
                .label(unattended_password_button_label(
                    saving_busy,
                    false,
                    view.unattended_password_configured,
                ))
                .on_click(cx.listener(|view, _, window, cx| {
                    view.submit_unattended_password_from_input(window, cx);
                })),
        );

    div()
        .pb(px(12.0))
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .p(px(10.0))
                .rounded(theme.radius_ctrl)
                .bg(theme.background)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(header_row)
                .child(input_row)
                .when(too_short, |box_el| {
                    box_el.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(t("settings.security.pwd_too_short_hint")),
                    )
                }),
        )
        .into_any_element()
}

/// 渲染未启用无人值守密码模式但历史密码仍存在时的紧凑清理行，支持随时一键清除历史凭据。
pub(super) fn render_inactive_password_manage_row(
    view: &MainConsoleView,
    auth_mode: AssistAuthMode,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .pb(px(12.0))
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(t("settings.security.pwd_inactive_label")),
        )
        .child(render_clear_password_button(
            "settings-clear-inactive-unattended-pwd",
            auth_mode,
            view.unattended_password_pending,
            cx,
        ))
        .into_any_element()
}

