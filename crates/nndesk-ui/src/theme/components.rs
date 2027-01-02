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
    AnyElement, App, ClickEvent, Div, ElementId, FontWeight, Pixels, SharedString, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use crate::theme::{ThemeTokens, ui_popup::popup_surface};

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
            theme.success_pill_bg,
            theme.success_pill_border,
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

/// 居中模态弹层外观与内容配置，集中承载头部与页脚参数以保持签名清晰。
pub struct ModalShellSpec {
    pub backdrop_id: ElementId,
    pub close_btn_id: ElementId,
    pub width: Pixels,
    pub title: SharedString,
    pub subtitle: Option<SharedString>,
}

/// 构造居中模态弹层统一壳：全屏半透明遮罩 + `.occlude()` 防穿透 + 卡片容器 + 头部关闭按钮。
///
/// 模态关闭严格限定由 `on_close`（右上角 `×`、底部按钮或上层 `Esc`）触发，点击遮罩背景绝不误关弹层。
pub fn modal_shell(
    spec: ModalShellSpec,
    theme: ThemeTokens,
    body: AnyElement,
    footer: Option<AnyElement>,
    on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let ModalShellSpec {
        backdrop_id,
        close_btn_id,
        width,
        title,
        subtitle,
    } = spec;
    let header = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(theme.text_body)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title),
                )
                .when_some(subtitle, |col, sub| {
                    col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(sub),
                    )
                }),
        )
        .child(
            Button::new(close_btn_id)
                .ghost()
                .xsmall()
                .icon(Icon::new(IconName::X).small())
                .on_click(on_close),
        );

    let card = popup_surface(theme, width)
        .p(px(18.0))
        .gap(px(14.0))
        .border_color(theme.border_strong)
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(gpui_kit::MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(header)
        .child(body)
        .when_some(footer, |el, f| el.child(f));

    div()
        .id(backdrop_id)
        .occlude()
        .absolute()
        .inset_0()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .p(px(16.0))
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(gpui_kit::MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_scroll(|_, _, cx| {
            cx.stop_propagation();
        })
        .child(card)
        .into_any_element()
}
