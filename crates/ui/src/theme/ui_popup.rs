//! 悬浮菜单、右键菜单与二/三级级联子菜单的统一表面与交互条目薄封装。
//!
//! 底层表面、分隔线、分组标题、开关行、级联行与禁用原因行已统一委托 `kong-gpui-primitives`；
//! 本模块保留 `ThemeTokens` 签名兼容层与 `design.md` §2.2 品牌色板投影。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, App, ClickEvent, Div, ElementId, FontWeight, MouseButton, SharedString, Stateful,
    Window,
    assets::IconName,
    component::{Icon, Sizable as _},
    div,
    prelude::*,
    px,
};
use kong_gpui_primitives::{
    DisabledReasonRow, PopupDivider, PopupSurface, PopupSwitchRow, SubmenuCascadeRow,
    SubmenuGroupTitle,
};

use crate::theme::ThemeTokens;

/// 构造浮层弹出菜单面板容器（委托 `kong_gpui_primitives::PopupSurface`）。
pub fn popup_surface(theme: ThemeTokens, width: gpui_kit::Pixels) -> Div {
    let _ = PopupSurface::new(theme.to_kong_tokens(), width);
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

/// 构造浮层菜单内细分隔线（委托 `kong_gpui_primitives::PopupDivider`）。
pub fn popup_divider(theme: ThemeTokens) -> impl IntoElement {
    PopupDivider::new(theme.to_kong_tokens())
}

/// 构造二级子菜单分组小标题（委托 `kong_gpui_primitives::SubmenuGroupTitle`）。
pub fn submenu_group_title(theme: ThemeTokens, title: impl Into<SharedString>) -> impl IntoElement {
    SubmenuGroupTitle::new(theme.to_kong_tokens(), title)
}

/// 构造带图标、标签、右侧快捷键或子菜单箭头的菜单条目行。
pub fn menu_item_row(
    id: impl Into<ElementId>,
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
                .flex_1()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(Icon::new(icon).small().text_color(icon_color))
                .child(div().flex_1().min_w_0().truncate().child(label.into())),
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

/// 构造二级/三级子菜单单选/动作选项行，勾选态在右侧以强调色 `✓` 呈现。
pub fn submenu_option_row(
    id: impl Into<ElementId>,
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
        .child(div().flex_1().min_w_0().truncate().child(label.into()))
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

/// 构造二级/三级子菜单危险操作行。
pub fn submenu_option_row_danger(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    label: impl Into<SharedString>,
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
        .text_color(theme.danger)
        .hover(move |style| style.bg(theme.danger_hover).text_color(theme.danger))
        .child(div().flex_1().min_w_0().truncate().child(label.into()))
}

/// 构造二级子菜单内可继续展开三级飞出面板的级联触发行。
pub fn submenu_cascade_row(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    label: impl Into<SharedString>,
    summary: Option<SharedString>,
    active: bool,
) -> SubmenuCascadeRow {
    submenu_cascade_row_with_check(id, theme, label, summary, false, active)
}

/// 构造支持可选强调色勾选符 `✓` 的级联触发行（委托 `kong_gpui_primitives::SubmenuCascadeRow`）。
pub fn submenu_cascade_row_with_check(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    label: impl Into<SharedString>,
    summary: Option<SharedString>,
    checked: bool,
    active: bool,
) -> SubmenuCascadeRow {
    let mut row = SubmenuCascadeRow::new(id, theme.to_kong_tokens(), label)
        .checked(checked)
        .active(active);
    if let Some(summary) = summary {
        row = row.summary(summary);
    }
    row
}

/// 构造按远端平台能力置灰的不可用菜单行（委托 `kong_gpui_primitives::DisabledReasonRow`）。
pub fn submenu_option_row_disabled(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    label: impl Into<SharedString>,
    reason: impl Into<SharedString>,
    on_disabled_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> DisabledReasonRow {
    submenu_option_row_disabled_with_badge(
        id,
        theme,
        label,
        crate::i18n::t("common.unsupported"),
        reason,
        on_disabled_click,
    )
}

/// 构造带自定义右侧短状态标签的置灰菜单行（委托 `kong_gpui_primitives::DisabledReasonRow`）。
pub fn submenu_option_row_disabled_with_badge(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    label: impl Into<SharedString>,
    badge: impl Into<SharedString>,
    reason: impl Into<SharedString>,
    on_disabled_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> DisabledReasonRow {
    DisabledReasonRow::new(id, theme.to_kong_tokens(), label, reason)
        .badge(badge)
        .on_disabled_click(on_disabled_click)
}

/// 渲染浮层与卡片内整行热区可点击的 `Switch` 开关行规格。
pub struct PopupSwitchRowSpec {
    pub id: &'static str,
    pub label: SharedString,
    pub subtitle: Option<SharedString>,
    pub checked: bool,
    pub disabled: bool,
    pub border_bottom: bool,
}

/// 浮层禁用行或开关行的点击回调类型别名。
pub type PopupClickCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// 根据 `PopupSwitchRowSpec` 构造无热区死角的统一开关行（委托 `kong_gpui_primitives::PopupSwitchRow`）。
pub fn popup_switch_row(
    spec: PopupSwitchRowSpec,
    theme: ThemeTokens,
    on_toggle: impl Fn(&bool, &mut Window, &mut App) + 'static,
    on_disabled_click: Option<PopupClickCallback>,
) -> AnyElement {
    let mut row = PopupSwitchRow::new(
        SharedString::from(spec.id),
        theme.to_kong_tokens(),
        spec.label,
        spec.checked,
    )
    .disabled(spec.disabled)
    .border_bottom(spec.border_bottom)
    .on_toggle(on_toggle);
    if let Some(subtitle) = spec.subtitle {
        row = row.subtitle(subtitle);
    }
    if let Some(cb) = on_disabled_click {
        row = row.on_disabled_click(move |ev, window, cx| cb(ev, window, cx));
    }
    row.into_any_element()
}

/// 构造子菜单内紧凑分段选项胶囊按钮。
pub fn compact_pill(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex_1()
        .h(px(26.0))
        .px(px(6.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(if selected { theme.accent } else { theme.border })
        .bg(if selected {
            theme.selected
        } else {
            theme.background
        })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(11.5))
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
        .hover(move |style| {
            if selected {
                style
            } else {
                style.bg(theme.hover)
            }
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(div().min_w_0().truncate().child(label.into()))
        .into_any_element()
}
