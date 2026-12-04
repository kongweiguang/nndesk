//! 控制中心二级级联子菜单与三级飞出面板分发器，以及`窗口`、`声音`子菜单实现。
//!
//! 1:1 复刻 UU 远程：
//! - `窗口 ›`：`自适应 / 实际大小 1:1 | 小窗模式 (Ctrl+Alt+U) / 小窗不透明度 › (100% / 80% / 60% / 40%)`
//! - `声音 ›`：`🔊 音量` 连续 `Slider`（含喇叭图标一键静音）+ 本地输出设备选择。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Div, MouseButton, Pixels, SharedString,
    assets::IconName,
    component::{Icon, slider::Slider, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center::{ControlCenterEntry, ControlCenterFlyout},
        control_center_display::{
            render_display_submenu, render_other_resolutions_flyout, render_other_scales_flyout,
        },
        control_center_quality::{render_custom_bitrate_flyout, render_quality_submenu},
        control_center_security::{render_privacy_flyout, render_security_submenu},
        control_center_tools::{
            render_more_submenu, render_mouse_mode_flyout, render_peripherals_submenu,
            render_tools_submenu,
        },
        input_bridge::{LocalShortcutAction, format_local_shortcut},
        video_canvas::ScaleMode,
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            PopupSwitchRowSpec, popup_divider, popup_surface, popup_switch_row,
            submenu_cascade_row, submenu_group_title, submenu_option_row,
            submenu_option_row_disabled,
        },
    },
};

/// 小窗不透明度快捷档位（百分比，1:1 对标 UU 远程 `100% / 80% / 60% / 40%`）。
pub const MINI_OPACITY_STEPS: [u8; 4] = [100, 80, 60, 40];

/// 返回指定二级子菜单的预设宽度，供主菜单与三级飞出面板计算锚定边界。
pub fn submenu_width_for(entry: ControlCenterEntry, theme: ThemeTokens) -> Pixels {
    match entry {
        ControlCenterEntry::Quality | ControlCenterEntry::Security => px(276.0),
        ControlCenterEntry::VirtualDisplay
        | ControlCenterEntry::Peripherals
        | ControlCenterEntry::Audio => px(264.0),
        _ => theme.metrics.cc_submenu_width,
    }
}

/// 根据选中的主菜单条目渲染对应的二级级联子菜单。
pub fn render_submenu(
    view: &RemoteSessionView,
    entry: ControlCenterEntry,
    max_height: Pixels,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let width = submenu_width_for(entry, theme);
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

    div()
        .id(submenu_id)
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            panel
                .id("cc-submenu-scroll")
                .max_h(max_height)
                .overflow_y_scroll(),
        )
        .into_any_element()
}

/// 根据当前展开的三级飞出类型渲染对应的飞出面板。
pub fn render_flyout(
    view: &RemoteSessionView,
    flyout: ControlCenterFlyout,
    max_height: Pixels,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let width = match flyout {
        ControlCenterFlyout::CustomBitrate => px(252.0),
        ControlCenterFlyout::OtherResolutions => px(244.0),
        _ => px(216.0),
    };
    let mut panel = popup_surface(theme, width).p(px(8.0));
    match flyout {
        ControlCenterFlyout::OtherResolutions => {
            panel = render_other_resolutions_flyout(panel, view, theme, cx);
        }
        ControlCenterFlyout::OtherScales => {
            panel = render_other_scales_flyout(panel, view, theme, cx);
        }
        ControlCenterFlyout::CustomBitrate => {
            panel = render_custom_bitrate_flyout(panel, view, theme, cx);
        }
        ControlCenterFlyout::MiniOpacity => {
            panel = render_mini_opacity_flyout(panel, view, theme, cx);
        }
        ControlCenterFlyout::PrivacyMode => {
            panel = render_privacy_flyout(panel, view, theme, cx);
        }
        ControlCenterFlyout::MouseMode => {
            panel = render_mouse_mode_flyout(panel, view, theme, cx);
        }
    }

    div()
        .id("cc-flyout-popover")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            panel
                .id("cc-flyout-scroll")
                .max_h(max_height)
                .overflow_y_scroll(),
        )
        .into_any_element()
}

