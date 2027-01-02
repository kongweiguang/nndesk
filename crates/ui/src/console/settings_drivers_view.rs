//! 设置页独立「驱动」分页的纯视图渲染子模块：两张扁平同级面板卡（虚拟显示器驱动 + 虚拟麦克风驱动），
//! 承载原生 `Select` 下拉选择、状态摘要与安装/官方获取动作组。
//!
//! 拆离自 `settings_drivers.rs` 以保持单文件 `<500` 行且与纯状态决策逻辑解耦。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        select::Select,
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::{DriverReadiness, PeripheralDriverSnapshot},
    console::{
        MainConsoleView,
        settings_drivers::{
            AudioDriverAction, DisplayDriverAction, DriverBusyState, format_virtual_audio_status,
            format_virtual_display_status, resolve_audio_driver_action,
            resolve_display_driver_action,
        },
        settings_drivers_actions::trigger_refresh_peripheral_drivers,
        settings_tabs::setting_row,
    },
    i18n::{t, tf},
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, status_dot},
    },
};

/// 渲染独立「驱动」分页：两张扁平同级面板卡（虚拟显示器驱动 + 虚拟麦克风驱动），
/// 每张卡片均包含状态摘要、原生 `Select` 下拉选择与安装/官方获取出口。
pub(crate) fn render_drivers_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let snapshot = &view.peripheral_drivers;
    let local_busy = view.peripheral_driver_busy.as_ref();
    let refresh_busy = local_busy.is_some();
    let last_error = snapshot
        .last_error
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);

    let display_card = render_display_driver_card(view, snapshot, local_busy, theme, cx);
    let audio_card = render_audio_driver_card(view, snapshot, local_busy, theme, cx);
    let top_toolbar = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex_1()
                .min_w(px(200.0))
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(t("settings.drivers.toolbar_hint")),
        )
        .child(
            Button::new("settings-driver-refresh-all")
                .ghost()
                .xsmall()
                .disabled(refresh_busy)
                .icon(IconName::RefreshCw)
                .label(if refresh_busy {
                    t("settings.drivers.refresh_busy")
                } else {
                    t("settings.drivers.refresh_button")
                })
                .on_click(cx.listener(|view, _, window, cx| {
                    trigger_refresh_peripheral_drivers(view, window, cx);
                })),
        );

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(top_toolbar)
        .child(display_card)
        .child(audio_card)
        .when_some(last_error, |col, err| {
            col.child(super::settings_drivers_install::render_driver_error_bar(
                err, theme,
            ))
        })
        .into_any_element()
}

/// 渲染「虚拟显示器驱动」卡片：标题与健康状态、首选驱动下拉框、以及内置安装/修复与官方下载入口。
fn render_display_driver_card(
    view: &MainConsoleView,
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let display = &snapshot.virtual_display;
    let ready_count = display
        .available_drivers
        .iter()
        .filter(|item| item.ready)
        .count();
    let display_status = format_virtual_display_status(display);
    let display_action = resolve_display_driver_action(snapshot, local_busy);
    let is_unsupported = display.readiness == DriverReadiness::Unsupported;
    let select_disabled = is_unsupported
        || ready_count == 0
        || matches!(display_action, DisplayDriverAction::Busy(_));
    let placeholder = match display.readiness {
        DriverReadiness::Unsupported => t("settings.drivers.placeholder_unsupported"),
        DriverReadiness::ActionAvailable => t("settings.drivers.display_placeholder_restricted"),
        _ => t("settings.drivers.display_placeholder_missing"),
    };

    let header_status = match display.readiness {
        DriverReadiness::Ready => (
            true,
            if ready_count > 1 {
                let count = ready_count.to_string();
                tf(
                    "settings.drivers.badge_ready_count",
                    &[("count", count.as_str())],
                )
            } else {
                t("settings.drivers.status_ready").to_owned()
            },
        ),
        DriverReadiness::ActionAvailable => {
            (false, t("settings.drivers.badge_restricted").to_owned())
        }
        DriverReadiness::NeedsInstall => {
            (false, t("settings.drivers.badge_not_installed").to_owned())
        }
        DriverReadiness::Unsupported => (false, t("settings.drivers.badge_unsupported").to_owned()),
    };

    let select_control = div()
        .w(px(240.0))
        .max_w_full()
        .child(
            Select::new(&view.display_driver_select)
                .id("settings-driver-display-select")
                .small()
                .disabled(select_disabled)
                .placeholder(placeholder)
                .accessibility_label(t("settings.drivers.display_select_a11y")),
        )
        .into_any_element();

    let mut card = panel_card(theme)
        .child(render_card_title_with_status(
            t("settings.drivers.display_card_title"),
            header_status.0,
            header_status.1,
            theme,
        ))
        .child(setting_row(
            t("settings.drivers.display_preferred_title"),
            display_status,
            !is_unsupported,
            theme,
            select_control,
        ));

    if !is_unsupported {
        let keep_switch = Switch::new("settings-keep-virtual-displays-on-disconnect")
            .checked(view.ui_prefs.keep_virtual_displays_on_disconnect)
            .on_click(cx.listener(|view, checked: &bool, _window, cx| {
                let enabled = *checked;
                view.commit_ui_prefs_change(
                    |p| p.keep_virtual_displays_on_disconnect = enabled,
                    cx,
                );
            }))
            .into_any_element();
        let install_hint = if display.managed_vdd_installed {
            t("settings.drivers.display_install_hint_managed")
        } else {
            t("settings.drivers.display_install_hint_default")
        };
        card = card
            .child(setting_row(
                t("settings.drivers.keep_displays_title"),
                t("settings.drivers.keep_displays_desc"),
                true,
                theme,
                keep_switch,
            ))
            .child(super::settings_drivers_install::render_install_action_row(
                t("settings.drivers.install_and_get_title"),
                install_hint,
                super::settings_drivers_install::render_display_install_actions(
                    display,
                    display_action,
                    cx,
                ),
                theme,
            ));
    }

    card.into_any_element()
}

