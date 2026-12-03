//! 悬浮菜单、右键菜单与二级级联子菜单的统一表面与条目样式封装。
//!
//! 严格对齐 `design.md` §2.2 与原型几何：主菜单宽 `248px`、子菜单宽 `236px`、单行高 `34px`，
//! 悬停保持中性叠色，危险操作使用语义危险红。
//!
//! @author kongweiguang

use gpui_kit::{
    Div, FontWeight, Pixels, SharedString, Stateful,
    assets::IconName,
    component::{Icon, Sizable as _, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};

use crate::theme::ThemeTokens;

/// 构造浮层弹出菜单面板容器（用于控制中心主菜单、设备 `⋮` 菜单与二级级联子菜单）。
pub fn popup_surface(theme: ThemeTokens, width: Pixels) -> Div {
    div()
        .w(width)
        .flex()
        .flex_col()
        .p(px(6.0))
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.popup_border)
        .bg(theme.popup_surface)
        .text_color(theme.foreground)
        .shadow_lg()
}

/// 构造浮层菜单内细分隔线（固定高度防滚压扁）。
pub fn popup_divider(theme: ThemeTokens) -> Div {
    div()
        .h(px(1.0))
        .flex_shrink_0()
        .mx(px(6.0))
        .my(px(5.0))
        .bg(theme.border)
}

/// 构造二级子菜单分组小标题（禁止在可滚动菜单中被 Taffy 压缩）。
pub fn submenu_group_title(theme: ThemeTokens, title: impl Into<SharedString>) -> Div {
    div()
        .flex_shrink_0()
        .px(px(8.0))
        .py(px(4.0))
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.subtle)
        .child(title.into())
}

/// 构造带图标、标签、右侧快捷键或子菜单箭头的菜单条目行。
pub fn menu_item_row(
    id: impl Into<gpui_kit::ElementId>,
    theme: ThemeTokens,
    icon: IconName,
    label: impl Into<SharedString>,
    trailing: Option<SharedString>,
    highlighted: bool,
    danger: bool,
) -> Stateful<Div> {
    let fg = if danger {
        theme.danger
    } else {
        theme.foreground
    };
    let icon_color = if danger { theme.danger } else { theme.muted };
    let hover_bg = if danger {
        theme.danger_hover
    } else {
        theme.hover
    };

    div()
        .id(id)
        .h(theme.metrics.cc_item_height)
        .flex_shrink_0()
        .px(px(10.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .cursor_pointer()
        .text_size(theme.text_sm)
        .text_color(fg)
        .when(highlighted, |row| row.bg(hover_bg))
        .hover(move |style| style.bg(hover_bg))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(Icon::new(icon).small().text_color(icon_color))
                .child(div().truncate().child(label.into())),
        )
        .when_some(trailing, |row, trailing| {
            row.child(
                div()
                    .flex_shrink_0()
                    .font_family(ThemeTokens::mono_font_family())
                    .text_size(px(11.5))
                    .text_color(if danger { theme.danger } else { theme.subtle })
                    .child(trailing),
            )
        })
}

/// 构造二级子菜单选项行，勾选态在右侧以强调色 `✓` 呈现，悬停维持中性底色。
pub fn submenu_option_row(
    id: impl Into<gpui_kit::ElementId>,
    theme: ThemeTokens,
    label: impl Into<SharedString>,
    checked: bool,
    highlighted: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .h(theme.metrics.cc_sub_item_height)
        .flex_shrink_0()
        .px(px(8.0))
        .rounded(px(5.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .cursor_pointer()
        .text_size(px(12.5))
        .text_color(theme.foreground)
        .when(highlighted, |row| row.bg(theme.hover))
        .hover(move |style| style.bg(theme.hover))
        .child(div().truncate().child(label.into()))
        .when(checked, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.accent)
                    .font_weight(FontWeight::BOLD)
                    .child("✓"),
            )
        })
}

/// 构造按远端平台能力置灰的二级子菜单不可用行，附带清晰可读中文原因 Tooltip，不响应点击。
pub fn submenu_option_row_disabled(
    id: impl Into<gpui_kit::ElementId>,
    theme: ThemeTokens,
    label: impl Into<SharedString>,
    reason: impl Into<SharedString>,
) -> Stateful<Div> {
    let tip = reason.into();
    div()
        .id(id)
        .h(theme.metrics.cc_sub_item_height)
        .flex_shrink_0()
        .px(px(8.0))
        .rounded(px(5.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .opacity(0.48)
        .cursor_not_allowed()
        .text_size(px(12.5))
        .text_color(theme.subtle)
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .child(div().truncate().child(label.into()))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .text_color(theme.subtle)
                .child("不支持"),
        )
}
