//! 控制中心左侧二级级联子菜单分发器与窗口、声音、安全子菜单面板。
//!
//! 显示器、画质与外设/工具/更多子菜单分别拆至 `control_center_display.rs`、
//! `control_center_quality.rs` 与 `control_center_tools.rs`；全部能力敏感项均经能力矩阵门控。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString,
    assets::IconName,
    component::{Disableable as _, Icon, switch::Switch, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_domain::PrivacyScreenMode;

use crate::{
    session::{
        RemoteSessionView,
        capabilities::SessionFeature,
        control_center::ControlCenterEntry,
        control_center_display::render_display_submenu,
        control_center_quality::{compact_pill, render_quality_submenu},
        control_center_tools::{
            render_more_submenu, render_peripherals_submenu, render_tools_submenu,
        },
        input_bridge::{LocalShortcutAction, format_local_shortcut},
        video_canvas::ScaleMode,
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            popup_divider, popup_surface, submenu_group_title, submenu_option_row,
            submenu_option_row_disabled,
        },
    },
};

/// 窗口不透明度快捷档位（百分比）。
const OPACITY_STEPS: [u8; 4] = [100, 90, 80, 70];

/// 音量视觉条可点击分段（10%、20% … 100%）。
const VOLUME_BAR_SEGMENTS: [u8; 10] = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100];

/// 根据选中的主菜单条目渲染对应的左侧二级级联子菜单，并按视口剩余高度施加动态最大高度与纵向滚动。
pub fn render_submenu(
    view: &RemoteSessionView,
    entry: ControlCenterEntry,
    max_height: gpui_kit::Pixels,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let width = match entry {
        ControlCenterEntry::Quality | ControlCenterEntry::Security => px(276.0),
        ControlCenterEntry::VirtualDisplay | ControlCenterEntry::Peripherals => px(264.0),
        _ => theme.metrics.cc_submenu_width,
    };
    let submenu_id = match entry {
        ControlCenterEntry::VirtualDisplay => "cc-submenu-display",
        ControlCenterEntry::Quality => "cc-submenu-quality",
        ControlCenterEntry::Window => "cc-submenu-window",
        ControlCenterEntry::Audio => "cc-submenu-audio",
        ControlCenterEntry::Security => "cc-submenu-security",
        ControlCenterEntry::Peripherals => "cc-submenu-peripherals",
        ControlCenterEntry::Tools => "cc-submenu-tools",
        ControlCenterEntry::More => "cc-submenu-more",
        ControlCenterEntry::NextDisplay
        | ControlCenterEntry::Fullscreen
        | ControlCenterEntry::Disconnect => "cc-submenu-empty",
    };
    let mut panel = popup_surface(theme, width).p(px(8.0));
    let profile = &view.snapshot.profile;

    match entry {
        ControlCenterEntry::VirtualDisplay => {
            panel = render_display_submenu(panel, view, theme, cx);
        }
        ControlCenterEntry::Quality => {
            panel = render_quality_submenu(panel, view, profile, theme, cx);
        }
        ControlCenterEntry::Window => {
            panel = render_window_submenu(panel, view, theme, cx);
        }
        ControlCenterEntry::Audio => {
            panel = render_audio_submenu(panel, view, theme, cx);
        }
        ControlCenterEntry::Security => {
            panel = render_security_submenu(panel, view, theme, cx);
        }
        ControlCenterEntry::Peripherals => {
            panel = render_peripherals_submenu(panel, view, theme, cx);
        }
        ControlCenterEntry::Tools => {
            panel = render_tools_submenu(panel, view, theme, cx);
        }
        ControlCenterEntry::More => {
            panel = render_more_submenu(panel, view, theme, cx);
        }
        ControlCenterEntry::NextDisplay
        | ControlCenterEntry::Fullscreen
        | ControlCenterEntry::Disconnect => {}
    }

    panel
        .id(submenu_id)
        .max_h(max_height)
        .overflow_y_scroll()
        .into_any_element()
}

