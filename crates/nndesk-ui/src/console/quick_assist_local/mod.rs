//! 远程协助左卡`本机协助凭证`视图：允许外部接入开关、状态胶囊与卡片骨架编排。
//!
//! 凭证输入槽拆离至 `blocks.rs`，复制与异步开关动作拆离至 `actions.rs`，
//! 纯展示语义模型位于 `model.rs`，消除 `#[path]` 并保持单文件 `<= 450` 行。
//!
//! @author kongweiguang

mod actions;
mod blocks;
mod model;

pub use model::*;

use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, FontWeight, Hsla, Pixels, SharedString, Stateful,
    TestSupportExt as _, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        switch::Switch,
    },
    div,
    prelude::*,
    px, relative,
};

use crate::{
    console::MainConsoleView,
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, soft_tag},
    },
};

/// 告警/引导提示条构造参数，统一复用权限引导、暂停横幅与未设无人值守密码槽位的圆角边框与折行布局。
pub(super) struct AlertBannerSpec {
    id: &'static str,
    min_h: Option<Pixels>,
    px_pad: f32,
    border_color: Hsla,
    icon: IconName,
    icon_color: Hsla,
    text: SharedString,
    text_color: Hsla,
    action_button: Option<AnyElement>,
}

/// 构造默认提示条规格，由调用方显式指定边框、图标与文本语义色以区分警告与中性暂停态。
pub(super) fn banner_spec(
    id: &'static str,
    border_color: Hsla,
    icon: IconName,
    icon_color: Hsla,
    text: impl Into<SharedString>,
    text_color: Hsla,
) -> AlertBannerSpec {
    AlertBannerSpec {
        id,
        min_h: None,
        px_pad: 10.0,
        border_color,
        icon,
        icon_color,
        text: text.into(),
        text_color,
        action_button: None,
    }
}

/// 渲染左卡`本机协助凭证`：与右卡局域网发现 50% / 50% 并排对称，依据鉴权策略与入站开关动态呈现凭证与主操作。
pub fn render_local_device_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let allow_assist = view.settings_draft.access_policy.allow_incoming;
    let presentation = describe_local_assist_card(
        allow_assist,
        view.ui_prefs.assist_auth_mode,
        view.unattended_password_configured,
        is_valid_temporary_pin(&view.temporary_pin),
        is_valid_share_ticket(&view.share_ticket),
        &view.host_service_status,
    );
    let mut top_col = div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(render_card_header(
            allow_assist,
            presentation.status_tag,
            presentation.status_tone,
            theme,
            cx,
        ));

    if let Some((summary, primary_perm)) = permission_banner_summary(&view.permission_state) {
        let btn = Button::new("assist-open-permission-settings")
            .ghost()
            .xsmall()
            .label(crate::i18n::t("console.assist_local.grant_permission"))
            .on_click(cx.listener(move |v, _, _, cx| {
                actions::open_permission_settings(v, &primary_perm, cx)
            }))
            .into_any_element();
        let mut spec = banner_spec(
            "assist-permission-readiness-bar",
            theme.warning,
            IconName::Shield,
            theme.warning,
            summary,
            theme.foreground,
        );
        spec.action_button = Some(btn);
        top_col = top_col.child(render_alert_banner(spec, theme));
    }
    if presentation.show_paused_banner {
        let spec = banner_spec(
            "assist-paused-banner",
            theme.border_strong,
            IconName::Shield,
            theme.muted,
            presentation.paused_banner_text,
            theme.muted,
        );
        top_col = top_col.child(render_alert_banner(spec, theme));
    } else if let Some(banner_text) = presentation.host_service_banner_text {
        let is_warning = presentation.status_tone == LocalAssistStatusTone::Warning;
        let spec = banner_spec(
            "assist-host-service-banner",
            if is_warning {
                theme.warning
            } else {
                theme.border_strong
            },
            if is_warning {
                IconName::CircleAlert
            } else {
                IconName::Shield
            },
            if is_warning {
                theme.warning
            } else {
                theme.muted
            },
            banner_text,
            if is_warning {
                theme.foreground
            } else {
                theme.muted
            },
        );
        top_col = top_col.child(render_alert_banner(spec, theme));
    }

    let credentials_active = allow_assist && presentation.host_service_ready;
    let credentials_col = div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .opacity(if presentation.host_service_ready {
                    1.0
                } else {
                    0.52
                })
                .child(blocks::render_ticket_block(view, &presentation, theme, cx)),
        )
        .when(!allow_assist, |col| {
            // 暂停态用独立分组标题分隔仍可离线复制的票据与禁用的访问凭据，避免把两种权限混成同一操作区。
            col.child(
                div()
                    .id("assist-paused-access-divider")
                    .test_support()
                    .border_t_1()
                    .border_color(theme.border)
                    .pt(px(4.0))
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(crate::i18n::t("console.assist_local.paused_access_divider")),
            )
        })
        .when(presentation.show_temp_pin_block, |col| {
            col.child(
                div()
                    .opacity(if credentials_active { 1.0 } else { 0.52 })
                    .child(blocks::render_temp_pin_block(
                        view,
                        &presentation,
                        theme,
                        cx,
                    )),
            )
        })
        .when(presentation.show_unattended_only_slot, |col| {
            col.child(
                div()
                    .opacity(if credentials_active { 1.0 } else { 0.52 })
                    .child(blocks::render_unattended_only_slot(
                        credentials_active,
                        presentation.unattended_only_ready,
                        theme,
                    )),
            )
        });

    panel_card(theme)
        .flex_1()
        .min_w(px(280.0))
        .justify_between()
        .bg(if theme.is_dark() {
            theme.surface
        } else {
            theme.surface_subtle
        })
        .child(top_col.child(credentials_col))
        .child(blocks::render_primary_action_button(&presentation, cx))
        .into_any_element()
}

