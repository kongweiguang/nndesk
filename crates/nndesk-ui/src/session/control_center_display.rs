//! 控制中心`显示屏 N (型号)`二级子菜单与`其他分辨率 ›` / `其他缩放 ›`三级飞出面板。
//!
//! 1:1 复刻 UU 远程：`跟随当前显示屏 (W × H)`、`跟随被控端 (W × H)`、`其他分辨率 ›`（标准+带鱼屏完整清单）、
//! `缩放 100% (推荐) / 125% / 150% / 175% / 200% / 其他缩放 ›` 及 `切换使用超级屏 / 退出超级屏`。
//!
//! @author kongweiguang

use gpui_kit::{Context, Div, MouseButton, SharedString, div, prelude::*, px};
use nndesk_application::{DisplayModeDescriptor, ports::media::VirtualDisplaySpec};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center::ControlCenterFlyout,
        topbar::display_tab_label,
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            compact_pill, popup_divider, submenu_cascade_row, submenu_group_title,
            submenu_option_row, submenu_option_row_disabled,
            submenu_option_row_disabled_with_badge,
        },
    },
};

/// 常用标准系统 DPI 缩放百分比档位。
const DISPLAY_SCALE_STEPS: [(u16, &str); 5] = [
    (100, "100% (推荐)"),
    (125, "125%"),
    (150, "150%"),
    (175, "175%"),
    (200, "200%"),
];

/// 「其他缩放 ›」三级飞出面板的高 DPI 缩放档位。
const EXTRA_SCALE_STEPS: [u16; 3] = [225, 250, 300];

/// 标准 16:9 / 16:10 与 21:9 带鱼屏完整兜底分辨率预设清单（当被控端尚未上报或作为补充档位）。
const STANDARD_AND_ULTRAWIDE_MODES: [(u32, u32, u16, &str); 10] = [
    (3840, 2160, 60, "3840 × 2160 (4K)"),
    (3440, 1440, 60, "3440 × 1440 (21:9 带鱼屏)"),
    (2560, 1600, 60, "2560 × 1600 (16:10)"),
    (2560, 1440, 60, "2560 × 1440 (2K)"),
    (2560, 1080, 60, "2560 × 1080 (21:9 带鱼屏)"),
    (1920, 1200, 60, "1920 × 1200 (16:10)"),
    (1920, 1080, 60, "1920 × 1080 (FHD)"),
    (1600, 900, 60, "1600 × 900"),
    (1366, 768, 60, "1366 × 768"),
    (1280, 720, 60, "1280 × 720 (HD)"),
];