/// 渲染`窗口`二级子菜单：画面缩放、小窗模式、窗口置顶与窗口不透明度。
fn render_window_submenu(
    panel: gpui_kit::Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let mini_label = format!(
        "小窗模式 ({})",
        format_local_shortcut(LocalShortcutAction::ToggleMiniWindow)
    );
    let current_opacity_pct = (view.window_opacity * 100.0).round() as u8;
    let mut opacity_row = div()
        .flex_shrink_0()
        .px(px(6.0))
        .pb(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0));
    for pct in OPACITY_STEPS {
        let id = match pct {
            100 => "sub-win-op-100",
            90 => "sub-win-op-90",
            80 => "sub-win-op-80",
            _ => "sub-win-op-70",
        };
        let label = match pct {
            100 => "100%",
            90 => "90%",
            80 => "80%",
            _ => "70%",
        };
        let target = f32::from(pct) / 100.0;
        opacity_row = opacity_row.child(compact_pill(
            id,
            label,
            current_opacity_pct == pct,
            theme,
            cx.listener(move |view, _, _, cx| {
                view.set_window_opacity(target, cx);
            }),
        ));
    }

    panel
        .child(submenu_group_title(theme, "画面比例"))
        .child(
            submenu_option_row(
                "sub-win-fit",
                theme,
                "自适应",
                view.scale_mode == ScaleMode::Fit,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.set_scale_mode(ScaleMode::Fit, Some(window), cx);
            })),
        )
        .child(
            submenu_option_row(
                "sub-win-native",
                theme,
                "实际大小 1:1",
                view.scale_mode == ScaleMode::NativeOneToOne,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.set_scale_mode(ScaleMode::NativeOneToOne, Some(window), cx);
            })),
        )
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "窗口形态"))
        .child(
            submenu_option_row(
                "sub-win-mini",
                theme,
                mini_label,
                view.mini_window_mode,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, _, cx| {
                view.toggle_mini_window_mode(cx);
            })),
        )
        .child(
            submenu_option_row("sub-win-top", theme, "窗口置顶", view.always_on_top, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, _, cx| {
                    view.toggle_always_on_top(cx);
                })),
        )
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "窗口不透明度"))
        .child(opacity_row)
}

/// 渲染`声音`二级子菜单：交互式音量调节条（`-` / 进度条 / `+` + 一键静音）与远端声音开关。
fn render_audio_submenu(
    mut panel: gpui_kit::Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let audio_cap = view.feature_capability(SessionFeature::SystemAudio);
    let audio_enabled = view.snapshot.profile.audio_enabled;
    let vol_pct = (view.audio_volume * 100.0).round().clamp(0.0, 100.0) as u8;
    let muted = !audio_enabled || vol_pct == 0;

    let mut segments = div()
        .flex_1()
        .flex()
        .items_center()
        .gap(px(2.0))
        .h(px(14.0));
    for step in VOLUME_BAR_SEGMENTS {
        let filled = !muted && vol_pct >= step;
        let target_vol = f32::from(step) / 100.0;
        let seg_id = SharedString::from(format!("sub-vol-seg-{step}"));
        segments = segments.child(
            div()
                .id(seg_id)
                .flex_1()
                .h(px(8.0))
                .rounded(px(2.0))
                .cursor_pointer()
                .bg(if filled {
                    theme.accent
                } else {
                    theme.border_strong
                })
                .hover(move |s| s.bg(theme.accent_hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.set_audio_volume(target_vol, cx);
                })),
        );
    }

    let volume_bar = div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(4.0))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.foreground)
                        .child("音量调节"),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .child(format!("{vol_pct}%")),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(icon_step_btn(
                    "sub-vol-mute-quick",
                    if muted {
                        IconName::VolumeX
                    } else {
                        IconName::Volume2
                    },
                    if muted {
                        "恢复声音"
                    } else {
                        "快速静音"
                    },
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.toggle_audio_mute_quick(cx);
                    }),
                ))
                .child(icon_step_btn(
                    "sub-vol-dec",
                    IconName::Minus,
                    "降低音量 10%",
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.set_audio_volume((view.audio_volume - 0.1).max(0.0), cx);
                    }),
                ))
                .child(segments)
                .child(icon_step_btn(
                    "sub-vol-inc",
                    IconName::Plus,
                    "提高音量 10%",
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.set_audio_volume((view.audio_volume + 0.1).min(1.0), cx);
                    }),
                )),
        );

    panel = panel
        .child(submenu_group_title(theme, "播放音量"))
        .child(volume_bar)
        .child(popup_divider(theme));

    if audio_cap.enabled {
        panel.child(submenu_switch_row(
            "sub-audio-remote",
            "远端声音开关",
            None,
            audio_enabled,
            false,
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_remote_audio_enabled(*checked, cx);
            }),
        ))
    } else {
        panel.child(submenu_option_row_disabled(
            "sub-audio-remote",
            theme,
            "远端声音开关",
            audio_cap
                .disabled_reason
                .unwrap_or_else(|| "远端未就绪音频采集".to_owned()),
        ))
    }
}