/// 渲染「虚拟麦克风驱动」卡片：标题与健康状态、首选成对虚拟声卡下拉框、以及 Steam 一键启用与 VB-Cable 获取入口。
fn render_audio_driver_card(
    view: &MainConsoleView,
    snapshot: &PeripheralDriverSnapshot,
    local_busy: Option<&DriverBusyState>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let audio = &snapshot.virtual_audio;
    let ready_count = audio
        .available_drivers
        .iter()
        .filter(|item| item.ready)
        .count();
    let audio_status = format_virtual_audio_status(audio);
    let audio_action = resolve_audio_driver_action(snapshot, local_busy);
    let is_unsupported = audio.readiness == DriverReadiness::Unsupported;
    let select_disabled =
        is_unsupported || ready_count == 0 || matches!(audio_action, AudioDriverAction::Busy(_));
    let placeholder = match audio.readiness {
        DriverReadiness::Unsupported => t("settings.drivers.placeholder_unsupported"),
        DriverReadiness::ActionAvailable => t("settings.drivers.audio_placeholder_steam"),
        _ => t("settings.drivers.audio_placeholder_missing"),
    };

    let header_status = match audio.readiness {
        DriverReadiness::Ready => (
            true,
            if ready_count > 1 {
                let count = ready_count.to_string();
                tf(
                    "settings.drivers.badge_ready_count",
                    &[("count", count.as_str())],
                )
            } else {
                t("settings.drivers.status_ready").to_owned()
            },
        ),
        DriverReadiness::ActionAvailable => (
            false,
            t("settings.drivers.badge_steam_available").to_owned(),
        ),
        DriverReadiness::NeedsInstall => {
            (false, t("settings.drivers.badge_not_configured").to_owned())
        }
        DriverReadiness::Unsupported => (false, t("settings.drivers.badge_unsupported").to_owned()),
    };

    let select_control = div()
        .w(px(240.0))
        .max_w_full()
        .child(
            Select::new(&view.audio_driver_select)
                .id("settings-driver-audio-select")
                .small()
                .disabled(select_disabled)
                .placeholder(placeholder)
                .accessibility_label(t("settings.drivers.audio_select_a11y")),
        )
        .into_any_element();

    let mut card = panel_card(theme)
        .child(render_card_title_with_status(
            t("settings.drivers.audio_card_title"),
            header_status.0,
            header_status.1,
            theme,
        ))
        .child(setting_row(
            t("settings.drivers.audio_preferred_title"),
            audio_status,
            !is_unsupported,
            theme,
            select_control,
        ));

    if !is_unsupported {
        card = card.child(super::settings_drivers_install::render_install_action_row(
            t("settings.drivers.install_and_get_title"),
            t("settings.drivers.audio_install_hint"),
            super::settings_drivers_install::render_audio_install_actions(audio, audio_action, cx),
            theme,
        ));
    }

    card.into_any_element()
}

/// 渲染卡片标题及右侧语义状态圆点与短标签（避免仅凭颜色传达状态）。
fn render_card_title_with_status(
    title: &'static str,
    ready: bool,
    status_text: String,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(10.0))
        .min_w_0()
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(theme.text_xs)
                .text_color(if ready {
                    theme.success_text
                } else {
                    theme.muted
                })
                .child(status_dot(theme, ready))
                .child(status_text),
        )
        .into_any_element()
}
