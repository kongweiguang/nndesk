//! 控制中心`外设`、`工具`与`更多`三个二级级联子菜单面板。
//!
//! 拆离自 `control_center_submenus.rs` 以保持单文件高内聚且精简可读；
//! 全部能力敏感项严格按 `HostPlatformCapabilities` 门控并附可读中文提示。
//!
//! @author kongweiguang

use gpui_kit::{Context, MouseButton, prelude::*, px};
use nndesk_application::{IdrReason, RemotePowerAction};
use nndesk_domain::{AccessMode, CursorMode};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::SessionFeature,
        control_center_submenus::submenu_switch_row,
        input_bridge::{LocalShortcutAction, format_local_shortcut},
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            popup_divider, submenu_group_title, submenu_option_row, submenu_option_row_disabled,
        },
    },
};

/// 渲染`外设`二级子菜单：键盘系统快捷键透传、鼠标模式、双向剪贴板与麦克风透传。
pub(crate) fn render_peripherals_submenu(
    mut panel: gpui_kit::Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let profile = &view.snapshot.profile;
    let clip_cap = view.feature_capability(SessionFeature::Clipboard);
    let mic_cap = view.feature_capability(SessionFeature::MicPassthrough);
    let mic_pending = view.control_ack.pending_mic_passthrough.is_some();
    let game_label = format!(
        "游戏相对锁鼠 ({})",
        format_local_shortcut(LocalShortcutAction::ToggleCursorMode)
    );

    panel = panel
        .child(submenu_group_title(theme, "键盘"))
        .child(submenu_switch_row(
            "sub-periph-syskeys",
            "发送系统快捷键到被控端",
            Some("开启时，Win / Alt+Tab 等系统快捷键将直接发往被控端。"),
            view.capture_system_combos,
            false,
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_capture_system_combos(Some(window), cx);
            }),
        ))
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "鼠标"))
        .child(
            submenu_option_row(
                "sub-periph-desktop",
                theme,
                "桌面模式（本地光标）",
                profile.cursor_mode == CursorMode::DesktopLocal,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.set_cursor_mode(CursorMode::DesktopLocal, Some(window), cx);
            })),
        )
        .child(
            submenu_option_row(
                "sub-periph-game",
                theme,
                game_label,
                profile.cursor_mode == CursorMode::GameRelativeLocked,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.set_cursor_mode(CursorMode::GameRelativeLocked, Some(window), cx);
            })),
        );

    panel = if clip_cap.enabled {
        panel.child(
            submenu_option_row(
                "sub-periph-clip",
                theme,
                "双向剪贴板同步",
                profile.clipboard_sync,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, _, cx| {
                let mut next = view.snapshot.profile.clone();
                next.clipboard_sync = !next.clipboard_sync;
                view.apply_profile(next, cx);
            })),
        )
    } else {
        panel.child(submenu_option_row_disabled(
            "sub-periph-clip",
            theme,
            "双向剪贴板同步",
            clip_cap
                .disabled_reason
                .unwrap_or_else(|| "远端未启用剪贴板同步".to_owned()),
        ))
    };

    panel = panel
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "麦克风"));

    if mic_cap.enabled {
        panel.child(submenu_switch_row(
            "sub-periph-mic",
            "开启麦克风",
            mic_pending.then_some("正在等待被控端确认…"),
            view.control_ack.mic_passthrough_enabled,
            mic_pending,
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_mic_passthrough(cx);
            }),
        ))
    } else {
        panel.child(submenu_option_row_disabled(
            "sub-periph-mic",
            theme,
            "开启麦克风",
            mic_cap
                .disabled_reason
                .unwrap_or_else(|| "远端未就绪虚拟麦克风".to_owned()),
        ))
    }
}

