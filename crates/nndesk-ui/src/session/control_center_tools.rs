//! 控制中心「工具」分页：2×2 常用工具快捷磁贴（文件传输 / 远程终端 / 端口映射 / 截取画面）、
//! 操控与外设（观看模式 / 游戏锁鼠 / 双向剪贴板 / 透传系统快捷键 / 光标模式三段直选 / 快捷键设置）、
//! 调试诊断与独立危险电源维护区（重启远端 / 关闭远端）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, MouseButton, SharedString, assets::IconName, component::Icon, div,
    prelude::*, px,
};
use nndesk_domain::{AccessMode, CursorMode};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center_kit::{
            AppleSwitchRowSpec, AppleToolTileSpec, apple_group_card,
            apple_section_header, apple_segment_item, apple_segmented_trough, apple_switch_row,
            apple_tool_tile,
        },
        input_bridge::{LocalShortcutAction, format_local_shortcut},
    },
    theme::ThemeTokens,
};

/// 渲染控制中心「工具」分页。
pub(crate) fn render_tools_tab(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(render_quick_tools_grid(view, theme, cx))
        .child(render_peripherals_card(view, theme, cx))
        .child(super::control_center_tools_debug::render_debug_and_power_card(view, theme, cx))
        .into_any_element()
}

/// 渲染 2×2 常用工具快捷磁贴网格（文件传输 / 远程终端 / 端口映射 / 截取画面）。
fn render_quick_tools_grid(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let term_cap = view.feature_capability(SessionFeature::RemoteTerminal);
    let term_reason = term_cap.disabled_reason.clone().unwrap_or_else(|| {
        crate::i18n::t("session.control_center.tools_terminal_unsupported").to_owned()
    });
    let term_tip = SharedString::from(term_reason.clone());
    let term_sc = format_local_shortcut(LocalShortcutAction::OpenRemoteTerminal);

    apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.tools_quick_header"),
            None,
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(apple_tool_tile(
                    AppleToolTileSpec {
                        id: "cc-tool-files",
                        icon: IconName::FolderOpen,
                        label: crate::i18n::t("session.control_center.tools_files"),
                        shortcut: None,
                        active: false,
                        disabled: false,
                        disabled_tip: None,
                    },
                    theme,
                    cx.listener(
                        |view, _, window, cx| match view.bridge.open_file_transfer() {
                            Ok(()) => {
                                view.close_control_center(cx);
                                view.reset_os_input_hooks();
                                view.show_banner_note(
                                    crate::i18n::t("session.control_center.tools_files_opened"),
                                    cx,
                                );
                            }
                            Err(err) => {
                                view.close_control_center_with_focus(window, cx);
                                view.show_error_banner(err, cx);
                            }
                        },
                    ),
                ))
                .child(apple_tool_tile(
                    AppleToolTileSpec {
                        id: "cc-tool-terminal",
                        icon: IconName::SquareTerminal,
                        label: crate::i18n::t("session.control_center.tools_terminal"),
                        shortcut: Some(term_sc),
                        active: false,
                        disabled: !term_cap.enabled,
                        disabled_tip: Some(term_tip),
                    },
                    theme,
                    cx.listener(move |view, _, window, cx| {
                        if term_cap.enabled {
                            view.open_remote_terminal_window(Some(window), cx);
                        } else {
                            view.show_banner_with_tone(BannerTone::Info, term_reason.clone(), cx);
                        }
                    }),
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(apple_tool_tile(
                    AppleToolTileSpec {
                        id: "cc-tool-port-forward",
                        icon: IconName::Network,
                        label: crate::i18n::t("session.control_center.tools_port_forward"),
                        shortcut: None,
                        active: view.port_forward_modal_open,
                        disabled: false,
                        disabled_tip: None,
                    },
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.open_session_port_forward_modal(window, cx);
                    }),
                ))
                .child(apple_tool_tile(
                    AppleToolTileSpec {
                        id: "cc-tool-screenshot",
                        icon: IconName::Image,
                        label: crate::i18n::t("session.control_center.tools_screenshot"),
                        shortcut: None,
                        active: false,
                        disabled: false,
                        disabled_tip: None,
                    },
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.close_control_center_with_focus(window, cx);
                        match view.bridge.capture_screenshot() {
                            Ok(msg) => view.show_banner_note(msg, cx),
                            Err(err) => view.show_error_banner(err, cx),
                        }
                    }),
                )),
        )
        .into_any_element()
}

