//! 远程桌面会话危险电源操作（重启/关机/锁屏/注销/安全组合键）二次确认模态覆盖层。
//!
//! 拆离自 `session/overlays.rs` 以保持单文件 `< 500` 行高内聚：
//! 严禁点击背景遮罩误关闭弹窗，提供右上角 `X` 关闭按钮、`Escape` 键及明确「取消 / 确认」按钮。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_session_core::RemotePowerAction;

use crate::{session::RemoteSessionView, theme::ThemeTokens};

/// 渲染会话窗口内危险电源操作（重启/关机）二次确认弹层，确认后才向远端下发真实指令。
///
/// 设计原因与约束：电源动作具有破坏性或中断会话后果，点击背景遮罩不自动关闭，确认或取消后均归还画布焦点与系统输入钩子。
pub fn render_power_confirm_overlay(
    view: &RemoteSessionView,
    action: RemotePowerAction,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let device_name = view.device_name.clone();
    let (title, body, confirm_label, sent_msg) = match action {
        RemotePowerAction::Restart => (
            crate::i18n::t("session.overlays.power_restart_title"),
            crate::i18n::tf(
                "session.overlays.power_restart_body",
                &[("device", &device_name)],
            ),
            crate::i18n::t("session.overlays.power_restart_confirm"),
            crate::i18n::t("session.overlays.power_restart_sent"),
        ),
        RemotePowerAction::Shutdown => (
            crate::i18n::t("session.overlays.power_shutdown_title"),
            crate::i18n::tf(
                "session.overlays.power_shutdown_body",
                &[("device", &device_name)],
            ),
            crate::i18n::t("session.overlays.power_shutdown_confirm"),
            crate::i18n::t("session.overlays.power_shutdown_sent"),
        ),
        RemotePowerAction::LockScreen => (
            crate::i18n::t("session.overlays.power_lock_title"),
            crate::i18n::tf(
                "session.overlays.power_lock_body",
                &[("device", &device_name)],
            ),
            crate::i18n::t("session.overlays.power_lock_confirm"),
            crate::i18n::t("session.overlays.power_lock_sent"),
        ),
        RemotePowerAction::SignOut => (
            crate::i18n::t("session.overlays.power_signout_title"),
            crate::i18n::tf(
                "session.overlays.power_signout_body",
                &[("device", &device_name)],
            ),
            crate::i18n::t("session.overlays.power_signout_confirm"),
            crate::i18n::t("session.overlays.power_signout_sent"),
        ),
        RemotePowerAction::SendCtrlAltDel => (
            crate::i18n::t("session.overlays.power_cad_title"),
            crate::i18n::tf(
                "session.overlays.power_cad_body",
                &[("device", &device_name)],
            ),
            crate::i18n::t("session.overlays.power_cad_confirm"),
            crate::i18n::t("session.overlays.power_cad_sent"),
        ),
    };

    div()
        .id("session-power-confirm-backdrop")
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
                .id("session-power-confirm-card")
                .occlude()
                .w(px(388.0))
                .max_w_full()
                .max_h_full()
                .overflow_y_scroll()
                .p(px(18.0))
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
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .small()
                                        .text_color(theme.danger),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_heading)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(title),
                                ),
                        )
                        .child(
                            Button::new("session-power-close-btn")
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .tooltip(crate::i18n::t("session.overlays.power_close_tip"))
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.pending_power_confirm = None;
                                    view.restore_canvas_capture_state(window, cx);
                                    cx.stop_propagation();
                                })),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(body),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("session-power-cancel")
                                .small()
                                .label(crate::i18n::t("session.overlays.cancel"))
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.pending_power_confirm = None;
                                    view.restore_canvas_capture_state(window, cx);
                                })),
                        )
                        .child(
                            Button::new("session-power-confirm")
                                .danger()
                                .small()
                                .label(confirm_label)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.execute_confirmed_power_action(
                                        action, sent_msg, window, cx,
                                    );
                                })),
                        ),
                ),
        )
        .into_any_element()
}
