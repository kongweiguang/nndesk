//! 设备详情页顶部「设备指挥卡」（Device Command Header Card）与大号 `44×44` 原创几何系统图标。
//!
//! 严格遵循 Apple HIG 原生极简美学：干净表面 + `1px` 细描边 + 清晰的身份/状态信息 + 分层主次 CTA
//! （在线：`连接桌面` + `观看模式`；已连接：`显示远控窗口` + 柔和危险描边 `断开连接`；离线：`局域网唤醒` 或 `设备离线`），
//! 彻底告别花哨深蓝光环背景与装饰噪点。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, assets::IconName, component::Icon, div, prelude::*, px,
};
use nndesk_proto::{Device, DeviceOs, StreamProfile};

use crate::{
    console::{
        MainConsoleView,
        device_grid::{device_codec_badge, device_path_badge},
        device_hero::render_command_status_pill,
    },
    theme::ThemeTokens,
};

/// 渲染顶部设备指挥卡：左侧 `44×44` 系统图标与精炼技术摘要，右侧清晰分层操作 CTA 与 `⋮` 菜单，
/// 已建立远控时于卡片底部内嵌一条极克制的活跃会话提示带。
pub(super) fn render_device_command_card(
    view: &MainConsoleView,
    device: &Device,
    online: bool,
    active_sessions: usize,
    default_profile: StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let device_name = device.name.clone();
    let menu_device_name = device_name.clone();
    let connected = active_sessions > 0;
    let is_explicit_local = view.bridge.is_explicit_local_device(&device.id);
    let has_saved_password = view.bridge.has_saved_peer_password(&device.id);
    let has_wol = device.wol.is_some();
    let wake_busy = view.wake_busy == Some(device_id);
    let launching = view.session_launching_for == Some(device_id);
    let summary_line =
        format_device_command_summary(device, online, active_sessions, is_explicit_local);

    let cta_cluster = crate::console::device_hero_cta::render_command_cta_cluster(
        crate::console::device_hero_cta::CommandCtaSpec {
            device_id,
            device_name: menu_device_name,
            online,
            connected,
            is_explicit_local,
            has_saved_password,
            active_sessions,
            has_wol,
            wake_busy,
            launching,
            menu_open: view.device_menu_open,
            default_profile,
        },
        theme,
        cx,
    );

    div()
        .id("device-command-header-card")
        .relative()
        .flex_shrink_0()
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(if connected {
            theme.accent.opacity(0.42)
        } else {
            theme.border_strong
        })
        .bg(theme.surface)
        .shadow_sm()
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(20.0))
                .py(px(18.0))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(16.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(220.0))
                        .flex()
                        .items_center()
                        .gap(px(14.0))
                        .child(render_os_badge_lg(theme, device.os, online || connected))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.0))
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(theme.text_title)
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .truncate()
                                                .child(device_name),
                                        )
                                        .child(render_command_status_pill(
                                            theme,
                                            if online || connected {
                                                crate::theme::StatusTone::Success
                                            } else if is_explicit_local {
                                                crate::theme::StatusTone::Accent
                                            } else {
                                                crate::theme::StatusTone::Neutral
                                            },
                                            if online || connected {
                                                crate::i18n::t("console.device_hero.status_online")
                                            } else if is_explicit_local {
                                                crate::i18n::t(
                                                    "console.device_hero.status_direct_connect",
                                                )
                                            } else {
                                                crate::i18n::t("console.device_hero.status_offline")
                                            },
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(if connected {
                                            theme.accent
                                        } else {
                                            theme.muted
                                        })
                                        .truncate()
                                        .child(summary_line),
                                ),
                        ),
                )
                .child(cta_cluster),
        )
        .when(connected, |card| {
            let status_text = if active_sessions > 1 {
                crate::i18n::tf(
                    "console.device_hero.controlling_multi",
                    &[("count", &active_sessions.to_string())],
                )
            } else {
                crate::i18n::t("console.device_hero.controlling_single").to_owned()
            };
            card.child(
                div()
                    .id("device-command-connected-strip")
                    .w_full()
                    .px(px(20.0))
                    .py(px(9.0))
                    .rounded_b(px(9.0))
                    .border_t_1()
                    .border_color(theme.border)
                    .bg(theme.accent_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .text_size(theme.text_xs)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.accent)
                            .child(Icon::new(IconName::MonitorPlay).size(px(14.0)))
                            .child(status_text),
                    )
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(crate::i18n::t("console.device_hero.e2ee_established")),
                    ),
            )
        })
        .into_any_element()
}