/// 渲染`安全`二级子菜单：断开自动锁屏、被控端静音运行、恢复声音设置、三态防窥模式、锁键鼠与 Ctrl+Alt+Del。
fn render_security_submenu(
    mut panel: gpui_kit::Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let privacy_cap = view.feature_capability(SessionFeature::PrivacyScreen);
    let mute_cap = view.feature_capability(SessionFeature::HostMute);
    let lock_cap = view.feature_capability(SessionFeature::LockRemoteInput);
    let cad_cap = view.feature_capability(SessionFeature::CtrlAltDel);

    let privacy_pending = view.control_ack.pending_privacy_screen.is_some();
    let mute_pending = view.control_ack.pending_host_mute.is_some();
    let lock_pending = view.control_ack.pending_remote_input_lock.is_some();
    let privacy_mode = view.control_ack.privacy_mode;

    panel = panel
        .child(submenu_group_title(theme, "会话安全策略"))
        .child(submenu_switch_row(
            "sub-sec-autolock",
            "远控结束后，被控端自动锁屏",
            None,
            view.lock_on_disconnect,
            false,
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_lock_on_disconnect(*checked, cx);
            }),
        ));

    panel = if mute_cap.enabled {
        panel.child(submenu_switch_row(
            "sub-sec-host-mute",
            "被控端静音运行",
            Some(if mute_pending {
                "正在等待被控端确认…"
            } else {
                "开启后被控端物理外放将静音，控制端仍可收听。"
            }),
            view.control_ack.host_muted,
            mute_pending,
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_host_muted(cx);
            }),
        ))
    } else {
        panel.child(submenu_option_row_disabled(
            "sub-sec-host-mute",
            theme,
            "被控端静音运行",
            mute_cap
                .disabled_reason
                .unwrap_or_else(|| "远端不支持静音外放".to_owned()),
        ))
    };

    panel = panel
        .child(submenu_switch_row(
            "sub-sec-restore-audio",
            "远控结束后，恢复被控端声音设置",
            None,
            view.control_ack.restore_host_audio,
            false,
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_restore_host_audio(*checked, cx);
            }),
        ))
        .child(popup_divider(theme))
        .child(submenu_group_title(
            theme,
            if privacy_pending {
                "被控端防窥模式（确认中…）"
            } else {
                "被控端防窥模式"
            },
        ));

    if privacy_cap.enabled {
        let privacy_options = [
            ("sub-sec-priv-off", "不开启", PrivacyScreenMode::Off),
            (
                "sub-sec-priv-curtain",
                "隐私屏保",
                PrivacyScreenMode::BlackoutCurtain,
            ),
            (
                "sub-sec-priv-poweroff",
                "关闭显示屏",
                PrivacyScreenMode::MonitorPowerOff,
            ),
        ];
        for (id, label, mode) in privacy_options {
            let row = submenu_option_row(id, theme, label, privacy_mode == mode, false)
                .when(privacy_pending, |r| r.opacity(0.55).cursor_not_allowed())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
            panel = panel.child(if privacy_pending {
                row
            } else {
                row.on_click(cx.listener(move |view, _, _, cx| {
                    view.set_privacy_mode(mode, cx);
                }))
            });
        }
    } else {
        let reason = privacy_cap
            .disabled_reason
            .unwrap_or_else(|| "远端不支持防窥模式".to_owned());
        panel = panel.child(submenu_option_row_disabled(
            "sub-sec-priv-disabled",
            theme,
            "隐私屏保 / 关闭显示屏",
            reason,
        ));
    }

    panel = panel.child(popup_divider(theme));
    panel = if lock_cap.enabled {
        let lock_label = if lock_pending {
            "锁定远端键鼠（确认中…）"
        } else {
            "锁定远端键鼠"
        };
        let row = submenu_option_row(
            "sub-sec-lock-input",
            theme,
            lock_label,
            view.control_ack.remote_input_locked,
            false,
        )
        .when(lock_pending, |r| r.opacity(0.55).cursor_not_allowed())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        panel.child(if lock_pending {
            row
        } else {
            row.on_click(cx.listener(|view, _, _, cx| {
                view.toggle_lock_remote_input(cx);
            }))
        })
    } else {
        panel.child(submenu_option_row_disabled(
            "sub-sec-lock-input",
            theme,
            "锁定远端键鼠",
            lock_cap
                .disabled_reason
                .unwrap_or_else(|| "远端不支持锁定键鼠".to_owned()),
        ))
    };

    let cad_label = format!(
        "发送 Ctrl+Alt+Del ({})",
        format_local_shortcut(LocalShortcutAction::SendCtrlAltDel)
    );
    if cad_cap.enabled {
        panel.child(
            submenu_option_row("sub-sec-cad", theme, cad_label, false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.send_ctrl_alt_del(Some(window), cx);
                })),
        )
    } else {
        panel.child(submenu_option_row_disabled(
            "sub-sec-cad",
            theme,
            "发送 Ctrl+Alt+Del",
            cad_cap
                .disabled_reason
                .unwrap_or_else(|| "远端不支持 Ctrl+Alt+Del".to_owned()),
        ))
    }
}

