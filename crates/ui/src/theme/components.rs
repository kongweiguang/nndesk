//! 跨控制台与会话窗复用的 `gpui-kit` 无状态界面原语：
//! `ModalShell`、`SettingRow`、`StatusBadge` 与 `ActionButton`。
//!
//! 设计约束：
//! - 所有色值、圆角与字号仅消费 [`ThemeTokens`] 与 [`UiMetrics`]，禁止硬编码色值；
//! - 组件均为纯展示构建器（不持有业务状态、不执行 I/O），交互回调由调用方显式注入；
//! - 模态壳统一挂载 `.occlude()` 与点击冒泡阻断，从根源消除弹层点击穿透风险。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, App, ClickEvent, Div, ElementId, FontWeight, SharedString, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use crate::theme::ThemeTokens;

/// 语义状态色调，供 [`StatusBadge`] 在控制台、设置页与会话浮层中保持统一视觉语义。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusTone {
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
}

/// 渲染语义状态徽章（可选前导状态圆点与等宽字体，统一细边框与对比度约束）。
pub fn status_badge(
    theme: ThemeTokens,
    tone: StatusTone,
    label: impl Into<SharedString>,
    show_dot: bool,
    mono: bool,
) -> Div {
    let (bg, border, fg, dot) = match tone {
        StatusTone::Neutral => (
            theme.surface_subtle,
            theme.border,
            theme.muted,
            theme.subtle,
        ),
        StatusTone::Accent => (
            theme.accent_soft,
            theme.accent.opacity(0.28),
            theme.accent,
            theme.accent,
        ),
        StatusTone::Success => (
            theme
                .success
                .opacity(if theme.is_dark() { 0.16 } else { 0.10 }),
            theme
                .success
                .opacity(if theme.is_dark() { 0.34 } else { 0.24 }),
            theme.success_text,
            theme.success_dot,
        ),
        StatusTone::Warning => (
            theme.warning.opacity(0.12),
            theme.warning.opacity(0.32),
            theme.warning_text,
            theme.warning,
        ),
        StatusTone::Danger => (
            theme.danger.opacity(0.12),
            theme.danger.opacity(0.30),
            theme.danger,
            theme.danger,
        ),
    };
    let mut pill = div()
        .px(px(8.0))
        .py(px(2.0))
        .flex()
        .items_center()
        .gap(px(5.0))
        .flex_shrink_0()
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_size(theme.text_xs)
        .font_weight(FontWeight::MEDIUM);
    if mono {
        pill = pill.font_family(ThemeTokens::mono_font_family());
    }
    pill.when(show_dot, |el| {
        el.child(
            div()
                .w(px(6.0))
                .h(px(6.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(dot),
        )
    })
    .child(label.into())
}

/// 动作按钮语义变体：限制 `Primary` 仅用于明确主提交，普通动作默认走 `Secondary` / `Ghost`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

/// 构造统一语义样式的 `gpui-kit` `Button`，集中封装尺寸、图标与禁用状态。
pub fn action_button(
    id: impl Into<ElementId>,
    variant: ActionButtonVariant,
    label: impl Into<SharedString>,
    icon: Option<IconName>,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    let mut btn = Button::new(id)
        .small()
        .label(label.into())
        .disabled(disabled);
    if let Some(icon) = icon {
        btn = btn.icon(Icon::new(icon).small());
    }
    btn = match variant {
        ActionButtonVariant::Primary => btn.primary(),
        ActionButtonVariant::Secondary => btn.outline(),
        ActionButtonVariant::Ghost => btn.ghost(),
        ActionButtonVariant::Danger => btn.danger(),
    };
    btn.on_click(on_click)
}

/// 渲染标准设置行（左侧主标题与可选次级说明，右侧操作控件，可选底部分隔线）。
///
/// 通过 `min_w_0` 与 `flex_1` 约束左侧文案区域，避免长说明把右侧开关/下拉框挤出容器。
pub fn setting_row_shell(
    theme: ThemeTokens,
    label: impl Into<SharedString>,
    description: Option<SharedString>,
    control: impl IntoElement,
    with_divider: bool,
) -> Div {
    let mut left = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(2.0))
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(label.into()),
        );
    if let Some(desc) = description {
        left = left.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(desc),
        );
    }
    div()
        .w_full()
        .min_w_0()
        .py(px(8.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(14.0))
        .when(with_divider, |row| {
            row.border_b_1().border_color(theme.border)
        })
        .child(left)
        .child(div().flex_shrink_0().child(control))
}

