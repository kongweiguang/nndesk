//! 设置页「网络」分页实现及复用的设置行与分段按钮构造器（「键盘」分页拆离在 `console/settings_keyboard_tab.rs`）。
//!
//! @author kongweiguang

#[path = "settings_keyboard_tab.rs"]
mod keyboard_tab;

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, SharedString,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::transport::RelayPolicy;

pub(crate) use keyboard_tab::render_keyboard_tab;

use crate::{
    console::{MainConsoleView, NoticeKind, actions::relay_policy_matches_url},
    i18n::{t, tf},
    link_diagnostics_panel::{LinkDiagSectionSpec, render_link_diagnostics_section},
    theme::{
        ThemeTokens,
        ui_surface::{mono_meta_badge, panel_card, section_header, status_dot},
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
    let mdns_enabled = settings.enable_lan_discovery;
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

    let relay_card = panel_card(theme)
        .child(section_header(
            theme,
            t("settings.network.relay_section_title"),
            None,
        ))
        .child(setting_row(
            t("settings.network.relay_policy_title"),
            relay_policy_desc,
            true,
            theme,
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-relay-n0",
                    t("settings.network.relay_n0"),
                    !is_custom_relay && matches!(relay_policy, RelayPolicy::DefaultN0),
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.editing_custom_relay = false;
                        view.commit_settings_change(
                            |draft| draft.relay_policy = RelayPolicy::DefaultN0,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-relay-custom",
                    t("settings.network.relay_custom"),
                    is_custom_relay,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.editing_custom_relay = true;
                        let urls = parse_relay_urls(&view.custom_relay_input.read(cx).value());
                        if urls.is_empty() {
                            view.settings_save_error = None;
                            view.settings_status_note =
                                Some(t("settings.network.custom_relay_prompt").to_owned());
                            cx.notify();
                        } else {
                            view.commit_settings_change(
                                |draft| draft.relay_policy = RelayPolicy::Custom(urls),
                                window,
                                cx,
                            );
                        }
                    }),
                ))
                .child(choice_button(
                    "settings-relay-off",
                    t("settings.network.relay_disabled"),
                    is_disabled_selected,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.editing_custom_relay = false;
                        view.commit_settings_change(
                            |draft| draft.relay_policy = RelayPolicy::Disabled,
                            window,
                            cx,
                        );
                    }),
                ))
                .into_any_element(),
        ))
        .when(is_custom_relay, |card| {
            let current_cap = settings.custom_relay_cap_bitrate_kbps;
            let cap_presets: [(u32, &'static str, &'static str); 9] = [
                (1_000, "settings-relay-cap-1m", "1 Mbps"),
                (2_000, "settings-relay-cap-2m", "2 Mbps"),
                (3_000, "settings-relay-cap-3m", "3 Mbps"),
                (4_000, "settings-relay-cap-4m", "4 Mbps"),
                (8_000, "settings-relay-cap-8m", "8 Mbps"),
                (16_000, "settings-relay-cap-16m", "16 Mbps"),
                (24_000, "settings-relay-cap-24m", "24 Mbps"),
                (32_000, "settings-relay-cap-32m", "32 Mbps"),
                (50_000, "settings-relay-cap-50m", "50 Mbps"),
            ];
            let is_preset = cap_presets.iter().any(|(kbps, _, _)| *kbps == current_cap);
            let mut cap_buttons = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(theme.metrics.gap_sm);
            for (kbps, id, label) in cap_presets {
                cap_buttons = cap_buttons.child(choice_button(
                    id,
                    label,
                    current_cap == kbps,
                    theme,
                    cx.listener(move |view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.custom_relay_cap_bitrate_kbps = kbps,
                            window,
                            cx,
                        );
                    }),
                ));
            }
            card.child(
                div()
                    .pb(px(12.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(200.0))
                            .child(Input::new(&view.custom_relay_input)),
                    )
                    .child(
                        Button::new("settings-apply-custom-relay")
                            .small()
                            .label(t("settings.network.apply_custom_relay"))
                            .on_click(cx.listener(|view, _, window, cx| {
                                let urls =
                                    parse_relay_urls(&view.custom_relay_input.read(cx).value());
                                view.commit_settings_change(
                                    |draft| draft.relay_policy = RelayPolicy::Custom(urls),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .pb(px(12.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(theme.text_sm)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(t("settings.network.relay_cap_title")),
                                    )
                                    .when(!is_preset, |title_row| {
                                        let formatted_cap = format_relay_cap_mbps(current_cap);
                                        title_row.child(mono_meta_badge(
                                            theme,
                                            tf(
                                                "settings.network.relay_cap_current",
                                                &[("value", formatted_cap.as_str())],
                                            ),
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(t("settings.network.relay_cap_desc")),
                            ),
                    )
                    .child(cap_buttons),
            )
        })
        .child(setting_row(
            t("settings.network.mdns_title"),
            t("settings.network.mdns_desc"),
            false,
            theme,
            Switch::new("settings-mdns-switch")
                .checked(mdns_enabled)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    view.commit_settings_change(
                        |draft| draft.enable_lan_discovery = enabled,
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        ))
        .child(
            div()
                .pt(px(10.0))
                .border_t_1()
                .border_color(theme.border)
                .child(render_link_diagnostics_section(
                    LinkDiagSectionSpec {
                        id_prefix: "settings-net",
                        expanded: view.link_diag.expanded,
                        compact: false,
                        model: view.build_console_link_diag_model(),
                        on_toggle: cx.listener(|view, _, _, cx| {
                            view.toggle_console_link_diag(cx);
                        }),
                        on_run_probe: cx.listener(|view, _, _, cx| {
                            view.trigger_console_link_diag(cx);
                        }),
                        on_copy_rules: cx.listener(|view, _, _, cx| {
                            view.copy_console_proxy_rules(cx);
                        }),
                        on_copy_ai_prompt: cx.listener(|view, _, _, cx| {
                            view.copy_console_ai_prompt(cx);
                        }),
                    },
                    theme,
                )),
        );

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(server_card)
        .child(relay_card)
        .into_any_element()
}

/// 设置行右侧状态指示器的语义级别（圆点传递语义色，文字保持高对比度可读）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SettingStatusTone {
    Success,
    Warning,
    Muted,
}

/// 计算设置行状态指示点与标签前景色：
/// `Success` / `Warning` 均使用 `theme.foreground` 保障浅/深双主题满足 WCAG AA（>= 4.5:1），
/// 靠语义圆点色传达状态；`Muted` 使用 `theme.muted`。
pub(crate) const fn setting_status_colors(
    tone: SettingStatusTone,
    theme: ThemeTokens,
) -> (Hsla, Hsla) {
    match tone {
        SettingStatusTone::Success => (theme.success, theme.foreground),
        SettingStatusTone::Warning => (theme.warning, theme.foreground),
        SettingStatusTone::Muted => (theme.muted, theme.muted),
    }
}

/// 渲染设置行右侧共享的「语义圆点 + 状态标签」轻量指示器，统一服务行与硬件编解码行并消除对比度缺陷。
pub(crate) fn setting_status_indicator(
    label: &'static str,
    tone: SettingStatusTone,
    theme: ThemeTokens,
) -> AnyElement {
    let (dot_color, text_color) = setting_status_colors(tone, theme);
    let dot_size = theme.metrics.gap_sm;
    div()
        .flex()
        .items_center()
        .gap(theme.metrics.gap_sm)
        .text_size(theme.text_xs)
        .text_color(text_color)
        .child(div().w(dot_size).h(dot_size).rounded_full().bg(dot_color))
        .child(label)
        .into_any_element()
}

/// 渲染设置项双列行，支持传入自定义富文本或带状态图标的副标题元素。
pub(crate) fn setting_row_with_desc(
    title: impl Into<SharedString>,
    desc: AnyElement,
    show_divider: bool,
    theme: ThemeTokens,
    control: AnyElement,
) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x(px(16.0))
        .gap_y(px(8.0))
        .pb(if show_divider { px(12.0) } else { px(0.0) })
        .when(show_divider, |row| {
            row.border_b_1().border_color(theme.border)
        })
        .child(
            div()
                .flex()
                .flex_1()
                .flex_col()
                .gap(px(2.0))
                .min_w(px(200.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .child(desc),
        )
        .child(div().flex_shrink_0().max_w_full().child(control))
        .into_any_element()
}

/// 渲染标准设置项双列行（左侧主副标题 + 右侧控件）。
pub(crate) fn setting_row(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    border_bottom: bool,
    theme: ThemeTokens,
    control: AnyElement,
) -> AnyElement {
    let desc = div()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(description.into())
        .into_any_element();
    setting_row_with_desc(title, desc, border_bottom, theme, control)
}

/// 渲染支持禁用态的分段选择胶囊按钮，遵循桌面端默认指针、按压反馈与令牌高度。
pub(crate) fn choice_button_with_disabled(
    id: impl Into<SharedString>,
    label: &'static str,
    selected: bool,
    disabled: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id.into())
        .h(theme.metrics.control_height_sm)
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(if selected { theme.accent } else { theme.border })
        .bg(if selected {
            theme.accent_soft
        } else {
            theme.background
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(theme.text_xs)
        .font_weight(if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if selected {
            theme.accent
        } else {
            theme.foreground
        })
        .when(disabled, |el| el.opacity(0.48))
        .when(!disabled, |el| {
            el.hover(move |style| {
                if selected {
                    style
                } else {
                    style.bg(theme.hover)
                }
            })
            .active(move |style| style.bg(theme.selected))
            .on_click(on_click)
        })
        .child(label)
        .into_any_element()
}

/// 渲染设置页分段选择胶囊按钮，选中态采用清晰 `accent` 描边与 `accent_soft` 填充。
pub(crate) fn choice_button(
    id: impl Into<SharedString>,
    label: &'static str,
    active: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    choice_button_with_disabled(id, label, active, false, theme, on_click)
}

/// 将逗号或换行分隔的自定义私有中继 URL 文本清洗为非空地址列表。
fn parse_relay_urls(raw: &str) -> Vec<String> {
    raw.split([',', '\n', ';'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 将非预设的自建中继码率上限格式化为简洁可读的 Mbps 文本，保留 TOML 手工整数配置的可视反馈。
fn format_relay_cap_mbps(kbps: u32) -> String {
    if kbps.is_multiple_of(1_000) {
        format!("{} Mbps", kbps / 1_000)
    } else {
        format!("{:.1} Mbps", kbps as f64 / 1_000.0)
    }
}
