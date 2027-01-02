//! 设置页「网络」分页中继策略卡片与地址解析辅助（自 `settings_tabs/mod.rs` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::FontWeight;

use gpui_kit::{
    AnyElement, Context,
    component::{Sizable as _, button::Button, input::Input, switch::Switch},
    div,
    prelude::*,
    px,
};
use nndesk_session_core::ports::transport::RelayPolicy;

use super::widgets::{choice_button, setting_row};
use crate::{
    console::MainConsoleView,
    i18n::{t, tf},
    link_diagnostics_panel::{LinkDiagSectionSpec, render_link_diagnostics_section},
    theme::{
        ThemeTokens,
        ui_surface::{mono_meta_badge, panel_card, section_header},
    },
};

/// 渲染「网络」分页中继策略、自定义中继 URL、码率上限预设与 mDNS 发现卡片。
pub(super) fn render_relay_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    relay_policy_desc: &'static str,
    is_disabled_selected: bool,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let relay_policy = &settings.relay_policy;
    let is_custom_relay =
        view.editing_custom_relay || matches!(relay_policy, RelayPolicy::Custom(_));
    let mdns_enabled = settings.enable_lan_discovery;
    let _relay_busy = view.relay_switch_busy;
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

    relay_card.into_any_element()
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
