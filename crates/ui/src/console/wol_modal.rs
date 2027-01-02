//! 局域网唤醒（WoL）配置弹层渲染与表单校验。
//!
//! 弹层仅使用语义 `ThemeTokens` 配色与既有 `gpui_kit` 组件；本地校验先于远端提交，
//! 失败时保留用户草稿并在卡片内展示内联错误，提交期间禁用全部输入与按钮。
//!
//! @author kongweiguang

use std::net::Ipv4Addr;

use gpui_kit::{
    AnyElement, Context, Role, TestSupportExt as _, Window,
    assets::IconName,
    component::{Icon, Sizable as _, input::Input},
    div,
    prelude::*,
    px,
};
use nndesk_proto::{DeviceId, MacAddress, WakeOnLanConfig};

use crate::{
    console::{MainConsoleView, modals::render_modal_header},
    theme::{ThemeTokens, ui_popup::popup_surface},
};

/// 将 WoL 表单草稿解析为通过领域校验的配置对象；失败返回可直接展示的中文内联错误。
pub fn parse_wol_form(
    mac_raw: &str,
    broadcast_raw: &str,
    port_raw: &str,
) -> Result<WakeOnLanConfig, String> {
    let mac_trimmed = mac_raw.trim();
    if mac_trimmed.is_empty() {
        return Err(crate::i18n::t("console.wol.err_mac_empty").to_string());
    }
    let mac_address = MacAddress::parse(mac_trimmed).map_err(|err| {
        crate::i18n::tf("console.wol.err_mac_invalid", &[("err", &err.to_string())])
    })?;
    let broadcast = broadcast_raw.trim();
    if broadcast.is_empty() {
        return Err(crate::i18n::t("console.wol.err_broadcast_empty").to_string());
    }
    broadcast
        .parse::<Ipv4Addr>()
        .map_err(|_| crate::i18n::t("console.wol.err_broadcast_invalid").to_string())?;
    let port_trimmed = port_raw.trim();
    if port_trimmed.is_empty() {
        return Err(crate::i18n::t("console.wol.err_port_empty").to_string());
    }
    let port = port_trimmed
        .parse::<u16>()
        .ok()
        .filter(|port| *port >= 1)
        .ok_or_else(|| crate::i18n::t("console.wol.err_port_invalid").to_string())?;
    let config = WakeOnLanConfig {
        mac_address,
        broadcast_addr: broadcast.to_string(),
        port,
    };
    config.validate().map_err(|err| {
        crate::i18n::tf(
            "console.wol.err_config_invalid",
            &[("err", &err.to_string())],
        )
    })?;
    Ok(config)
}

/// 渲染 WoL 配置弹层：MAC 地址、广播地址与 UDP 端口三字段，保存、清除与取消共用统一禁用态。
pub(crate) fn render_wol_modal_card(
    view: &MainConsoleView,
    device_id: DeviceId,
    theme: ThemeTokens,
    _window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let busy = view.wol_busy;
    let error_note = view.wol_error.clone();
    let target_id = device_id;
    let device_name = view
        .devices
        .iter()
        .find(|device| device.id == device_id)
        .map(|device| device.name.clone())
        .unwrap_or_else(|| crate::i18n::t("console.wol.target_device_fallback").to_string());

    popup_surface(theme, px(420.0))
        .padding(px(18.0))
        .child(
            div()
                .id("console-wol-modal")
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::Wifi,
                    theme.accent,
                    crate::i18n::t("console.wol.modal_title"),
                    "modal-wol-close",
                    busy,
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::i18n::tf(
                            "console.wol.modal_desc",
                            &[("name", &device_name)],
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::i18n::t("console.wol.field_mac")),
                        )
                        .child(
                            Input::new(&view.wol_mac_input)
                                .id("wol-mac-input")
                                .disabled(busy),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::i18n::t("console.wol.field_broadcast")),
                        )
                        .child(
                            Input::new(&view.wol_broadcast_input)
                                .id("wol-broadcast-input")
                                .disabled(busy),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::i18n::t("console.wol.field_port")),
                        )
                        .child(
                            Input::new(&view.wol_port_input)
                                .id("wol-port-input")
                                .disabled(busy),
                        ),
                )
                .when_some(error_note, |card, err| {
                    card.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Icon::new(IconName::CircleAlert)
                                    .small()
                                    .text_color(theme.danger),
                            )
                            .child(
                                div()
                                    .id("modal-wol-error")
                                    .test_support()
                                    .role(Role::Alert)
                                    .aria_label(err.clone())
                                    .text_size(theme.text_xs)
                                    .text_color(theme.danger)
                                    .child(err),
                            ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(crate::theme::action_button(
                            "modal-wol-clear",
                            crate::theme::ActionButtonVariant::Secondary,
                            crate::i18n::t("console.wol.clear_button"),
                            None,
                            busy,
                            cx.listener(move |view, _, _, cx| view.clear_wol_config(target_id, cx)),
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(crate::theme::action_button(
                                    "modal-wol-cancel",
                                    crate::theme::ActionButtonVariant::Secondary,
                                    crate::i18n::t("console.wol.cancel"),
                                    None,
                                    busy,
                                    cx.listener(|view, _, _, cx| view.close_modal(cx)),
                                ))
                                .child(crate::theme::action_button(
                                    "modal-wol-save",
                                    crate::theme::ActionButtonVariant::Primary,
                                    if busy {
                                        crate::i18n::t("console.wol.saving")
                                    } else {
                                        crate::i18n::t("console.wol.save_button")
                                    },
                                    None,
                                    busy,
                                    cx.listener(move |view, _, _, cx| {
                                        view.submit_wol_config(target_id, cx)
                                    }),
                                )),
                        ),
                ),
        )
        .into_any_element()
}