/// 渲染控制中心`显示屏 N (型号)`二级子菜单内容。
pub fn render_display_submenu(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let active_display = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .or_else(|| view.snapshot.displays.first());
    let current_scale = active_display
        .map(|d| {
            if d.dpi_scale_percent > 0 {
                d.dpi_scale_percent
            } else {
                d.scale_percent
            }
        })
        .unwrap_or(100);
    let current_res = active_display
        .map(|d| (d.width, d.height))
        .unwrap_or_else(|| view.effective_resolution());
    let physical_count = view
        .snapshot
        .displays
        .iter()
        .filter(|d| !d.is_virtual)
        .count();
    let has_super_screen = view
        .snapshot
        .displays
        .iter()
        .any(|d| d.is_virtual && (physical_count == 0 || d.name.contains("超级屏")));
    let has_virtual = view.snapshot.displays.iter().any(|d| d.is_virtual);
    let local_spec = view.local_display_spec;

    let mode_cap = view.feature_capability(SessionFeature::DisplayModeSwitch);
    let scale_cap = view.feature_capability(SessionFeature::DisplayScaleSwitch);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);

    if view.snapshot.displays.len() > 1 {
        panel = panel.child(submenu_group_title(theme, "切换显示器"));
        for display in &view.snapshot.displays {
            let display_id = display.id;
            let label = format!(
                "{}（{} × {}）",
                display_tab_label(display),
                display.width,
                display.height
            );
            let stable_id = SharedString::from(format!("sub-disp-{display_id}"));
            panel = panel.child(
                submenu_option_row(stable_id, theme, label, display_id == active_id, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.select_display(display_id, cx);
                        view.close_control_center_with_focus(window, cx);
                    })),
            );
        }
        panel = panel.child(popup_divider(theme));
    }

    let follow_local_label = format!(
        "跟随当前显示屏 ({} × {})",
        local_spec.width, local_spec.height
    );
    let follow_remote_label = format!("跟随被控端 ({} × {})", current_res.0, current_res.1);
    let is_local_matched = !view.adaptive_window_resolution
        && current_res.0 == local_spec.width
        && current_res.1 == local_spec.height;

    panel = panel.child(submenu_group_title(theme, "分辨率"));
    if mode_cap.enabled {
        let other_active =
            view.control_center.open_flyout == Some(ControlCenterFlyout::OtherResolutions);
        panel = panel
            .child(
                submenu_option_row(
                    "sub-disp-follow-local",
                    theme,
                    follow_local_label,
                    is_local_matched,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, _, cx| {
                    view.follow_local_display_resolution(cx);
                })),
            )
            .child(
                submenu_option_row(
                    "sub-disp-follow-remote",
                    theme,
                    follow_remote_label,
                    !view.adaptive_window_resolution && !is_local_matched,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, _, cx| {
                    view.follow_remote_native_resolution(cx);
                })),
            )
            .child(
                submenu_option_row(
                    "sub-disp-adaptive",
                    theme,
                    "自适应当前窗口",
                    view.adaptive_window_resolution,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, _, cx| {
                    view.enable_adaptive_window_resolution(cx);
                })),
            )
            .child(
                submenu_cascade_row(
                    "sub-disp-other-res",
                    theme,
                    "其他分辨率",
                    Some(SharedString::from(format!(
                        "{}×{}",
                        current_res.0, current_res.1
                    ))),
                    other_active,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                    if *hovered
                        && view
                            .control_center
                            .set_open_flyout(Some(ControlCenterFlyout::OtherResolutions))
                    {
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(|view, _, _, cx| {
                    view.control_center
                        .set_open_flyout(Some(ControlCenterFlyout::OtherResolutions));
                    cx.notify();
                })),
            );
    } else {
        let r1 = mode_cap
            .disabled_reason
            .unwrap_or_else(|| "远端暂不支持动态切换分辨率".to_owned());
        let r2 = r1.clone();
        let r3 = r1.clone();
        panel = panel
            .child(submenu_option_row_disabled(
                "sub-disp-follow-local",
                theme,
                follow_local_label,
                r1.clone(),
                cx.listener(move |view, _, _, cx| {
                    view.show_banner_with_tone(BannerTone::Info, r1.clone(), cx);
                }),
            ))
            .child(if has_virtual {
                submenu_option_row(
                    "sub-disp-follow-remote",
                    theme,
                    follow_remote_label,
                    true,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, _, cx| {
                    view.follow_remote_native_resolution(cx);
                }))
                .into_any_element()
            } else {
                let r_rem = r2.clone();
                submenu_option_row_disabled(
                    "sub-disp-follow-remote",
                    theme,
                    follow_remote_label,
                    r2,
                    cx.listener(move |view, _, _, cx| {
                        view.show_banner_with_tone(BannerTone::Info, r_rem.clone(), cx);
                    }),
                )
                .into_any_element()
            })
            .child(submenu_option_row_disabled(
                "sub-disp-other-res",
                theme,
                "其他分辨率",
                r3.clone(),
                cx.listener(move |view, _, _, cx| {
                    view.show_banner_with_tone(BannerTone::Info, r3.clone(), cx);
                }),
            ));
    }

    panel = panel
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "缩放"));

    if scale_cap.enabled {
        for (pct, label) in DISPLAY_SCALE_STEPS {
            let stable_id = SharedString::from(format!("sub-scale-{pct}"));
            panel = panel.child(
                submenu_option_row(stable_id, theme, label, current_scale == pct, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.apply_remote_display_scale(active_id, pct, cx);
                    })),
            );
        }
        let extra_active =
            view.control_center.open_flyout == Some(ControlCenterFlyout::OtherScales);
        let extra_summary = EXTRA_SCALE_STEPS
            .contains(&current_scale)
            .then(|| SharedString::from(format!("{current_scale}%")));
        panel = panel.child(
            submenu_cascade_row(
                "sub-scale-other",
                theme,
                "其他缩放",
                extra_summary,
                extra_active,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                if *hovered
                    && view
                        .control_center
                        .set_open_flyout(Some(ControlCenterFlyout::OtherScales))
                {
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|view, _, _, cx| {
                view.control_center
                    .set_open_flyout(Some(ControlCenterFlyout::OtherScales));
                cx.notify();
            })),
        );
    } else {
        let reason = scale_cap
            .disabled_reason
            .unwrap_or_else(|| "远端暂不支持调整缩放比例".to_owned());
        panel = panel.child(submenu_option_row_disabled(
            "sub-scale-disabled",
            theme,
            "缩放 100% – 200%",
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ));
    }

    panel = panel.child(popup_divider(theme));
    if vd_cap.enabled {
        if has_super_screen || has_virtual {
            panel = panel.child(
                submenu_option_row("sub-vd-close", theme, "退出超级屏", false, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.restore_physical_displays(window, cx);
                    })),
            );
        } else {
            let vd_spec = VirtualDisplaySpec::super_screen(
                local_spec.width,
                local_spec.height,
                local_spec.refresh_hz,
            );
            panel = panel.child(
                submenu_option_row("sub-vd-enable", theme, "切换使用超级屏", false, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.request_virtual_display(vd_spec, None, Some(window), cx);
                    })),
            );
        }
    } else {
        let badge = vd_cap.badge_or_default();
        let reason = vd_cap
            .disabled_reason
            .unwrap_or_else(|| "远端不支持虚拟超级屏".to_owned());
        panel = panel.child(submenu_option_row_disabled_with_badge(
            "sub-vd-enable",
            theme,
            if has_super_screen || has_virtual {
                "退出超级屏"
            } else {
                "切换使用超级屏"
            },
            badge,
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ));
    }

    panel
}