/// 渲染子菜单内带可选说明副标题的整行可点击 `Switch` 开关行（点行内任意位置均可切换，不再局限于微小滑块）。
pub(crate) fn submenu_switch_row(
    id: &'static str,
    label: &'static str,
    subtitle: Option<&'static str>,
    checked: bool,
    disabled: bool,
    theme: ThemeTokens,
    on_toggle: impl Fn(&bool, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let toggle_cb = std::rc::Rc::new(on_toggle);
    let row_cb = std::rc::Rc::clone(&toggle_cb);
    let next_checked = !checked;

    div()
        .id(SharedString::from(format!("{id}-row")))
        .flex_shrink_0()
        .px(px(8.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .when(disabled, |row| row.opacity(0.55))
        .when(!disabled, |row| {
            row.hover(move |style| style.bg(theme.hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    row_cb(&next_checked, window, cx);
                })
        })
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(theme.foreground)
                        .child(label),
                )
                .when_some(subtitle, |col, sub| {
                    col.child(div().text_size(px(11.0)).text_color(theme.muted).child(sub))
                }),
        )
        .child(
            div()
                .id(SharedString::from(format!("{id}-switch-host")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    Switch::new(SharedString::from(id))
                        .checked(checked)
                        .disabled(disabled)
                        .on_click(move |val, window, cx| {
                            toggle_cb(val, window, cx);
                        }),
                ),
        )
        .into_any_element()
}

/// 渲染音量条左右图标步进与快捷静音按钮。
fn icon_step_btn(
    id: &'static str,
    icon: IconName,
    tip: &'static str,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .w(px(22.0))
        .h(px(22.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(theme.muted)
        .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(Icon::new(icon).size(px(12.0)))
        .into_any_element()
}
