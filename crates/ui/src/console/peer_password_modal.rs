//! 已保存非同账号设备的简洁密码输入模态（拆离自 `quick_assist_lan_connect.rs` 以遵守 500 行拆分规则）。
//!
//! 复用 `lan_connect_credential_input` 掩码输入与「记住密码」勾选框（默认不勾选，关闭即清零）；
//! 仅在握手收到 `AuthResult { accepted: true }` 后由会话层写入加密 `SecretVault`。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Role, TestSupportExt as _, Window, assets::IconName,
    component::input::Input, div, prelude::*, px,
};
use nndesk_proto::DeviceOs;

use crate::{
    bridge::SessionLaunchRequest,
    console::{
        MainConsoleView, NoticeKind,
        modals::{ConsoleModal, render_modal_header},
    },
    theme::{ThemeTokens, ui_popup::popup_surface, ui_surface::os_badge},
};

/// 提交已保存设备的简洁密码模态框：支持留空走已信任设备策略，勾选「记住密码」仅在握手成功后写入 Vault。
pub(super) fn submit_peer_password_modal(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    let (device_id, peer_name, target_input, access_mode, profile, preferred_display_id) =
        match view.active_modal.clone() {
            Some(ConsoleModal::PromptPeerPassword {
                device_id,
                peer_name,
                target_input,
                access_mode,
                profile,
                preferred_display_id,
                ..
            }) => (
                device_id,
                peer_name,
                target_input,
                access_mode,
                profile,
                preferred_display_id,
            ),
            _ => return,
        };
    let raw = view
        .lan_connect_credential_input
        .read(cx)
        .value()
        .to_string();
    let trimmed = raw.trim();
    let req = SessionLaunchRequest {
        device_id: Some(device_id),
        target_input,
        credential: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
        access_mode,
        profile,
        preferred_display_id,
    };
    let remember = view.lan_connect_remember_password;
    match view.bridge.open_session_with_options(req, remember) {
        Ok(()) => {
            view.close_modal_and_clear_lan_credential(window, cx);
            view.show_notice(
                NoticeKind::Success,
                crate::i18n::tf(
                    "console.actions.opening_control_session",
                    &[("name", &peer_name)],
                ),
                cx,
            );
        }
        Err(err) => {
            view.lan_connect_error = Some(err);
            cx.notify();
        }
    }
}

/// 渲染已保存非同账号设备的简洁密码输入模态（复用掩码输入框与「记住密码」勾选框，默认不勾选）。
pub(super) fn render_peer_password_modal(
    view: &MainConsoleView,
    peer_name: &str,
    peer_os: DeviceOs,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_note = view.lan_connect_error.clone();
    popup_surface(theme, px(400.0))
        .padding(px(18.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::KeyRound,
                    theme.accent,
                    crate::i18n::t("console.peer_password.modal_title"),
                    "modal-peer-password-close",
                    false,
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(os_badge(theme, peer_os, true))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(theme.text_heading)
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(peer_name.to_owned()),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .line_height(gpui_kit::relative(1.45))
                        .text_color(theme.muted)
                        .child(crate::i18n::t("console.peer_password.help")),
                )
                .child(
                    Input::new(&view.lan_connect_credential_input)
                        .id("lan_connect_credential_input"),
                )
                .child(
                    div().flex().items_center().child(
                        gpui_kit::component::checkbox::Checkbox::new("peer-password-remember")
                            .checked(view.lan_connect_remember_password)
                            .label(crate::i18n::t("console.quick_assist.remember_password"))
                            .on_click(cx.listener(|view, checked: &bool, _, cx| {
                                view.lan_connect_remember_password = *checked;
                                cx.notify();
                            })),
                    ),
                )
                .when_some(error_note, |card, err| {
                    card.child(
                        div()
                            .id("peer_password_error")
                            .test_support()
                            .role(Role::Alert)
                            .aria_label(err.clone())
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(crate::theme::action_button(
                            "modal-peer-password-cancel",
                            crate::theme::ActionButtonVariant::Secondary,
                            crate::i18n::t("console.modal.cancel"),
                            None,
                            false,
                            cx.listener(|view, _, window, cx| {
                                view.close_modal_and_clear_lan_credential(window, cx);
                            }),
                        ))
                        .child(crate::theme::action_button(
                            "modal-peer-password-submit",
                            crate::theme::ActionButtonVariant::Primary,
                            crate::i18n::t("console.lan_connect.submit"),
                            None,
                            false,
                            cx.listener(|view, _, window, cx| {
                                submit_peer_password_modal(view, window, cx);
                            }),
                        )),
                ),
        )
        .into_any_element()
}
