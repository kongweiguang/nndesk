//! 侧栏「更多」只读设备信息页的头卡与平台徽标子模块：
//! 负责大小号平台徽标、三态在线胶囊、统一只读复制按钮修饰与融合只读提示带的身份头卡。
//!
//! 拆离自 `device_info_view.rs` 以保持单文件 `<500` 行高内聚，并与 `device_hero.rs` /
//! `device_hero_preview.rs` 的 `#[path]` 组织约定保持一致。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Div, FontWeight, Hsla,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{DeviceInfoItem, DeviceOs};

use crate::{
    console::{
        MainConsoleView,
        device_info_model::{
            display_device_name, format_device_info_summary, format_last_seen, kind_label,
            normalize_platform, platform_label, role_label, status_label,
        },
    },
    i18n::t,
    theme::{
        ThemeTokens,
        ui_surface::{os_badge, selectable_text, soft_tag},
    },
};

/// 渲染与设备指挥卡一致的 `20px` 几何平台徽标，供侧栏「更多」分组复用。
pub(crate) fn platform_badge(theme: ThemeTokens, platform: &str, online: Option<bool>) -> Div {
    let canonical = normalize_platform(platform);
    match canonical {
        "windows" => os_badge(theme, DeviceOs::Windows, online == Some(true)),
        "macos" => os_badge(theme, DeviceOs::MacOs, online == Some(true)),
        "linux" => os_badge(theme, DeviceOs::Linux, online == Some(true)),
        _ => {
            let bg = if online != Some(true) {
                theme.os_offline
            } else {
                match canonical {
                    "android" => theme.os_linux,
                    "ios" => theme.os_macos,
                    _ => theme.muted,
                }
            };
            let fg = theme.primary_foreground;
            let (icon, size) = match canonical {
                "android" => (IconName::Smartphone, 12.0),
                "ios" => (IconName::Apple, 12.5),
                _ => (IconName::Monitor, 11.5),
            };
            div()
                .w(px(20.0))
                .h(px(20.0))
                .flex_shrink_0()
                .rounded(px(5.0))
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon).size(px(size)).text_color(fg))
        }
    }
}