/// 渲染左卡顶栏：标题、语义化状态胶囊与「允许外部接入」全局开关。
fn render_card_header(
    allow_assist: bool,
    status_tag: &'static str,
    status_tone: LocalAssistStatusTone,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let title = div()
        .text_size(theme.text_body)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(crate::i18n::t("console.assist_local.card_title"));
    let switch = Switch::new("assist-allow-incoming")
        .checked(allow_assist)
        .on_click(cx.listener(|v, checked: &bool, w, cx| {
            actions::toggle_allow_incoming_assist(v, *checked, w, cx)
        }));
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(title)
                .child(render_status_pill(status_tag, status_tone, theme)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::i18n::t("console.assist_local.allow_incoming")),
                )
                .child(switch),
        )
        .into_any_element()
}

/// 按状态语义渲染卡片标题栏胶囊：就绪态使用柔蓝标签，警告态（待设密码/服务离线/服务断开）使用警告胶囊，其余使用中性灰胶囊。
fn render_status_pill(
    status_tag: &'static str,
    status_tone: LocalAssistStatusTone,
    theme: ThemeTokens,
) -> AnyElement {
    if status_tone == LocalAssistStatusTone::Ready {
        return soft_tag(theme, status_tag).into_any_element();
    }
    let dark = theme.is_dark();
    let (border, bg, fg) = if status_tone == LocalAssistStatusTone::Warning {
        (
            theme.warning.opacity(if dark { 0.42 } else { 0.32 }),
            theme.warning.opacity(if dark { 0.18 } else { 0.12 }),
            theme.warning_text,
        )
    } else {
        (theme.border, theme.background, theme.muted)
    };
    div()
        .px(px(6.0))
        .py(px(1.0))
        .flex_shrink_0()
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .child(status_tag)
        .into_any_element()
}

/// 构造统一圆角描边槽位容器，供告警条与无人值守状态槽共用，避免重复边框样式定义。
pub(super) fn slot_container(
    id: &'static str,
    px_pad: f32,
    border_color: Hsla,
    theme: ThemeTokens,
) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(px_pad))
        .py(px(8.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(border_color)
        .bg(theme.background)
}

/// 渲染通用提示条与告警槽位容器，确保窄窗下不截断多行文本。
pub(super) fn render_alert_banner(spec: AlertBannerSpec, theme: ThemeTokens) -> AnyElement {
    let icon_box = div()
        .flex_shrink_0()
        .mt(px(1.5))
        .text_color(spec.icon_color)
        .child(Icon::new(spec.icon).size(px(14.0)));
    // 禁止单行 `.truncate()` 截断权限名称或状态说明，允许多行完整展示。
    let text_box = div()
        .flex_1()
        .min_w_0()
        .text_size(theme.text_xs)
        .line_height(relative(1.4))
        .text_color(spec.text_color)
        .child(spec.text);
    slot_container(spec.id, spec.px_pad, spec.border_color, theme)
        .when_some(spec.min_h, |box_el, h| box_el.min_h(h))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_start()
                .gap(px(7.0))
                .child(icon_box)
                .child(text_box),
        )
        .when_some(spec.action_button, |row, btn| {
            row.child(div().flex_shrink_0().child(btn))
        })
        .into_any_element()
}

/// 渲染带左侧标题与右侧状态副文案的凭证区块骨架，统一票据、临时 PIN 与无人值守槽位的纵向间距。
pub(super) fn render_field_section(
    label: &'static str,
    right_header: AnyElement,
    body: AnyElement,
    theme: ThemeTokens,
) -> Div {
    let header = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(label),
        )
        .child(right_header);
    div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(header)
        .child(body)
}

/// 渲染等宽凭证展示槽（供 Iroh 票据与 6 位临时验证码复用统一圆角边框与操作区对齐）。
pub(super) fn render_credential_box(
    height_px: f32,
    text: String,
    text_size_px: f32,
    font_weight: FontWeight,
    truncate_text: bool,
    trailing: AnyElement,
    theme: ThemeTokens,
) -> AnyElement {
    let mut text_el = div()
        .font_family(ThemeTokens::mono_font_family())
        .text_size(px(text_size_px))
        .font_weight(font_weight)
        .text_color(theme.foreground);
    if truncate_text {
        text_el = text_el.min_w_0().truncate();
    }
    div()
        .h(px(height_px))
        .px(px(12.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(text_el.child(text))
        .child(trailing)
        .into_any_element()
}

/// 构造凭证槽右侧轻量图标按钮（统一样式规格与禁用状态语义）。
pub(super) fn small_icon_button(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .disabled(disabled)
        .icon(icon)
        .tooltip(tooltip)
        .on_click(on_click)
}
