//! 远程会话连接失败 / 异常中断覆盖层渲染（支持认证失败原地重输凭据）。
//!
//! 分类与文案模型拆离至 `session/overlays/failed_classify.rs`。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_proto::SessionPhase;

pub use super::failed_classify::{
    FailedCardPresentation, build_failed_card_copy_text, build_failed_card_presentation,
    build_takeover_conflict_copy_text, build_takeover_conflict_presentation,
    classify_failed_card_guidance, is_auth_failed_reason, is_taken_over_reason,
};
use crate::{session::RemoteSessionView, theme::ThemeTokens};

/// 渲染认证失败、远端拒绝接入或媒体管线启动失败后的克制 Apple HIG 恢复卡片。
///
/// 视觉与交互设计原因：
/// - 弃用高饱和全框纯红描边，改用 `popup_border` + 柔和红色圆角图标徽章维持原生桌面克制层级；
/// - 将主因、排查建议轻底块与等宽技术详情清晰分层，内容区限高可滚确保小窗绝不裁切操作按钮；
/// - 左下角提供「复制详情」真实写入剪贴板并反馈结果，右下角提供「退出」与防连点「重试连接」。
pub(super) fn render_failed_card(
    view: &RemoteSessionView,
    title: &'static str,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let raw_reason =
        view.snapshot.last_error.clone().unwrap_or_else(|| {
            crate::i18n::t("session.overlays.failed_reason_fallback").to_owned()
        });
    let takeover_conflict = (view.snapshot.phase == SessionPhase::Failed)
        .then(|| view.bridge.last_takeover_conflict())
        .flatten();
    let allow_takeover = takeover_conflict
        .as_ref()
        .is_some_and(|conflict| conflict.takeover_allowed);
    let taken_over = takeover_conflict.is_none() && is_taken_over_reason(&raw_reason);
    let card_title = if takeover_conflict.is_some() {
        crate::i18n::t("session.overlays.takeover_conflict_title")
    } else if taken_over {
        crate::i18n::t("session.overlays.taken_over_title")
    } else {
        title
    };
    let model = match &takeover_conflict {
        Some(conflict) => build_takeover_conflict_presentation(conflict),
        None => build_failed_card_presentation(&raw_reason),
    };
    let copy_payload = match &takeover_conflict {
        Some(conflict) => {
            build_takeover_conflict_copy_text(card_title, &view.device_name, conflict, &raw_reason)
        }
        None => build_failed_card_copy_text(card_title, &view.device_name, &raw_reason),
    };
    let show_auth_retry = !allow_takeover && !taken_over && is_auth_failed_reason(&raw_reason);
    let remember_checked = view.failed_auth_remember;
    let retrying = view.reconnect_in_flight;
    let accent = if allow_takeover || taken_over {
        theme.warning
    } else {
        theme.danger
    };
    let badge_bg = accent.opacity(if theme.is_dark() { 0.16 } else { 0.10 });

    div()
        .id("session-failed-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(408.0))
                .max_w_full()
                .max_h(px(340.0))
                .p(px(20.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w(px(32.0))
                                .h(px(32.0))
                                .rounded(theme.radius_ctrl)
                                .bg(badge_bg)
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::CircleAlert)
                                        .size(px(16.0))
                                        .text_color(accent),
                                ),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(theme.text_heading)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(card_title),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .truncate()
                                        .child(crate::i18n::tf(
                                            "session.overlays.target_host",
                                            &[("device", &view.device_name)],
                                        )),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("session-failed-reason-scroll")
                        .max_h(px(172.0))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .text_color(theme.foreground)
                                .child(model.summary),
                        )
                        .when_some(model.guidance, |body, hint| {
                            body.child(
                                div()
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(theme.radius_ctrl)
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.surface_subtle)
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(hint),
                            )
                        })
                        .when_some(model.technical_detail, |body, detail| {
                            body.child(
                                div()
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .rounded(theme.radius_sm)
                                    .bg(theme.surface_subtle)
                                    .font_family(ThemeTokens::mono_font_family())
                                    .text_size(theme.text_xs)
                                    .text_color(theme.subtle)
                                    .child(detail),
                            )
                        }),
                )
                .when(show_auth_retry, |card| {
                    card.child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                Input::new(&view.failed_auth_input)
                                    .id("session-failed-auth-input")
                                    .disabled(retrying),
                            )
                            .child(
                                div()
                                    .id("session-failed-auth-remember")
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.failed_auth_remember = !view.failed_auth_remember;
                                        cx.notify();
                                    }))
                                    .child(if remember_checked { "☑" } else { "☐" })
                                    .child(crate::i18n::t("session.overlays.failed_auth_remember")),
                            ),
                    )
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("session-failed-copy")
                                .ghost()
                                .small()
                                .icon(IconName::Copy)
                                .label(crate::i18n::t("session.overlays.copy_details"))
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    match view.bridge.copy_to_clipboard(&copy_payload) {
                                        Ok(()) => view.show_banner_note(
                                            crate::i18n::t("session.overlays.copied_details_toast"),
                                            cx,
                                        ),
                                        Err(err) => view.show_error_banner(err, cx),
                                    }
                                })),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    Button::new("session-failed-close")
                                        .small()
                                        .label(crate::i18n::t("session.overlays.exit"))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.disconnect_session(
                                                crate::i18n::t(
                                                    "session.lifecycle.closed_failed_session",
                                                ),
                                                cx,
                                            );
                                        })),
                                )
                                .child(if allow_takeover {
                                    Button::new("session-failed-takeover")
                                        .primary()
                                        .small()
                                        .disabled(retrying)
                                        .label(if retrying {
                                            crate::i18n::t("session.overlays.takeover_pending")
                                        } else {
                                            crate::i18n::t("session.overlays.takeover_confirm")
                                        })
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.trigger_takeover_from_overlay(cx);
                                        }))
                                        .into_any_element()
                                } else {
                                    Button::new("session-failed-retry")
                                        .primary()
                                        .small()
                                        .disabled(retrying)
                                        .label(if retrying {
                                            crate::i18n::t(
                                                "session.overlays.waiting_reconnect_pending",
                                            )
                                        } else {
                                            crate::i18n::t("session.overlays.retry_connection")
                                        })
                                        .on_click(cx.listener(move |view, _, window, cx| {
                                            if show_auth_retry {
                                                view.trigger_reconnect_with_credential_from_overlay(
                                                    window, cx,
                                                );
                                            } else {
                                                view.trigger_reconnect_from_overlay(cx);
                                            }
                                        }))
                                        .into_any_element()
                                }),
                        ),
                ),
        )
        .into_any_element()
}
