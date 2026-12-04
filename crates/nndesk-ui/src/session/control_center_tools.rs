//! 控制中心`外设`、`工具`、`更多`三个二级子菜单与`鼠标模式 ›`三级飞出面板。
//!
//! 1:1 复刻 UU 远程：
//! - `外设 ›`：键盘（发送系统快捷键到被控端 + 配置快捷键）| 鼠标（鼠标模式 › 三态 + 锁定游戏鼠标）| 剪贴板 | 麦克风（开启麦克风 + 设备选择）
//! - `工具 ›`：文件传输、远程终端 (Ctrl+Alt+T)、端口映射 | 启用观看模式 (Alt+Shift+V)、截屏、刷新画面
//! - `更多 ›`：显示网络状态 (Ctrl+Alt+H)、全屏状态隐藏悬浮球 (Ctrl+Alt+G) | 重启被控端… / 关闭被控端… / 导出诊断日志
//!
//! @author kongweiguang

use gpui_kit::{Context, Div, MouseButton, SharedString, prelude::*, px};
use nndesk_application::{IdrReason, RemotePowerAction};
use nndesk_domain::{AccessMode, CursorMode};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center::ControlCenterFlyout,
        input_bridge::{LocalShortcutAction, format_local_shortcut},
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            PopupSwitchRowSpec, popup_divider, popup_switch_row, submenu_cascade_row,
            submenu_group_title, submenu_option_row, submenu_option_row_danger,
            submenu_option_row_disabled,
        },
    },
};

/// 渲染`外设`二级子菜单。
pub(crate) fn render_peripherals_submenu(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let profile = &view.snapshot.profile;
    let clip_cap = view.feature_capability(SessionFeature::Clipboard);
    let mic_cap = view.feature_capability(SessionFeature::MicPassthrough);
    let mic_pending = view.control_ack.pending_mic_passthrough.is_some();
    let game_locked = profile.cursor_mode == CursorMode::GameRelativeLocked;
    let game_label = format!(
        "锁定游戏鼠标 ({})",
        format_local_shortcut(LocalShortcutAction::ToggleCursorMode)
    );
    let mouse_flyout_open = view.control_center.open_flyout == Some(ControlCenterFlyout::MouseMode);
    let active_mouse_mode = if game_locked {
        view.preferred_desktop_cursor_mode
    } else {
        profile.cursor_mode
    };
    let mouse_summary = match active_mouse_mode {
        CursorMode::Smart => "智能鼠标",
        CursorMode::RemoteRendered => "被控端鼠标",
        CursorMode::DesktopLocal | CursorMode::GameRelativeLocked => "主控端鼠标",
    };

    panel = panel
        .child(submenu_group_title(theme, "键盘"))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-periph-syskeys",
                label: SharedString::from("发送系统快捷键到被控端"),
                subtitle: Some(SharedString::from(
                    "开启时，Win / Alt+Tab 等系统快捷键将直接发往被控端",
                )),
                checked: view.capture_system_combos,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_capture_system_combos(Some(window), cx);
            }),
            None,
        ))
        .child(
            submenu_option_row("sub-periph-key-cfg", theme, "配置快捷键", false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.open_shortcut_settings_from_menu(window, cx);
                })),
        )
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "鼠标"))
        .child(
            submenu_cascade_row(
                "sub-periph-mouse-mode",
                theme,
                "鼠标模式",
                Some(SharedString::from(mouse_summary)),
                mouse_flyout_open,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                if *hovered
                    && view
                        .control_center
                        .set_open_flyout(Some(ControlCenterFlyout::MouseMode))
                {
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|view, _, _, cx| {
                view.control_center
                    .set_open_flyout(Some(ControlCenterFlyout::MouseMode));
                cx.notify();
            })),
        )
        .child(
            submenu_option_row("sub-periph-game", theme, game_label, game_locked, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.toggle_game_pointer_lock(Some(window), cx);
                })),
        )
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "剪贴板"));

    panel = if clip_cap.enabled {
        panel.child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-periph-clip",
                label: SharedString::from("双向剪贴板同步"),
                subtitle: None,
                checked: profile.clipboard_sync,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                let mut next = view.snapshot.profile.clone();
                next.clipboard_sync = *checked;
                view.apply_profile_with_note(
                    next,
                    if *checked {
                        "已开启双向剪贴板同步"
                    } else {
                        "已关闭双向剪贴板同步"
                    },
                    cx,
                );
            }),
            None,
        ))
    } else {
        let reason = clip_cap
            .disabled_reason
            .unwrap_or_else(|| "远端未启用剪贴板同步".to_owned());
        panel.child(submenu_option_row_disabled(
            "sub-periph-clip",
            theme,
            "双向剪贴板同步",
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ))
    };

    panel = panel
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "麦克风"));

    panel = if mic_cap.enabled {
        panel.child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-periph-mic",
                label: SharedString::from("开启麦克风"),
                subtitle: mic_pending.then(|| SharedString::from("正在等待被控端确认…")),
                checked: view.control_ack.mic_passthrough_enabled,
                disabled: mic_pending,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_mic_passthrough(cx);
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, "正在等待被控端确认麦克风透传…", cx);
            }))),
        ))
    } else {
        let reason = mic_cap
            .disabled_reason
            .unwrap_or_else(|| "远端未就绪虚拟麦克风".to_owned());
        panel.child(submenu_option_row_disabled(
            "sub-periph-mic",
            theme,
            "开启麦克风",
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ))
    };

    let input_devices = view.bridge.audio_input_devices();
    let selected_in = view
        .selected_input_device
        .as_deref()
        .filter(|s| !s.is_empty());
    for (idx, dev) in input_devices.into_iter().enumerate() {
        let is_default_item = dev.id.is_empty() || dev.id == "default";
        let checked = match selected_in {
            None => is_default_item || (idx == 0 && dev.is_default),
            Some(sel) => dev.id == sel,
        };
        let target_id = (!is_default_item).then(|| dev.id.clone());
        let dev_name = dev.name.clone();
        let row_id = SharedString::from(format!("sub-mic-in-{idx}"));
        panel = panel.child(
            submenu_option_row(row_id, theme, dev.name, checked, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.select_audio_input_device(target_id.clone(), &dev_name, cx);
                })),
        );
    }

    panel
}

