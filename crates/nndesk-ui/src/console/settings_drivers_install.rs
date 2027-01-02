//! 驱动安装/修复按钮区与错误提示条（自 `settings_drivers_view.rs` 拆离）。
//!
//! @author kongweiguang

//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::{
        DriverReadiness, VirtualAudioDriverSummary,
        VirtualDisplayDriverSummary,
    },
    console::{
        MainConsoleView,
        settings_drivers::{
            AudioDriverAction, DisplayDriverAction, non_empty_url,
        },
        settings_drivers_actions::{
            trigger_enable_steam_virtual_audio, trigger_install_virtual_display_driver,
            trigger_open_driver_url,
        },
        settings_tabs::setting_row,
    },
    i18n::t,
    theme::ThemeTokens,
};

/// 渲染驱动卡片底部统一对齐的「安装与获取」动作行。
pub(super) fn render_install_action_row(
    title: &'static str,
    description: &'static str,
    controls: AnyElement,
    theme: ThemeTokens,
) -> AnyElement {
    setting_row(title, description, false, theme, controls)
}

/// 渲染虚拟显示器驱动的安装、修复与官方下载动作组（始终保持获取出口可达，仅未就绪主动作使用 `primary`）。
pub(super) fn render_display_install_actions(
    summary: &VirtualDisplayDriverSummary,
    action: DisplayDriverAction,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    if let DisplayDriverAction::Busy(label) = action {
        return Button::new("settings-driver-display-busy")
            .small()
            .disabled(true)
            .icon(IconName::RefreshCw)
            .label(label)
            .into_any_element();
    }

    let mut group = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(8.0));
    if summary.can_install_bundled {
        let is_repair =
            summary.readiness == DriverReadiness::ActionAvailable || summary.managed_vdd_installed;
        let label = match summary.readiness {
            DriverReadiness::NeedsInstall => t("settings.drivers.display_btn_install_bundled"),
            DriverReadiness::ActionAvailable => t("settings.drivers.display_btn_repair_bundled"),
            DriverReadiness::Ready if summary.managed_vdd_installed => {
                t("settings.drivers.display_btn_reinstall")
            }
            DriverReadiness::Ready => t("settings.drivers.display_btn_install_mttvdd"),
            DriverReadiness::Unsupported => "",
        };
        let icon = if is_repair {
            IconName::Wrench
        } else {
            IconName::Download
        };
        let mut btn = Button::new(if is_repair {
            "settings-driver-display-repair"
        } else {
            "settings-driver-display-install"
        })
        .small()
        .icon(icon)
        .label(label)
        .on_click(cx.listener(move |view, _, window, cx| {
            trigger_install_virtual_display_driver(view, is_repair, window, cx);
        }));
        if summary.readiness != DriverReadiness::Ready {
            btn = btn.primary();
        }
        group = group.child(btn);
    }

    if let Some(url) = non_empty_url(summary.download_url.as_deref()) {
        let url_owned = url.to_owned();
        let emphasize = summary.readiness != DriverReadiness::Ready && !summary.can_install_bundled;
        let mut btn = Button::new("settings-driver-display-download")
            .small()
            .icon(IconName::SquareArrowOutUpRight)
            .label(if emphasize {
                t("settings.drivers.display_btn_get_mttvdd")
            } else {
                t("settings.drivers.display_btn_get_official")
            })
            .on_click(cx.listener(move |view, _, _, cx| {
                trigger_open_driver_url(
                    view,
                    url_owned.clone(),
                    t("settings.drivers.display_opened_page_notice"),
                    cx,
                );
            }));
        if !emphasize {
            btn = btn.ghost();
        }
        group = group.child(btn);
    }

    group.into_any_element()
}

/// 渲染虚拟麦克风驱动的 Steam 启用与 VB-Cable 官方获取动作组（已复用第三方声卡时仍允许随时启用/下载）。
pub(super) fn render_audio_install_actions(
    summary: &VirtualAudioDriverSummary,
    action: AudioDriverAction,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    if let AudioDriverAction::Busy(label) = action {
        return Button::new("settings-driver-audio-busy")
            .small()
            .disabled(true)
            .icon(IconName::RefreshCw)
            .label(label)
            .into_any_element();
    }

    let mut group = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(8.0));
    if summary.can_enable_steam_audio {
        let mut btn = Button::new("settings-driver-audio-steam")
            .small()
            .icon(IconName::Volume2)
            .label(t("settings.drivers.audio_btn_enable_steam"))
            .on_click(cx.listener(|view, _, window, cx| {
                trigger_enable_steam_virtual_audio(view, window, cx);
            }));
        if summary.readiness != DriverReadiness::Ready {
            btn = btn.primary();
        }
        group = group.child(btn);
    }

    if let Some(url) = non_empty_url(summary.vb_cable_url.as_deref()) {
        let url_owned = url.to_owned();
        let emphasize =
            summary.readiness != DriverReadiness::Ready && !summary.can_enable_steam_audio;
        let mut btn = Button::new("settings-driver-audio-vbcable")
            .small()
            .icon(IconName::SquareArrowOutUpRight)
            .label(t("settings.drivers.audio_btn_get_vbcable"))
            .on_click(cx.listener(move |view, _, _, cx| {
                trigger_open_driver_url(
                    view,
                    url_owned.clone(),
                    t("settings.drivers.audio_opened_page_notice"),
                    cx,
                );
            }));
        if !emphasize {
            btn = btn.ghost();
        }
        group = group.child(btn);
    }

    group.into_any_element()
}

/// 渲染低调语义错误提示条，仅使用 `ThemeTokens::danger` 语义色反馈最近一次驱动维护失败原因。
pub(super) fn render_driver_error_bar(error_text: String, theme: ThemeTokens) -> AnyElement {
    div()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.danger)
        .bg(theme.background)
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.danger)
                .child(Icon::new(IconName::CircleAlert).size(px(14.0))),
        )
        .child(
            div()
                .min_w_0()
                .text_size(theme.text_xs)
                .text_color(theme.danger)
                .child(error_text),
        )
        .into_any_element()
}