/// 渲染`工具`二级子菜单：文件传输、端口映射、远程游戏模式、截屏、强制刷新 (IDR) 与重启被控端。
pub(crate) fn render_tools_submenu(
    panel: gpui_kit::Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let game_mode_label = format!(
        "启用远程游戏模式 ({})",
        format_local_shortcut(LocalShortcutAction::ToggleGameMode)
    );
    panel
        .child(submenu_group_title(theme, "会话工具"))
        .child(
            submenu_option_row("sub-tool-files", theme, "文件传输", false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.close_control_center_with_focus(window, cx);
                    match view.bridge.open_file_transfer() {
                        Ok(()) => view.show_banner_note("已打开文件传输窗口", cx),
                        Err(err) => view.show_error_banner(err, cx),
                    }
                })),
        )
        .child(
            submenu_option_row("sub-tool-port", theme, "端口映射", false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.close_control_center_with_focus(window, cx);
                    match view.bridge.open_port_forward() {
                        Ok(()) => view.show_banner_note("已打开端口映射面板", cx),
                        Err(err) => view.show_error_banner(err, cx),
                    }
                })),
        )
        .child(
            submenu_option_row(
                "sub-tool-gamemode",
                theme,
                game_mode_label,
                view.game_mode_active,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.toggle_game_mode(Some(window), cx);
            })),
        )
        .child(popup_divider(theme))
        .child(
            submenu_option_row("sub-tool-shot", theme, "截屏", false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.close_control_center_with_focus(window, cx);
                    match view.bridge.capture_screenshot() {
                        Ok(msg) => view.show_banner_note(msg, cx),
                        Err(err) => view.show_error_banner(err, cx),
                    }
                })),
        )
        .child(
            submenu_option_row("sub-tool-idr", theme, "强制刷新画面 (IDR)", false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.close_control_center_with_focus(window, cx);
                    match view.bridge.request_idr(IdrReason::ManualRefresh) {
                        Ok(()) => view.show_banner_note("已发送强制关键帧 (IDR) 请求", cx),
                        Err(err) => view.show_error_banner(err, cx),
                    }
                })),
        )
        .child(popup_divider(theme))
        .child(
            submenu_option_row("sub-tool-restart", theme, "重启被控端…", false, false)
                .text_color(theme.danger)
                .hover(move |style| style.bg(theme.danger_hover).text_color(theme.danger))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.open_power_confirm(RemotePowerAction::Restart, window, cx);
                })),
        )
}

/// 渲染`更多`二级子菜单：网络状态 HUD、全屏隐藏悬浮条、观看模式、关闭远端设备与导出诊断日志。
pub(crate) fn render_more_submenu(
    panel: gpui_kit::Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let hud_label = format!(
        "显示网络状态 ({})",
        format_local_shortcut(LocalShortcutAction::ToggleTelemetryHud)
    );
    let is_view_only = view.snapshot.access_mode == AccessMode::ViewOnly;
    let strip_hidden = view.fullscreen_hud.is_trigger_strip_hidden();

    panel
        .child(submenu_group_title(theme, "显示与模式"))
        .child(
            submenu_option_row("sub-more-hud", theme, hud_label, view.hud_visible, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, _, cx| {
                    view.toggle_telemetry_hud(cx);
                })),
        )
        .child(
            submenu_option_row(
                "sub-more-hide-fs-bar",
                theme,
                "全屏状态隐藏悬浮条",
                strip_hidden,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, _, cx| {
                let hidden = view.fullscreen_hud.toggle_hide_trigger_strip();
                view.show_banner_note(
                    if hidden {
                        "全屏收起时将隐藏顶部悬浮条（悬停顶边或按快捷键仍可唤出）"
                    } else {
                        "已恢复显示全屏顶部悬浮条"
                    },
                    cx,
                );
            })),
        )
        .child(
            submenu_option_row("sub-more-viewonly", theme, "观看模式", is_view_only, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.toggle_view_only_mode(Some(window), cx);
                })),
        )
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "设备维护"))
        .child(
            submenu_option_row("sub-more-shutdown", theme, "关闭远端设备…", false, false)
                .text_color(theme.danger)
                .hover(move |style| style.bg(theme.danger_hover).text_color(theme.danger))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.open_power_confirm(RemotePowerAction::Shutdown, window, cx);
                })),
        )
        .child(
            submenu_option_row("sub-more-diag", theme, "导出诊断日志", false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.close_control_center_with_focus(window, cx);
                    match view.bridge.export_diagnostics() {
                        Ok(msg) => view.show_banner_note(msg, cx),
                        Err(err) => view.show_error_banner(err, cx),
                    }
                })),
        )
        .pb(px(2.0))
}
