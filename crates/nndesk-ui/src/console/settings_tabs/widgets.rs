//! 设置页复用的设置行、状态指示器与分段选择胶囊组件。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, FontWeight, Hsla, SharedString, div, prelude::*, px,
};

use crate::theme::ThemeTokens;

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