/// 渲染「操控与外设」卡片（观看模式 / 相对锁鼠 / 高刷游戏模式 / 双向剪贴板 / 透传系统快捷键 / 光标模式三段 / 快捷键设置）。
fn render_peripherals_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let profile = &view.snapshot.profile;
    let is_view_only = view.snapshot.access_mode == AccessMode::ViewOnly;
    let game_locked = profile.cursor_mode == CursorMode::GameRelativeLocked;
    let clip_cap = view.feature_capability(SessionFeature::Clipboard);
    let clip_reason = clip_cap.disabled_reason.clone().unwrap_or_else(|| {
        crate::i18n::t("session.control_center.tools_clipboard_unsupported").to_owned()
    });
    let syskeys_supported = cfg!(windows);
    let confinement_supported = view.bridge.supports_window_cursor_confinement();
    let active_mouse_mode = if game_locked {
        view.preferred_desktop_cursor_mode
    } else {
        profile.cursor_mode
    };

    // 当用户请求本地光标但被控端仅支持画面内嵌光标时，表面简洁的非侵入式中文状态提示。
    let cursor_fallback_note = crate::session::cursor_presentation::format_cursor_fallback_note(
        active_mouse_mode,
        view.cursor_snapshot.fallback_reason,
        view.cursor_snapshot.capture_mode,
    );

    let mouse_trough = apple_segmented_trough(theme)
        .child(apple_segment_item(
            "cc-mouse-auto",
            crate::i18n::t("session.control_center.tools_cursor_auto"),
            active_mouse_mode == CursorMode::Smart,
            false,
            theme,
            cx.listener(|view, _, window, cx| {
                view.set_desktop_pointer_mode(CursorMode::Smart, Some(window), cx);
            }),
        ))
        .child(apple_segment_item(
            "cc-mouse-remote",
            crate::i18n::t("session.control_center.tools_cursor_remote"),
            active_mouse_mode == CursorMode::RemoteRendered,
            false,
            theme,
            cx.listener(|view, _, window, cx| {
                view.set_desktop_pointer_mode(CursorMode::RemoteRendered, Some(window), cx);
            }),
        ))
        .child(apple_segment_item(
            "cc-mouse-local",
            crate::i18n::t("session.control_center.tools_cursor_local"),
            matches!(
                active_mouse_mode,
                CursorMode::DesktopLocal | CursorMode::GameRelativeLocked
            ),
            false,
            theme,
            cx.listener(|view, _, window, cx| {
                view.set_desktop_pointer_mode(CursorMode::DesktopLocal, Some(window), cx);
            }),
        ));

    apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.tools_peripherals_header"),
            None,
        ))
        .when_some(cursor_fallback_note, |card, note| {
            card.child(
                div()
                    .px(px(12.0))
                    .pb(px(6.0))
                    .text_size(px(11.0))
                    .text_color(theme.muted)
                    .child(SharedString::from(note)),
            )
        })
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-viewonly",
                label: SharedString::from(crate::i18n::t("session.control_center.tools_view_only")),
                subtitle: Some(SharedString::from(crate::i18n::tf(
                    "session.control_center.tools_view_only_desc",
                    &[(
                        "shortcut",
                        format_local_shortcut(LocalShortcutAction::ToggleViewOnly),
                    )],
                ))),
                checked: is_view_only,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_view_only_mode(Some(window), cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-game-lock",
                label: SharedString::from(crate::i18n::t("session.control_center.tools_game_lock")),
                subtitle: Some(SharedString::from(crate::i18n::tf(
                    "session.control_center.tools_game_lock_desc",
                    &[(
                        "shortcut",
                        format_local_shortcut(LocalShortcutAction::ToggleCursorMode),
                    )],
                ))),
                checked: game_locked,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_game_pointer_lock(Some(window), cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-window-input-lock",
                label: SharedString::from(crate::i18n::t(
                    "session.control_center.tools_window_input_lock",
                )),
                subtitle: Some(SharedString::from(if confinement_supported {
                    crate::i18n::tf(
                        "session.control_center.tools_window_input_lock_desc",
                        &[(
                            "shortcut",
                            format_local_shortcut(LocalShortcutAction::ToggleWindowInputLock),
                        )],
                    )
                } else {
                    crate::i18n::t("session.control_center.tools_window_input_lock_win_only_desc")
                        .to_owned()
                })),
                checked: confinement_supported && view.window_input_lock,
                disabled: !confinement_supported,
                disabled_badge: (!confinement_supported)
                    .then(|| crate::i18n::t("session.control_center.badge_windows_only")),
            },
            theme,
            cx.listener(|view, _, window, cx| {
                let was_locked = view.window_input_lock;
                view.toggle_window_input_lock(Some(window), cx);
                // 开启桌面围栏后立即收起控制中心并聚焦画布，避免菜单仍遮挡且围栏延迟生效。
                if !was_locked && view.window_input_lock {
                    view.close_control_center_with_focus(window, cx);
                }
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::t("session.actions.window_input_lock_win_only"),
                    cx,
                );
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-auto-lock-fs",
                label: SharedString::from(crate::i18n::t(
                    "session.control_center.tools_auto_lock_fullscreen",
                )),
                subtitle: Some(SharedString::from(crate::i18n::t(
                    "session.control_center.tools_auto_lock_fullscreen_desc",
                ))),
                checked: confinement_supported && view.auto_lock_input_in_fullscreen,
                disabled: !confinement_supported,
                disabled_badge: (!confinement_supported)
                    .then(|| crate::i18n::t("session.control_center.badge_windows_only")),
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_auto_lock_input_in_fullscreen(Some(window), cx);
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::t("session.actions.window_input_lock_win_only"),
                    cx,
                );
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-game-mode",
                label: SharedString::from(crate::i18n::t("session.control_center.tools_game_mode")),
                subtitle: Some(SharedString::from(crate::i18n::t(
                    "session.control_center.tools_game_mode_desc",
                ))),
                checked: view.game_mode_active,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.toggle_game_mode(Some(window), cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-clipboard",
                label: SharedString::from(crate::i18n::t("session.control_center.tools_clipboard")),
                subtitle: None,
                checked: profile.clipboard_sync,
                disabled: !clip_cap.enabled,
                disabled_badge: (!clip_cap.enabled).then(|| clip_cap.badge_or_default()),
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                let mut next = view.snapshot.profile.clone();
                next.clipboard_sync = *checked;
                view.apply_profile_with_note(
                    next,
                    if *checked {
                        crate::i18n::t("session.control_center.tools_clipboard_enabled")
                    } else {
                        crate::i18n::t("session.control_center.tools_clipboard_disabled")
                    },
                    cx,
                );
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, clip_reason.clone(), cx);
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-tool-syskeys",
                label: SharedString::from(crate::i18n::t("session.control_center.tools_syskeys")),
                subtitle: Some(SharedString::from(if syskeys_supported {
                    crate::i18n::t("session.control_center.tools_syskeys_desc")
                } else {
                    crate::i18n::t("session.control_center.tools_syskeys_win_only_desc")
                })),
                checked: syskeys_supported && view.capture_system_combos,
                disabled: !syskeys_supported,
                disabled_badge: (!syskeys_supported)
                    .then(|| crate::i18n::t("session.control_center.badge_windows_only")),
            },
            theme,
            cx.listener(|view, _, window, cx| {
                if cfg!(windows) {
                    view.toggle_capture_system_combos(Some(window), cx);
                }
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::t("session.control_center.tools_syskeys_unsupported_toast"),
                    cx,
                );
            }))),
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .pt(px(2.0))
                .child(apple_section_header(
                    theme,
                    crate::i18n::t("session.control_center.tools_cursor_mode_header"),
                    None,
                ))
                .child(mouse_trough),
        )
        .child(
            div()
                .id("cc-tool-shortcut-settings")
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .flex()
                .items_center()
                .justify_between()
                .cursor_pointer()
                .text_size(px(12.0))
                .text_color(theme.foreground)
                .hover(move |s| s.bg(theme.hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.open_shortcut_settings_from_menu(window, cx);
                }))
                .child(crate::i18n::t(
                    "session.control_center.tools_shortcut_settings",
                ))
                .child(
                    Icon::new(IconName::ChevronRight)
                        .size(px(13.0))
                        .text_color(theme.subtle),
                ),
        )
        .into_any_element()
}