/// 跨窗口共享轻提示语义级别，统一图标、背景色、前景色与边框色。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToastTone {
    Info,
    Success,
    Error,
}

/// 渲染全局统一的语义浮层提示胶囊（错误级别自动换行并支持显式关闭按钮，避免截断丢失排障信息）。
pub fn toast_pill(
    theme: ThemeTokens,
    icon: IconName,
    bg: gpui_kit::Hsla,
    fg: gpui_kit::Hsla,
    border: gpui_kit::Hsla,
    text: impl Into<SharedString>,
) -> AnyElement {
    toast_pill_inner(theme, icon, bg, fg, border, text, false, None)
}

/// 可关闭浮层轻提示的 `(close_button_id, click_handler)` 回调签名别名。
pub type ToastCloseAction = (
    &'static str,
    Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>,
);

#[allow(clippy::too_many_arguments)]
fn toast_pill_inner(
    theme: ThemeTokens,
    icon: IconName,
    bg: gpui_kit::Hsla,
    fg: gpui_kit::Hsla,
    border: gpui_kit::Hsla,
    text: impl Into<SharedString>,
    multiline: bool,
    close: Option<ToastCloseAction>,
) -> AnyElement {
    let radius = if multiline {
        theme.radius_panel
    } else {
        px(999.0)
    };
    div()
        .max_w(px(520.0))
        .px(px(14.0))
        .py(px(8.0))
        .rounded(radius)
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_size(theme.text_xs)
        .shadow_lg()
        .flex()
        .items_center()
        .gap(px(7.0))
        .child(div().flex_shrink_0().child(Icon::new(icon).size(px(14.0))))
        .child(if multiline {
            div().min_w_0().flex_1().child(text.into())
        } else {
            div().min_w_0().truncate().child(text.into())
        })
        .when_some(close, |pill, (close_id, on_close)| {
            pill.child(
                Button::new(close_id)
                    .ghost()
                    .xsmall()
                    .icon(IconName::X)
                    .on_click(move |ev, window, cx| on_close(ev, window, cx)),
            )
        })
        .into_any_element()
}

/// 渲染带定位容器的跨窗口统一底部轻提示浮层。
pub fn render_toast_overlay(
    theme: ThemeTokens,
    tone: ToastTone,
    text: impl Into<SharedString>,
    bottom_px: f32,
    left_inset_px: f32,
    right_inset_px: f32,
) -> Div {
    render_toast_overlay_closable(
        theme,
        tone,
        text,
        bottom_px,
        left_inset_px,
        right_inset_px,
        None,
    )
}

/// 渲染支持可选关闭按钮与多行错误展示的跨窗口统一底部轻提示浮层。
pub fn render_toast_overlay_closable(
    theme: ThemeTokens,
    tone: ToastTone,
    text: impl Into<SharedString>,
    bottom_px: f32,
    left_inset_px: f32,
    right_inset_px: f32,
    close: Option<ToastCloseAction>,
) -> Div {
    let multiline = matches!(tone, ToastTone::Error);
    let (icon, bg, fg, border) = match tone {
        ToastTone::Success => (
            IconName::CircleCheck,
            theme.success_pill_bg,
            theme.primary_foreground,
            theme.success_pill_border,
        ),
        ToastTone::Error => (
            IconName::CircleAlert,
            theme.danger,
            theme.foreground_on(theme.danger),
            theme.danger,
        ),
        ToastTone::Info => (
            IconName::Info,
            theme.popup_surface,
            theme.foreground,
            theme.border_strong,
        ),
    };
    div()
        .absolute()
        .bottom(px(bottom_px))
        .left(px(left_inset_px))
        .right(px(right_inset_px))
        .flex()
        .justify_center()
        .child(toast_pill_inner(
            theme, icon, bg, fg, border, text, multiline, close,
        ))
}