/// 渲染`鼠标模式 ›`三级飞出面板（`智能鼠标 / 使用被控端鼠标 / 使用主控端鼠标`）。
pub(crate) fn render_mouse_mode_flyout(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let active = if view.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked {
        view.preferred_desktop_cursor_mode
    } else {
        view.snapshot.profile.cursor_mode
    };
    let modes = [
        ("flyout-mouse-smart", "智能鼠标", CursorMode::Smart),
        (
            "flyout-mouse-remote",
            "使用被控端鼠标",
            CursorMode::RemoteRendered,
        ),
        (
            "flyout-mouse-local",
            "使用主控端鼠标",
            CursorMode::DesktopLocal,
        ),
    ];

    panel = panel.child(submenu_group_title(theme, "桌面光标渲染策略"));
    for (id, label, mode) in modes {
        panel = panel.child(
            submenu_option_row(id, theme, label, active == mode, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.set_desktop_pointer_mode(mode, Some(window), cx);
                })),
        );
    }
    panel
}

/// 渲染`工具`二级子菜单：`文件传输、远程终端 (Ctrl+Alt+T)、端口映射 | 启用观看模式 (Alt+Shift+V)、截屏、刷新画面`。
pub(crate) fn render_tools_submenu(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let term_cap = view.feature_capability(SessionFeature::RemoteTerminal);
    let term_label = format!(
        "远程终端 ({})",
        format_local_shortcut(LocalShortcutAction::OpenRemoteTerminal)
    );
    let view_only_label = format!(
        "启用观看模式 ({})",
        format_local_shortcut(LocalShortcutAction::ToggleViewOnly)
    );
    let is_view_only = view.snapshot.access_mode == AccessMode::ViewOnly;

    panel = panel.child(submenu_group_title(theme, "会话工具")).child(
        submenu_option_row("sub-tool-files", theme, "文件传输", false, false)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, _, cx| {
                view.close_control_center(cx);
                view.reset_os_input_hooks();
                match view.bridge.open_file_transfer() {
                    Ok(()) => view.show_banner_note("已打开文件传输窗口", cx),
                    Err(err) => view.show_error_banner(err, cx),
                }
            })),
    );

    panel = if term_cap.enabled {
        panel.child(
            submenu_option_row("sub-tool-terminal", theme, term_label, false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.open_remote_terminal_window(Some(window), cx);
                })),
        )
    } else {
        let reason = term_cap
            .disabled_reason
            .unwrap_or_else(|| "被控端暂不支持远程终端".to_owned());
        panel.child(submenu_option_row_disabled(
            "sub-tool-terminal",
            theme,
            term_label,
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ))
    };

    panel
        .child(
            submenu_option_row("sub-tool-port", theme, "端口映射", false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, _, cx| {
                    view.close_control_center(cx);
                    view.reset_os_input_hooks();
                    match view.bridge.open_port_forward() {
                        Ok(()) => view.show_banner_note("已打开端口映射面板", cx),
                        Err(err) => view.show_error_banner(err, cx),
                    }
                })),
        )
        .child(popup_divider(theme))
        .child(
            submenu_option_row(
                "sub-tool-viewonly",
                theme,
                view_only_label,
                is_view_only,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.toggle_view_only_mode(Some(window), cx);
            })),
        )
        .child(
            submenu_option_row(
                "sub-tool-gamemode",
                theme,
                "启用远程游戏模式",
                view.game_mode_active,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.toggle_game_mode(Some(window), cx);
            })),
        )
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
            submenu_option_row("sub-tool-idr", theme, "刷新画面", false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.close_control_center_with_focus(window, cx);
                    match view.bridge.request_idr(IdrReason::ManualRefresh) {
                        Ok(()) => view.show_banner_note("已请求刷新远端关键帧画面", cx),
                        Err(err) => view.show_error_banner(err, cx),
                    }
                })),
        )
}

/// 渲染`更多`二级子菜单：`显示网络状态 (Ctrl+Alt+H)`、`全屏状态隐藏悬浮球 (Ctrl+Alt+G)`、`重启被控端…`、`关闭被控端…`、`导出诊断日志`。
pub(crate) fn render_more_submenu(
    panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let hud_label = format!(
        "显示网络状态 ({})",
        format_local_shortcut(LocalShortcutAction::ToggleTelemetryHud)
    );
    let hide_strip_label = format!(
        "全屏状态隐藏悬浮球 ({})",
        format_local_shortcut(LocalShortcutAction::ToggleHideFullscreenStrip)
    );
    let strip_hidden = view.fullscreen_hud.is_trigger_strip_hidden();

    panel
        .child(submenu_group_title(theme, "显示与悬浮球"))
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
                hide_strip_label,
                strip_hidden,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, _, cx| {
                view.toggle_hide_fullscreen_strip(cx);
            })),
        )
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "设备维护"))
        .child(
            submenu_option_row_danger("sub-more-restart", theme, "重启被控端…")
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.open_power_confirm(RemotePowerAction::Restart, window, cx);
                })),
        )
        .child(
            submenu_option_row_danger("sub-more-shutdown", theme, "关闭被控端…")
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