/// 生成设备指挥卡第二行精炼技术摘要：优先突出活跃远控、其次展示系统与链路/编码参数，
/// 并明确区分「本地保存跨网可直连设备（未在局域网发现）」与「同账号心跳确认离线」。
fn format_device_command_summary(
    device: &Device,
    online: bool,
    active_sessions: usize,
    is_explicit_local: bool,
) -> String {
    let os_label = match device.os {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Remote Host",
    };
    if active_sessions > 0 {
        return crate::i18n::tf(
            "console.device_hero.summary_controlling",
            &[
                ("count", &active_sessions.to_string()),
                ("os", os_label),
                ("codec", &device_codec_badge(device)),
            ],
        );
    }
    if online {
        return format!(
            "{os_label} · {} · {}",
            device_path_badge(device),
            device_codec_badge(device)
        );
    }
    if is_explicit_local {
        return crate::i18n::tf(
            "console.device_hero.summary_direct_connect",
            &[("os", os_label)],
        );
    }
    if device.wol.is_some() {
        crate::i18n::tf(
            "console.device_hero.summary_offline_wol",
            &[("os", os_label), ("path", &device_path_badge(device))],
        )
    } else {
        crate::i18n::tf("console.device_hero.summary_offline", &[("os", os_label)])
    }
}

/// 渲染 `44×44` 圆角承载的大号原创几何系统图标（Windows 四宫格 / macOS 极简显示器 / Linux 终端）。
fn render_os_badge_lg(theme: ThemeTokens, os: DeviceOs, online: bool) -> AnyElement {
    let bg = if !online {
        theme.os_offline
    } else {
        match os {
            DeviceOs::Windows => theme.os_windows,
            DeviceOs::MacOs => theme.os_macos,
            DeviceOs::Linux => theme.os_linux,
            DeviceOs::Unknown => theme.muted,
        }
    };
    let fg = theme.primary_foreground;
    let glyph: AnyElement = match os {
        DeviceOs::Windows => {
            let pane = || div().w(px(9.0)).h(px(9.0)).rounded(px(2.0)).bg(fg);
            div()
                .flex()
                .flex_col()
                .gap(px(2.5))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(2.5))
                        .child(pane())
                        .child(pane()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(2.5))
                        .child(pane())
                        .child(pane()),
                )
                .into_any_element()
        }
        DeviceOs::MacOs => div()
            .flex()
            .flex_col()
            .items_center()
            .child(
                div()
                    .w(px(23.0))
                    .h(px(16.0))
                    .rounded(px(3.0))
                    .border(px(2.0))
                    .border_color(fg),
            )
            .child(div().w(px(3.5)).h(px(3.0)).bg(fg))
            .child(div().w(px(12.0)).h(px(2.0)).rounded_full().bg(fg))
            .into_any_element(),
        DeviceOs::Linux => Icon::new(IconName::SquareTerminal)
            .size(px(22.0))
            .text_color(fg)
            .into_any_element(),
        DeviceOs::Unknown => Icon::new(IconName::Monitor)
            .size(px(21.0))
            .text_color(fg)
            .into_any_element(),
    };

    div()
        .w(px(44.0))
        .h(px(44.0))
        .flex_shrink_0()
        .rounded(px(11.0))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .child(glyph)
        .into_any_element()
}
