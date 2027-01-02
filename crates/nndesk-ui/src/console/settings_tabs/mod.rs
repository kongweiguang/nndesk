//! 设置页「网络」分页实现，并重导出复用的设置行/分段按钮与「键盘」分页。
//!
//! @author kongweiguang

mod keyboard_tab;
mod relay_card;
mod widgets;

pub(crate) use keyboard_tab::render_keyboard_tab;
pub(crate) use widgets::{
    SettingStatusTone, choice_button, choice_button_with_disabled, setting_row,
    setting_row_with_desc, setting_status_colors, setting_status_indicator,
};

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, SharedString,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_session_core::ports::transport::RelayPolicy;

use crate::{
    console::{MainConsoleView, NoticeKind, actions::relay_policy_matches_url},
    i18n::{t, tf},
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, section_header, status_dot},
    },
};

/// 渲染「网络」分页：自建服务器地址与连通性测试、Iroh 中继策略、自定义 Relay 地址与 mDNS 开关。
pub(crate) fn render_network_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let relay_policy = &settings.relay_policy;
    let is_custom_relay =
        view.editing_custom_relay || matches!(relay_policy, RelayPolicy::Custom(_));
    let _mdns_enabled = settings.enable_lan_discovery;
    let probe_busy = view.server_probe_busy;
    let relay_busy = view.relay_switch_busy;
    let probe_note = view.server_probe_note.clone();
    let candidate_relay = view
        .probed_relay_url
        .as_deref()
        .or(view.account_snapshot.advertised_relay_url.as_deref())
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    let candidate_quic_port = view
        .probed_relay_quic_port
        .or(view.account_snapshot.relay_quic_port);
    let candidate_relay_active = candidate_relay
        .as_deref()
        .is_some_and(|url| relay_policy_matches_url(relay_policy, url));

    let server_card = panel_card(theme)
        .child(section_header(
            theme,
            t("settings.network.server_section_title"),
            Some(SharedString::from(t(
                "settings.network.server_section_desc",
            ))),
        ))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(200.0))
                        .child(Input::new(&view.server_url_input)),
                )
                .child(
                    Button::new("settings-save-server-url")
                        .small()
                        .label(t("settings.network.save_server_url"))
                        .on_click(cx.listener(|view, _, _, cx| {
                            let url = view.server_url_input.read(cx).value().trim().to_owned();
                            if view.commit_ui_prefs_change(|p| p.server_url = url.clone(), cx) {
                                view.account_snapshot.server_url = url;
                                view.show_notice(
                                    NoticeKind::Success,
                                    t("settings.network.server_url_saved"),
                                    cx,
                                );
                            } else if let Some(err) = view.last_settings_error().map(str::to_owned)
                            {
                                view.show_notice(
                                    NoticeKind::Error,
                                    tf("settings.network.save_failed", &[("err", err.as_str())]),
                                    cx,
                                );
                            }
                        })),
                )
                .child(
                    Button::new("settings-test-server")
                        .outline()
                        .small()
                        .disabled(probe_busy)
                        .label(if probe_busy {
                            t("settings.network.test_server_busy")
                        } else {
                            t("settings.network.test_server_button")
                        })
                        .on_click(cx.listener(|view, _, _, cx| {
                            if view.server_probe_busy {
                                return;
                            }
                            let url = view.server_url_input.read(cx).value().trim().to_owned();
                            let url_for_probe = url.clone();
                            let bridge = Arc::clone(&view.bridge);
                            view.server_probe_busy = true;
                            view.server_probe_note = None;
                            cx.notify();
                            cx.spawn(async move |this, cx| {
                                let res =
                                    cx.background_executor()
                                        .spawn(async move {
                                            bridge.test_server_connection(&url_for_probe)
                                        })
                                        .await;
                                let _ = this.update(cx, |view, cx| {
                                    view.server_probe_busy = false;
                                    match res {
                                        Ok(probe) => {
                                            view.probed_relay_url = probe.relay_url.clone();
                                            view.probed_relay_quic_port = probe.relay_quic_port;
                                            let latency = probe.latency_ms.to_string();
                                            let text = match probe.relay_quic_port {
                                                Some(port)
                                                    if !probe
                                                        .relay_status
                                                        .contains(&format!("UDP {port}")) =>
                                                {
                                                    let port_str = port.to_string();
                                                    tf(
                                                        "settings.network.probe_ok_with_udp",
                                                        &[
                                                            ("latency_ms", latency.as_str()),
                                                            (
                                                                "relay_status",
                                                                probe.relay_status.as_str(),
                                                            ),
                                                            ("port", port_str.as_str()),
                                                        ],
                                                    )
                                                }
                                                _ => tf(
                                                    "settings.network.probe_ok",
                                                    &[
                                                        ("latency_ms", latency.as_str()),
                                                        (
                                                            "relay_status",
                                                            probe.relay_status.as_str(),
                                                        ),
                                                    ],
                                                ),
                                            };
                                            view.server_probe_note = Some((true, text));
                                            if view.commit_ui_prefs_change(
                                                |p| p.server_url = url.clone(),
                                                cx,
                                            ) {
                                                view.account_snapshot.server_url = url;
                                            }
                                            cx.notify();
                                        }
                                        Err(err) => {
                                            view.probed_relay_url = None;
                                            view.probed_relay_quic_port = None;
                                            view.server_probe_note = Some((false, err));
                                            cx.notify();
                                        }
                                    }
                                });
                            })
                            .detach();
                        })),
                ),
        )
        .when_some(probe_note, |card, (ok, text)| {
            card.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(if ok { theme.success_text } else { theme.danger })
                    .child(text),
            )
        })
        .when_some(candidate_relay, |card, relay_url| {
            if candidate_relay_active {
                let active_label = match candidate_quic_port {
                    Some(port) => {
                        let port_str = port.to_string();
                        tf(
                            "settings.network.probed_relay_active_with_udp",
                            &[("url", relay_url.as_str()), ("port", port_str.as_str())],
                        )
                    }
                    None => tf(
                        "settings.network.probed_relay_active",
                        &[("url", relay_url.as_str())],
                    ),
                };
                card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(theme.text_xs)
                        .text_color(theme.success_text)
                        .child(status_dot(theme, true))
                        .child(active_label),
                )
            } else {
                let relay_for_click = relay_url.clone();
                let desc = match candidate_quic_port {
                    Some(port) => {
                        let port_str = port.to_string();
                        tf(
                            "settings.network.probed_relay_detected_with_udp",
                            &[("url", relay_url.as_str()), ("port", port_str.as_str())],
                        )
                    }
                    None => tf(
                        "settings.network.probed_relay_detected",
                        &[("url", relay_url.as_str())],
                    ),
                };
                card.child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(theme.accent)
                        .bg(theme.accent_soft)
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(theme.text_xs)
                                .text_color(theme.foreground)
                                .child(desc),
                        )
                        .child(
                            Button::new("settings-switch-probed-relay")
                                .primary()
                                .xsmall()
                                .disabled(relay_busy)
                                .label(if relay_busy {
                                    t("settings.network.switch_probed_relay_busy")
                                } else {
                                    t("settings.network.switch_probed_relay_button")
                                })
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.apply_custom_relay_async(
                                        relay_for_click.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                )
            }
        });

    let is_disabled_selected = !is_custom_relay && matches!(relay_policy, RelayPolicy::Disabled);
    let relay_policy_desc = if is_disabled_selected {
        t("settings.network.relay_policy_desc_disabled")
    } else {
        t("settings.network.relay_policy_desc_default")
    };

    let relay_card =
        relay_card::render_relay_card(view, theme, relay_policy_desc, is_disabled_selected, cx);
    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(server_card)
        .child(relay_card)
        .into_any_element()
}
