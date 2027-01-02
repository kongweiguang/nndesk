//! 等待首帧覆盖卡片渲染（自 `overlays_waiting.rs` 拆离）。
//!
//! @author kongweiguang

use super::overlays::waiting::{
    WAITING_FIRST_FRAME_DISCONNECT_REASON, should_show_waiting_frame_elevation_button,
};


use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        spinner::Spinner,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    session::RemoteSessionView,
    theme::ThemeTokens,
};

/// 渲染等待首帧进度卡片：全阶段保持同一稳定卡片宽度，首帧到达由 `render_phase_overlay` 立即撤除。
pub(super) fn render_waiting_first_frame_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let model = view.waiting_frame_overlay_model();
    let delayed = model.is_delayed();
    let elevation_pending = view.uipi_elevation.is_pending();
    let show_elevation_btn = delayed
        && should_show_waiting_frame_elevation_button(
            view.snapshot.remote_os,
            view.snapshot.access_mode,
            elevation_pending,
        );
    let spinner_bg = if delayed {
        theme
            .warning
            .opacity(if theme.is_dark() { 0.16 } else { 0.10 })
    } else {
        theme.surface_subtle
    };
    let spinner_color = if delayed { theme.warning } else { theme.muted };

    let mut content = div().flex().flex_col().gap_3().p_5().child(
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2p5()
            .child(
                div()
                    .size_8()
                    .flex_shrink_0()
                    .rounded(theme.radius_ctrl)
                    .bg(spinner_bg)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Spinner::new().xsmall().color(spinner_color)),
            )
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(theme.text_heading)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(crate::i18n::t("session.overlays.waiting_calm_copy")),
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
    );

    if delayed {
        content = content
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded(theme.radius_ctrl)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.surface_subtle)
                    .px_3()
                    .py_2p5()
                    .children(
                        [
                            crate::i18n::t("session.overlays.waiting_guidance_1"),
                            crate::i18n::t("session.overlays.waiting_guidance_2"),
                        ]
                        .into_iter()
                        .map(|line| {
                            div()
                                .flex()
                                .items_start()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .mt_1p5()
                                        .size_1()
                                        .rounded_full()
                                        .bg(theme.muted),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .child(line),
                                )
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("session-waiting-refresh")
                            .small()
                            .primary()
                            .disabled(view.waiting_refresh_in_flight)
                            .loading(view.waiting_refresh_in_flight)
                            .label(if view.waiting_refresh_in_flight {
                                crate::i18n::t("session.overlays.waiting_request_frame_pending")
                            } else {
                                crate::i18n::t("session.overlays.waiting_request_frame")
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.request_waiting_frame_refresh(cx);
                            })),
                    )
                    .child(
                        Button::new("session-waiting-reconnect")
                            .small()
                            .disabled(view.reconnect_in_flight)
                            .loading(view.reconnect_in_flight)
                            .label(if view.reconnect_in_flight {
                                crate::i18n::t("session.overlays.waiting_reconnect_pending")
                            } else {
                                crate::i18n::t("session.overlays.waiting_reconnect")
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.trigger_reconnect_from_overlay(cx);
                            })),
                    ),
            );
    }

    content = content.child(
        div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .pt_1()
            .child(div().flex().flex_wrap().items_center().gap_2().when(
                show_elevation_btn,
                |row| {
                    row.child(
                        Button::new("session-waiting-request-elevation")
                            .small()
                            .ghost()
                            .icon(IconName::Shield)
                            .disabled(elevation_pending)
                            .loading(elevation_pending)
                            .label(if elevation_pending {
                                crate::i18n::t("session.overlays.requesting_ellipsis")
                            } else {
                                crate::i18n::t("session.overlays.uipi_elevation_action")
                            })
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.request_remote_input_elevation(window, cx);
                            })),
                    )
                },
            ))
            .child(
                div().flex().items_center().gap_2().child(
                    Button::new("session-waiting-disconnect")
                        .small()
                        .ghost()
                        .label(crate::i18n::t("session.overlays.waiting_disconnect"))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.disconnect_session(WAITING_FIRST_FRAME_DISCONNECT_REASON, cx);
                        })),
                ),
            ),
    );

    div()
        .id("session-waiting-first-frame-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .p_4()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("session-waiting-card")
                .w(px(408.0))
                .max_w_full()
                .max_h_full()
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("session-waiting-card-scroll")
                        .min_h_0()
                        .max_h_full()
                        .overflow_y_scroll()
                        .rounded(theme.radius_panel)
                        .child(content),
                ),
        )
        .into_any_element()
}