/// 渲染与 `device_hero_preview` 指挥卡同尺度的 `44×44` 大号几何平台徽标，提升头卡识别度。
pub(super) fn platform_badge_lg(
    theme: ThemeTokens,
    platform: &str,
    online: Option<bool>,
) -> AnyElement {
    let canonical = normalize_platform(platform);
    let bg = if online != Some(true) {
        theme.os_offline
    } else {
        match canonical {
            "windows" => theme.os_windows,
            "macos" | "ios" => theme.os_macos,
            "linux" | "android" => theme.os_linux,
            _ => theme.muted,
        }
    };
    let fg = theme.primary_foreground;
    let glyph: AnyElement = match canonical {
        "windows" => {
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
        "macos" => div()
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
        "linux" => Icon::new(IconName::SquareTerminal)
            .size(px(22.0))
            .text_color(fg)
            .into_any_element(),
        "android" => Icon::new(IconName::Smartphone)
            .size(px(22.0))
            .text_color(fg)
            .into_any_element(),
        "ios" => Icon::new(IconName::Apple)
            .size(px(23.0))
            .text_color(fg)
            .into_any_element(),
        _ => Icon::new(IconName::Monitor)
            .size(px(21.0))
            .text_color(fg)
            .into_any_element(),
    };
    div()
        .w(px(44.0))
        .h(px(44.0))
        .flex_shrink_0()
        .rounded(px(10.0))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .child(glyph)
        .into_any_element()
}

/// 返回三态在线状态对应的圆点语义色，供头卡胶囊与详情行复用。
pub(super) fn status_dot_color(theme: ThemeTokens, online: Option<bool>) -> Hsla {
    match online {
        Some(true) => theme.success_dot,
        Some(false) => theme.os_offline,
        None => theme.subtle,
    }
}

/// 渲染三态在线状态胶囊；在线态使用 `theme.success_text` 以确保浅深色主题均满足对比度要求。
fn status_pill(theme: ThemeTokens, online: Option<bool>) -> AnyElement {
    let (bg, border, fg) = match online {
        Some(true) => (
            theme
                .success
                .opacity(if theme.is_dark() { 0.16 } else { 0.10 }),
            theme
                .success
                .opacity(if theme.is_dark() { 0.34 } else { 0.24 }),
            theme.success_text,
        ),
        Some(false) => (theme.surface_subtle, theme.border, theme.muted),
        None => (theme.surface_subtle, theme.border, theme.subtle),
    };
    div()
        .px(px(9.0))
        .py(px(3.0))
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .flex()
        .items_center()
        .gap(px(5.0))
        .flex_shrink_0()
        .child(
            div()
                .w(px(6.0))
                .h(px(6.0))
                .rounded_full()
                .bg(status_dot_color(theme, online)),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(status_label(online)),
        )
        .into_any_element()
}

/// 统一修饰只读复制按钮的图标、语义反馈色、文案与提示，保持调用点 ID 明文可见以守护只读契约。
pub(in crate::console) fn style_copy_button(
    btn: Button,
    theme: ThemeTokens,
    copied: bool,
    idle_label: Option<&'static str>,
    tooltip: Option<&'static str>,
    small: bool,
) -> Button {
    let btn = btn
        .ghost()
        .icon(if copied {
            IconName::Check
        } else {
            IconName::Copy
        })
        .when(copied, |b| b.text_color(theme.success_text));
    let btn = if small { btn.small() } else { btn.xsmall() };
    let btn = match idle_label {
        Some(label) => btn.label(if copied {
            t("console.device_info.copied")
        } else {
            label
        }),
        None => btn,
    };
    match tooltip {
        Some(tip) => btn.tooltip(tip),
        None => btn,
    }
}

/// 构造头卡精炼副标题：角色标签已等同设备类型时仅保留平台与次要上下文，避免文案重复。
fn header_subtitle(item: &DeviceInfoItem) -> String {
    let mut parts = vec![platform_label(&item.platform).to_string()];
    if role_label(item) != kind_label(item.kind) {
        parts.push(kind_label(item.kind).to_string());
    } else if let Some(mode) = item
        .service_mode_summary
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        parts.push(mode.to_string());
    } else if let Some(ts) = item.last_seen_at {
        parts.push(format_last_seen(ts));
    }
    parts.join(" · ")
}

/// 渲染统一身份头卡：将平台徽标、可选中名称、状态胶囊、一键复制摘要与底部只读提示带收敛为单卡。
pub(super) fn render_header_card(
    view: &MainConsoleView,
    item: &DeviceInfoItem,
    theme: ThemeTokens,
    next_order: &mut impl FnMut() -> u64,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let ep = item.endpoint_id.as_str();
    let summary_text = format_device_info_summary(item);
    let summary_copied = view.device_info_ui.is_copied("summary");
    let copy_btn = style_copy_button(
        Button::new("device-info-copy-summary"),
        theme,
        summary_copied,
        Some(t("console.device_info.copy_summary")),
        None,
        true,
    )
    .on_click(cx.listener(move |view, _, _, cx| {
        view.copy_device_info_text(
            "summary".into(),
            &summary_text,
            t("console.device_info.copied_summary"),
            cx,
        );
    }));

    div()
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.surface)
        .shadow_sm()
        .flex()
        .flex_col()
        .min_w_0()
        .child(
            div()
                .px(px(20.0))
                .py(px(18.0))
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(14.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(220.0))
                        .flex()
                        .items_center()
                        .gap(px(14.0))
                        .child(platform_badge_lg(theme, &item.platform, item.online))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(8.0))
                                        .min_w_0()
                                        .child(
                                            selectable_text(
                                                format!("device-info-{ep}-val-name"),
                                                display_device_name(item),
                                                theme,
                                                false,
                                                next_order(),
                                            )
                                            .text_size(theme.text_title)
                                            .font_weight(FontWeight::SEMIBOLD),
                                        )
                                        .child(soft_tag(theme, role_label(item))),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .child(header_subtitle(item)),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(status_pill(theme, item.online))
                        .child(copy_btn),
                ),
        )
        .child(
            div()
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.surface_subtle)
                .px(px(20.0))
                .py(px(9.0))
                .rounded_b(px(9.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(
                    Icon::new(IconName::Info)
                        .size(px(13.5))
                        .text_color(theme.muted),
                )
                .child(t("console.device_info.read_only_notice")),
        )
        .into_any_element()
}