/// 渲染`其他分辨率 ›`三级飞出面板：融合被控端真实枚举列表与完整标准/带鱼屏预设。
pub fn render_other_resolutions_flyout(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let current_res = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .map(|d| (d.width, d.height))
        .unwrap_or_else(|| view.effective_resolution());

    let mut reported: Vec<DisplayModeDescriptor> = view.bridge.available_display_modes(active_id);
    for (w, h, hz, _) in STANDARD_AND_ULTRAWIDE_MODES {
        if !reported.iter().any(|m| m.width == w && m.height == h) {
            reported.push(DisplayModeDescriptor {
                width: w,
                height: h,
                refresh_hz: hz,
            });
        }
    }
    reported.sort_by(|a, b| {
        let area_b = u64::from(b.width) * u64::from(b.height);
        let area_a = u64::from(a.width) * u64::from(a.height);
        area_b
            .cmp(&area_a)
            .then_with(|| b.width.cmp(&a.width))
            .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
    });
    reported.dedup_by(|a, b| a.width == b.width && a.height == b.height);

    panel = panel.child(submenu_group_title(theme, "标准与带鱼屏分辨率"));
    for mode in reported.into_iter().take(20) {
        let w = mode.width;
        let h = mode.height;
        let hz = mode.refresh_hz;
        let selected = !view.adaptive_window_resolution && current_res == (w, h);
        let label = STANDARD_AND_ULTRAWIDE_MODES
            .iter()
            .find(|(pw, ph, _, _)| *pw == w && *ph == h)
            .map(|(_, _, _, preset_label)| (*preset_label).to_owned())
            .unwrap_or_else(|| format!("{w} × {h} @ {hz}Hz"));
        let stable_id = SharedString::from(format!("flyout-res-{w}x{h}"));
        panel = panel.child(
            submenu_option_row(stable_id, theme, label, selected, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.apply_remote_display_mode(active_id, w, h, hz, cx);
                })),
        );
    }
    panel
}

/// 渲染`其他缩放 ›`三级飞出面板（`225% / 250% / 300%`）。
pub fn render_other_scales_flyout(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let current_scale = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .map(|d| {
            if d.dpi_scale_percent > 0 {
                d.dpi_scale_percent
            } else {
                d.scale_percent
            }
        })
        .unwrap_or(100);

    panel = panel.child(submenu_group_title(theme, "高分屏扩展缩放"));
    let mut row = div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(4.0))
        .flex()
        .items_center()
        .gap(px(4.0));
    for pct in EXTRA_SCALE_STEPS {
        let stable_id = SharedString::from(format!("flyout-scale-{pct}"));
        let label = format!("{pct}%");
        row = row.child(compact_pill(
            stable_id,
            label,
            current_scale == pct,
            theme,
            cx.listener(move |view, _, _, cx| {
                view.apply_remote_display_scale(active_id, pct, cx);
            }),
        ));
    }
    panel.child(row)
}
