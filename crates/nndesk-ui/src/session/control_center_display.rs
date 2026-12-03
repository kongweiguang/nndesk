//! 控制中心`显示屏 N`二级子菜单：显示器切换、自适应当前窗口、跟随本机/被控端分辨率、
//! 远端真实分辨率清单、DPI 缩放比例与超级屏（虚拟显示器）开关。
//!
//! 所有远端能力敏感项均按 `HostPlatformCapabilities` 动态门控并在不支持时清晰灰显说明原因。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString, component::tooltip::Tooltip, div,
    prelude::*, px,
};
use nndesk_application::ports::media::VirtualDisplaySpec;

use crate::{
    session::{
        RemoteSessionView, capabilities::SessionFeature, control_center_quality::compact_pill,
        topbar::display_tab_label,
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            popup_divider, submenu_group_title, submenu_option_row, submenu_option_row_disabled,
        },
    },
};

/// 支持远程动态调整的常见系统 DPI 缩放百分比档位。
const DISPLAY_SCALE_STEPS: [u16; 5] = [100, 125, 150, 175, 200];

/// 渲染控制中心`显示屏 N`二级子菜单内容。
pub fn render_display_submenu(
    mut panel: gpui_kit::Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> gpui_kit::Div {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let active_display = view
        .snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .or_else(|| view.snapshot.displays.first());
    let current_scale = active_display.map(|d| d.scale_percent).unwrap_or(100);
    let current_res = active_display
        .map(|d| (d.width, d.height))
        .unwrap_or_else(|| view.effective_resolution());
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
                "{}（{}×{}）",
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
        "跟随当前显示屏 ({}×{})",
        local_spec.width, local_spec.height
    );
    let is_local_matched = !view.adaptive_window_resolution
        && current_res.0 == local_spec.width
        && current_res.1 == local_spec.height;

    panel = panel.child(submenu_group_title(theme, "远端分辨率"));
    if mode_cap.enabled {
        panel = panel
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
            );
    } else {
        let reason = mode_cap
            .disabled_reason
            .clone()
            .unwrap_or_else(|| "远端暂不支持动态切换分辨率".to_owned());
        panel = panel
            .child(submenu_option_row_disabled(
                "sub-disp-adaptive",
                theme,
                "自适应当前窗口",
                reason.clone(),
            ))
            .child(submenu_option_row_disabled(
                "sub-disp-follow-local",
                theme,
                follow_local_label,
                reason,
            ));
    }

    if mode_cap.enabled || has_virtual {
        panel = panel.child(
            submenu_option_row(
                "sub-disp-follow-remote",
                theme,
                "跟随被控端 (原始)",
                !view.adaptive_window_resolution && !is_local_matched,
                false,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, _, cx| {
                view.follow_remote_native_resolution(cx);
            })),
        );
    } else {
        let reason = mode_cap
            .disabled_reason
            .clone()
            .unwrap_or_else(|| "远端暂不支持动态切换分辨率".to_owned());
        panel = panel.child(submenu_option_row_disabled(
            "sub-disp-follow-remote",
            theme,
            "跟随被控端 (原始)",
            reason,
        ));
    }

    if mode_cap.enabled {
        let mut modes = view.bridge.available_display_modes(active_id);
        modes.sort_by(|a, b| {
            let area_b = u64::from(b.width) * u64::from(b.height);
            let area_a = u64::from(a.width) * u64::from(a.height);
            area_b
                .cmp(&area_a)
                .then_with(|| b.width.cmp(&a.width))
                .then_with(|| b.height.cmp(&a.height))
                .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
        });
        modes.dedup_by(|a, b| a.width == b.width && a.height == b.height);
        panel = panel.child(submenu_group_title(theme, "其他分辨率"));
        if modes.is_empty() {
            panel = panel.child(
                div()
                    .flex_shrink_0()
                    .px(px(8.0))
                    .py(px(4.0))
                    .text_size(px(11.5))
                    .text_color(theme.subtle)
                    .child("暂无可选分辨率（等待被控端上报）"),
            );
        } else {
            let mut mode_list = div()
                .id("sub-disp-other-modes")
                .flex_shrink_0()
                .flex()
                .flex_col()
                .max_h(px(136.0))
                .overflow_y_scroll();
            for mode in modes.into_iter().take(24) {
                let w = mode.width;
                let h = mode.height;
                let hz = mode.refresh_hz;
                let selected =
                    !view.adaptive_window_resolution && current_res.0 == w && current_res.1 == h;
                let stable_id = SharedString::from(format!("sub-disp-mode-{w}x{h}-{hz}"));
                let label = format!("{w}×{h} @ {hz}Hz");
                mode_list = mode_list.child(
                    submenu_option_row(stable_id, theme, label, selected, false)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.apply_remote_display_mode(active_id, w, h, hz, cx);
                        })),
                );
            }
            panel = panel.child(mode_list);
        }
    }

    panel = panel
        .child(popup_divider(theme))
        .child(submenu_group_title(theme, "缩放"));

    if scale_cap.enabled {
        let mut scale_row = div()
            .flex_shrink_0()
            .px(px(6.0))
            .pb(px(4.0))
            .flex()
            .items_center()
            .gap(px(4.0));
        for pct in DISPLAY_SCALE_STEPS {
            let id = match pct {
                100 => "sub-scale-100",
                125 => "sub-scale-125",
                150 => "sub-scale-150",
                175 => "sub-scale-175",
                _ => "sub-scale-200",
            };
            let label = match pct {
                100 => "100%",
                125 => "125%",
                150 => "150%",
                175 => "175%",
                _ => "200%",
            };
            scale_row = scale_row.child(compact_pill(
                id,
                label,
                current_scale == pct,
                theme,
                cx.listener(move |view, _, _, cx| {
                    view.apply_remote_display_scale(active_id, pct, cx);
                }),
            ));
        }
        panel = panel.child(scale_row);
    } else {
        let reason = scale_cap
            .disabled_reason
            .unwrap_or_else(|| "远端暂不支持调整缩放比例".to_owned());
        panel = panel.child(render_disabled_scale_row(reason, theme));
    }

    panel = panel.child(popup_divider(theme));
    if vd_cap.enabled {
        if has_virtual {
            panel = panel.child(
                submenu_option_row("sub-vd-close", theme, "关闭虚拟屏", false, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.restore_physical_displays(window, cx);
                    })),
            );
        } else {
            let vd_spec = VirtualDisplaySpec {
                width: local_spec.width,
                height: local_spec.height,
                refresh_hz: local_spec.refresh_hz,
                make_primary: false,
            };
            panel = panel.child(
                submenu_option_row("sub-vd-enable", theme, "切换使用超级屏", false, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.request_virtual_display(vd_spec, None, Some(window), cx);
                    })),
            );
        }
    } else {
        let reason = vd_cap
            .disabled_reason
            .unwrap_or_else(|| "远端不支持虚拟超级屏".to_owned());
        panel = panel.child(submenu_option_row_disabled(
            "sub-vd-enable",
            theme,
            if has_virtual {
                "关闭虚拟屏"
            } else {
                "切换使用超级屏"
            },
            reason,
        ));
    }

    panel
}

/// 渲染远端不支持修改系统缩放时的统一置灰提示行。
fn render_disabled_scale_row(reason: String, theme: ThemeTokens) -> AnyElement {
    let tip = SharedString::from(reason);
    div()
        .id("sub-scale-disabled")
        .flex_shrink_0()
        .mx(px(6.0))
        .mb(px(4.0))
        .h(px(26.0))
        .px(px(8.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .opacity(0.48)
        .cursor_not_allowed()
        .flex()
        .items_center()
        .justify_between()
        .text_size(px(11.5))
        .text_color(theme.subtle)
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .child(div().font_weight(FontWeight::NORMAL).child("100% – 200%"))
        .child("不支持")
        .into_any_element()
}
