//! 账号与同步视图子卡片：未登录表单与本机节点身份卡片（自 `account_view.rs` 拆离）。
//!
//! @author kongweiguang


use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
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
    bridge::RegistrationMode,
    console::{
        ConsoleNav, MainConsoleView, settings_view::SettingsTab,
    },
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, selectable_text, soft_tag, status_dot},
    },
};

pub(crate) use super::account_auth::submit_account_auth;
pub use super::account_registration::registration_policy_presentation;
pub(crate) use super::account_registration::toggle_register_mode;

/// 渲染未登录态卡片：内联展示可编辑的自建服务器地址输入框、登录/注册表单与安静离线说明。
pub(super) fn render_signed_out_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let register_mode = view.account_register_mode;
    let busy = view.account_busy.is_busy();
    let error_text = view.account_error.clone();
    let policy = registration_policy_presentation(if register_mode {
        view.account_registration_mode
    } else {
        RegistrationMode::Unknown
    });
    let status_badge = register_mode.then_some(policy.status_badge).flatten();
    let closed_notice = register_mode.then_some(policy.notice).flatten();
    let submit_blocked = register_mode && policy.submit_blocked;
    let invite_error = view.account_invite_error;

    panel_card(theme)
        .bg(theme.surface)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .pb(px(10.0))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.muted)
                                .child(crate::i18n::t("console.account.server_url_label")),
                        )
                        .child(
                            Button::new("account-goto-network-server")
                                .ghost()
                                .xsmall()
                                .label(crate::i18n::t("console.account.network_settings_link"))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.settings_tab = SettingsTab::Network;
                                    view.select_nav(ConsoleNav::Settings, cx);
                                })),
                        ),
                )
                .child(Input::new(&view.server_url_input).disabled(busy)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(theme.text_body)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(if register_mode {
                                    crate::i18n::t("console.account.register_title")
                                } else {
                                    crate::i18n::t("console.account.login_title")
                                }),
                        )
                        .when_some(status_badge, |row, badge| row.child(soft_tag(theme, badge))),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::i18n::t("console.account.server_dual_hint")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&view.account_username_input).disabled(busy)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&view.account_password_input).disabled(busy)),
                        ),
                )
                .when(register_mode && policy.show_invite_code, |col| {
                    let label = if policy.invite_code_required {
                        crate::i18n::t("console.account.invite_label_required")
                    } else {
                        crate::i18n::t("console.account.invite_label_optional")
                    };
                    col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if invite_error {
                                        theme.danger
                                    } else {
                                        theme.muted
                                    })
                                    .child(label),
                            )
                            .child(
                                div()
                                    .when(invite_error, |el| {
                                        el.rounded(theme.radius_ctrl)
                                            .border_2()
                                            .border_color(theme.danger)
                                            .p(px(1.0))
                                    })
                                    .child(
                                        Input::new(&view.account_invite_code_input).disabled(busy),
                                    ),
                            )
                            .when_some(policy.invite_caption, |el, caption| {
                                el.child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(if invite_error {
                                            theme.danger
                                        } else {
                                            theme.muted
                                        })
                                        .child(caption),
                                )
                            }),
                    )
                })
                .when_some(closed_notice, |col, notice| {
                    col.child(
                        div()
                            .rounded(theme.radius_ctrl)
                            .border_1()
                            .border_color(theme.border)
                            .px(px(10.0))
                            .py(px(8.0))
                            .text_size(theme.text_xs)
                            .text_color(theme.warning_text)
                            .child(notice),
                    )
                })
                .when_some(error_text, |col, err| {
                    col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .pt(px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    Button::new("account-submit-auth")
                                        .primary()
                                        .small()
                                        .disabled(busy || submit_blocked)
                                        .label(if busy {
                                            if register_mode {
                                                crate::i18n::t("console.account.registering")
                                            } else {
                                                crate::i18n::t("console.account.logging_in")
                                            }
                                        } else if submit_blocked {
                                            crate::i18n::t("console.account.reg_closed_button")
                                        } else if register_mode {
                                            crate::i18n::t("console.account.register_and_login")
                                        } else {
                                            crate::i18n::t("console.account.login_button")
                                        })
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            submit_account_auth(view, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("account-toggle-mode")
                                        .ghost()
                                        .small()
                                        .disabled(busy)
                                        .label(if register_mode {
                                            crate::i18n::t("console.account.switch_to_login")
                                        } else {
                                            crate::i18n::t("console.account.register_title")
                                        })
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            toggle_register_mode(view, window, cx);
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.subtle)
                                .child(crate::i18n::t("console.account.offline_ok_hint")),
                        ),
                ),
        )
        .into_any_element()
}


/// 渲染底部本机 P2P 节点状态与 `EndpointId` 速览卡片，方便离线直连复制身份标识。
pub(super) fn render_local_node_identity_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let endpoint_full = view.node_status.endpoint_id.as_str().to_owned();
    let endpoint_short = view.node_status.endpoint_id.short_label();
    let endpoint_copy = endpoint_full.clone();

    panel_card(theme)
        .bg(if theme.is_dark() {
            theme.surface
        } else {
            theme.surface_subtle
        })
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(crate::i18n::t("console.account.local_node_title")),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(status_dot(theme, view.node_status.ready))
                        .child(SharedString::from(view.node_status.path_summary.clone())),
                ),
        )
        .child(
            div()
                .min_h(px(36.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    selectable_text(
                        format!("account-local-endpoint-{endpoint_full}"),
                        endpoint_full.clone(),
                        theme,
                        true,
                        1,
                    )
                    .flex_1(),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new("account-copy-endpoint")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .label(crate::i18n::t("console.account.copy"))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.copy_text(
                                    &endpoint_copy,
                                    crate::i18n::tf(
                                        "console.account.copied_endpoint",
                                        &[("id", &endpoint_short)],
                                    ),
                                    cx,
                                );
                            })),
                    ),
                ),
        )
        .into_any_element()
}
