//! 控制中心「工具」分页调试与危险电源卡片（自 `control_center_tools.rs` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, SharedString, assets::IconName, div,
    prelude::*, px,
};
use nndesk_application::{IdrReason, RemotePowerAction};

use crate::{
    session::{
        RemoteSessionView,
        control_center_kit::{
            AppleSwitchRowSpec, apple_action_button, apple_group_card,
            apple_section_header, apple_switch_row,
        },
        input_bridge::{LocalShortcutAction, format_local_shortcut},
    },
    theme::ThemeTokens,
};


/// 渲染「调试与电源」卡片（性能监控浮窗 / 隐藏全屏顶部提示条 / 刷新画面 / 导出诊断日志 + 独立分隔危险电源操作）。
pub(super) fn render_debug_and_power_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let hud_sc = format_local_shortcut(LocalShortcutAction::ToggleTelemetryHud);
    let strip_sc = format_local_shortcut(LocalShortcutAction::ToggleHideFullscreenStrip);
    let strip_hidden = view.fullscreen_hud.is_trigger_strip_hidden();

    apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.tools_debug_power_header"),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-debug-hud",
                label: SharedString::from(crate::i18n::t("session.control_center.tools_hud")),
                subtitle: Some(SharedString::from(crate::i18n::tf(
                    "session.network.shortcut_subtitle",
                    &[("shortcut", hud_sc)],
                ))),
                checked: view.hud_visible,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_telemetry_hud(cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-debug-hide-fs-strip",
                label: SharedString::from(crate::i18n::t(
                    "session.control_center.tools_hide_fs_strip",
                )),
                subtitle: Some(SharedString::from(crate::i18n::tf(
                    "session.network.shortcut_subtitle",
                    &[("shortcut", strip_sc)],
                ))),
                checked: strip_hidden,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_hide_fullscreen_strip(cx);
            }),
            None,
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .pt(px(2.0))
                .child(div().flex_1().child(apple_action_button(
                    "cc-debug-refresh-idr",
                    Some(IconName::RefreshCw),
                    crate::i18n::t("session.control_center.tools_refresh_frame"),
                    false,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.close_control_center_with_focus(window, cx);
                        match view.bridge.request_idr(IdrReason::ManualRefresh) {
                            Ok(()) => view.show_banner_note(
                                crate::i18n::t("session.control_center.tools_refresh_sent"),
                                cx,
                            ),
                            Err(err) => view.show_error_banner(err, cx),
                        }
                    }),
                )))
                .child(div().flex_1().child(apple_action_button(
                    "cc-debug-export-diag",
                    Some(IconName::FileText),
                    crate::i18n::t("session.control_center.tools_export_diag"),
                    false,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.close_control_center_with_focus(window, cx);
                        match view.bridge.export_diagnostics() {
                            Ok(msg) => view.show_banner_note(msg, cx),
                            Err(err) => view.show_error_banner(err, cx),
                        }
                    }),
                ))),
        )
        .child(
            div()
                .pt(px(8.0))
                .mt(px(2.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(div().flex_1().child(apple_action_button(
                    "cc-power-restart",
                    Some(IconName::RotateCw),
                    crate::i18n::t("session.control_center.tools_restart_remote"),
                    true,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.open_power_confirm(RemotePowerAction::Restart, window, cx);
                    }),
                )))
                .child(div().flex_1().child(apple_action_button(
                    "cc-power-shutdown",
                    Some(IconName::Power),
                    crate::i18n::t("session.control_center.tools_shutdown_remote"),
                    true,
                    false,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.open_power_confirm(RemotePowerAction::Shutdown, window, cx);
                    }),
                ))),
        )
        .into_any_element()
}