/// 渲染`窗口`二级子菜单：`自适应 / 实际大小 1:1 | 小窗模式 (Ctrl+Alt+U) / 小窗不透明度 › / 窗口置顶`。
fn render_window_submenu(
    panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let mini_label = format!(
        "小窗模式 ({})",
        format_local_shortcut(LocalShortcutAction::ToggleMiniWindow)
    );
    let current_opacity_pct = (view.window_opacity * 100.0).round() as u8;
    let opacity_flyout_open =
        view.control_center.open_flyout == Some(ControlCenterFlyout::MiniOpacity);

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
            submenu_cascade_row(
                "sub-win-opacity-cascade",
                theme,
                "小窗不透明度",
                Some(SharedString::from(format!("{current_opacity_pct}%"))),
                opacity_flyout_open,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                if *hovered
                    && view
                        .control_center
                        .set_open_flyout(Some(ControlCenterFlyout::MiniOpacity))
                {
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|view, _, _, cx| {
                view.control_center
                    .set_open_flyout(Some(ControlCenterFlyout::MiniOpacity));
                cx.notify();
            })),
        )
        .child(
            submenu_option_row("sub-win-top", theme, "窗口置顶", view.always_on_top, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, _, cx| {
                    view.toggle_always_on_top(cx);
                })),
        )
}

/// 渲染`小窗不透明度 ›`三级飞出面板（`100% / 80% / 60% / 40%`）。
fn render_mini_opacity_flyout(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let current_opacity_pct = (view.window_opacity * 100.0).round() as u8;
    panel = panel.child(submenu_group_title(theme, "小窗不透明度"));
    for pct in MINI_OPACITY_STEPS {
        let stable_id = SharedString::from(format!("flyout-win-op-{pct}"));
        let label = format!("{pct}%");
        let target = f32::from(pct) / 100.0;
        panel = panel.child(
            submenu_option_row(stable_id, theme, label, current_opacity_pct == pct, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.set_window_opacity(target, cx);
                })),
        );
    }
    panel
}

/// 渲染`声音`二级子菜单：`🔊 音量` 连续 `Slider`（含喇叭一键静音）+ 远端声音开关 + 本地输出设备列表。
fn render_audio_submenu(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let audio_cap = view.feature_capability(SessionFeature::SystemAudio);
    let audio_enabled = view.snapshot.profile.audio_enabled;
    let vol_pct = (view.audio_volume * 100.0).round().clamp(0.0, 100.0) as u8;
    let muted = !audio_enabled || vol_pct == 0;
    let output_devices = view.bridge.audio_output_devices();
    let selected_out = view
        .selected_output_device
        .as_deref()
        .filter(|s| !s.is_empty());

    let volume_slider_row = div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(6.0))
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
                        .child("音量"),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(if muted { theme.subtle } else { theme.accent })
                        .child(if muted {
                            "静音".to_owned()
                        } else {
                            format!("{vol_pct}%")
                        }),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .id("sub-vol-mute-quick")
                        .w(px(26.0))
                        .h(px(26.0))
                        .flex_shrink_0()
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(if muted {
                            theme.danger
                        } else {
                            theme.foreground
                        })
                        .hover(move |s| s.bg(theme.hover))
                        .tooltip(move |window, cx| {
                            Tooltip::new(if muted {
                                "恢复声音"
                            } else {
                                "一键静音"
                            })
                            .build(window, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.toggle_audio_mute_quick(Some(window), cx);
                        }))
                        .child(
                            Icon::new(if muted {
                                IconName::VolumeX
                            } else {
                                IconName::Volume2
                            })
                            .size(px(13.0)),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Slider::new(&view.volume_slider)),
                ),
        );

    panel = panel
        .child(submenu_group_title(theme, "本地播放音量"))
        .child(volume_slider_row)
        .child(popup_divider(theme));

    panel = if audio_cap.enabled {
        panel.child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-audio-remote",
                label: SharedString::from("播放被控端声音"),
                subtitle: None,
                checked: audio_enabled,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_remote_audio_enabled(*checked, cx);
            }),
            None,
        ))
    } else {
        let reason = audio_cap
            .disabled_reason
            .unwrap_or_else(|| "远端未就绪音频采集".to_owned());
        panel.child(submenu_option_row_disabled(
            "sub-audio-remote",
            theme,
            "播放被控端声音",
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ))
    };

    if !output_devices.is_empty() {
        panel = panel
            .child(popup_divider(theme))
            .child(submenu_group_title(theme, "本地输出设备"));
        for (idx, dev) in output_devices.into_iter().enumerate() {
            let is_default_item = dev.id.is_empty() || dev.id == "default";
            let checked = match selected_out {
                None => is_default_item || (idx == 0 && dev.is_default),
                Some(sel) => dev.id == sel,
            };
            let target_id = (!is_default_item).then(|| dev.id.clone());
            let dev_name = dev.name.clone();
            let row_id = SharedString::from(format!("sub-audio-out-{idx}"));
            panel = panel.child(
                submenu_option_row(row_id, theme, dev.name, checked, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.select_audio_output_device(target_id.clone(), &dev_name, cx);
                    })),
            );
        }
    }

    panel
}
