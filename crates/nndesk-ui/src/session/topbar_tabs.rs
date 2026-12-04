//! 远程会话 `36px` 顶栏多屏浏览器式页签簇：真实 EDID 型号解析、超级屏/扩展虚拟屏区分、
//! 虚拟屏 `×` 一键单独销毁、多屏右键/快捷图标「拆分为独立副屏窗口 / 合并回主窗口」与 `[+]` 一键新建扩展虚拟屏。
//!
//! @author kongweiguang

use crate::{
    session::{
        DEFERRED_PRIORITY_TOPBAR_POPOVER, RemoteSessionView, capabilities::BannerTone,
        topbar_popovers::render_display_picker_popover,
    },
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
    },
};
use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, SharedString, anchored,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    deferred, div,
    prelude::*,
    px,
};

#[path = "display_labels.rs"]
mod labels;
pub use labels::{display_tab_label, effective_display_tabs, format_display_tab_title};

/// 渲染顶栏左侧贴底显示器页签栏及右侧紧跟的 `[+]` 一键新建扩展虚拟屏按钮。
pub fn render_display_tabs_cluster(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let displays = effective_display_tabs(&view.snapshot.displays);
    let active_display_id = view.snapshot.active_display_id.unwrap_or(0);
    let is_secondary_win = view.bridge.is_secondary_display_window();
    let detached_ids = view.bridge.detached_display_ids();
    let multi_display = displays.len() > 1;
    let picker_open = view.display_picker_open;

    let mut tabs_row = div()
        .id("session-topbar-tabs-row")
        .flex()
        .items_end()
        .h_full()
        .min_w_0()
        .flex_shrink(1.0)
        .gap(px(4.0))
        .pt(px(5.0));

    let physical_count = displays.iter().filter(|d| !d.is_virtual).count();
    let mut virtual_ordinal = 0usize;

    for (idx, display) in displays.iter().enumerate() {
        if display.is_virtual {
            virtual_ordinal += 1;
        }
        let is_super_screen =
            display.is_virtual && (physical_count == 0 || display.name.contains("超级屏"));
        let is_active = display.id == active_display_id;
        let display_id = display.id;
        let is_detached = detached_ids.contains(&display_id);
        let context_open = view.tab_context_menu_for == Some(display_id);
        let label = format_display_tab_title(display, idx, virtual_ordinal, is_super_screen);
        let scale_pct = if display.dpi_scale_percent > 0 {
            display.dpi_scale_percent
        } else {
            display.scale_percent
        };
        let tip = SharedString::from(format!(
            "{}（{}×{} @ {}Hz · 缩放 {}%）",
            label, display.width, display.height, display.refresh_hz, scale_pct
        ));
        let stable_id = SharedString::from(format!("session-display-tab-{display_id}"));
        let tab_icon = if is_super_screen {
            IconName::Sparkles
        } else if display.is_virtual {
            IconName::MonitorPlay
        } else {
            IconName::Monitor
        };
        let is_virtual = display.is_virtual;
        let split_btn_id = SharedString::from(format!("session-display-tab-split-{display_id}"));
        let close_btn_id = SharedString::from(format!("session-display-tab-close-{display_id}"));

        tabs_row = tabs_row.child(
            div()
                .relative()
                .h(px(30.0))
                .flex_shrink_0()
                .child(
                    div()
                        .id(stable_id)
                        .min_w(px(72.0))
                        .max_w(px(216.0))
                        .h_full()
                        .px(px(9.0))
                        .rounded_t(px(7.0))
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .cursor_pointer()
                        .text_size(theme.text_xs)
                        .when(is_active, |tab| {
                            tab.border_1()
                                .border_b_0()
                                .border_color(theme.border)
                                .bg(theme.background)
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(!is_active, |tab| {
                            tab.text_color(theme.muted).hover(move |style| {
                                style.bg(theme.hover).text_color(theme.foreground)
                            })
                        })
                        .when(!context_open, |tab| {
                            tab.tooltip(move |window, cx| {
                                Tooltip::new(tip.clone()).build(window, cx)
                            })
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |view, _, window, cx| {
                                view.open_tab_context_menu(display_id, window, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.display_picker_open = false;
                            view.tab_context_menu_for = None;
                            view.select_display(display_id, cx);
                        }))
                        .child(div().flex_shrink_0().child(
                            Icon::new(tab_icon).size(px(13.0)).text_color(if is_active {
                                theme.accent
                            } else {
                                theme.muted
                            }),
                        ))
                        .child(div().min_w_0().truncate().child(label))
                        .when(multi_display && !is_secondary_win, |tab| {
                            let split_tip = if is_detached {
                                "合并回主窗口"
                            } else {
                                "拆分为独立副屏窗口"
                            };
                            tab.child(
                                div()
                                    .id(split_btn_id)
                                    .w(px(16.0))
                                    .h(px(16.0))
                                    .flex_shrink_0()
                                    .rounded(px(4.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(if is_detached {
                                        theme.accent
                                    } else {
                                        theme.muted
                                    })
                                    .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(split_tip).build(window, cx)
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.tab_context_menu_for = None;
                                        if is_detached {
                                            view.merge_display_to_main_window(display_id, cx);
                                        } else {
                                            view.detach_display_to_window(display_id, cx);
                                        }
                                        cx.stop_propagation();
                                    }))
                                    .child(
                                        Icon::new(if is_detached {
                                            IconName::Columns2
                                        } else {
                                            IconName::SquareArrowOutUpRight
                                        })
                                        .size(px(11.0)),
                                    ),
                            )
                        })
                        .when(is_virtual && !is_secondary_win, |tab| {
                            tab.child(
                                div()
                                    .id(close_btn_id)
                                    .w(px(16.0))
                                    .h(px(16.0))
                                    .flex_shrink_0()
                                    .rounded(px(4.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(theme.muted)
                                    .hover(move |s| s.bg(theme.hover).text_color(theme.danger))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(if is_super_screen {
                                            "退出超级屏"
                                        } else {
                                            "销毁此虚拟屏"
                                        })
                                        .build(window, cx)
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.display_picker_open = false;
                                        view.tab_context_menu_for = None;
                                        if is_super_screen {
                                            view.restore_physical_displays(window, cx);
                                        } else {
                                            view.detach_single_virtual_display(
                                                display_id, window, cx,
                                            );
                                        }
                                        cx.stop_propagation();
                                    }))
                                    .child(Icon::new(IconName::X).size(px(11.0))),
                            )
                        }),
                )
                .when(context_open, |host| {
                    host.child(
                        div().absolute().top_full().left_0().child(
                            deferred(
                                anchored()
                                    .anchor(Anchor::TopLeft)
                                    .snap_to_window_with_margin(px(8.0))
                                    .child(render_tab_context_menu(
                                        display_id,
                                        multi_display,
                                        is_detached,
                                        is_virtual,
                                        is_super_screen,
                                        theme,
                                        cx,
                                    )),
                            )
                            .with_priority(DEFERRED_PRIORITY_TOPBAR_POPOVER),
                        ),
                    )
                }),
        );
    }

    if is_secondary_win {
        tabs_row = tabs_row.child(
            div()
                .id("session-secondary-merge-btn")
                .mb(px(3.0))
                .h(px(24.0))
                .px(px(8.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .cursor_pointer()
                .text_size(px(11.5))
                .text_color(theme.foreground)
                .hover(move |s| s.bg(theme.hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.merge_display_to_main_window(active_display_id, cx);
                    cx.stop_propagation();
                }))
                .child(Icon::new(IconName::Columns2).size(px(12.0)))
                .child("合并回主窗口"),
        );
    } else {
        tabs_row = tabs_row.child(
            div()
                .relative()
                .mb(px(2.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(1.0))
                .child(
                    div()
                        .id("session-display-add-trigger")
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(theme.radius_ctrl)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme.muted)
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .when(!picker_open, |btn| {
                            btn.tooltip(|window, cx| {
                                Tooltip::new("一键新建扩展虚拟屏（右键选择规格）").build(window, cx)
                            })
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|view, _, window, cx| {
                                view.toggle_display_picker_popover(window, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.create_next_virtual_display(window, cx);
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::Plus).size(px(14.0))),
                )
                .child(
                    div()
                        .id("session-display-picker-trigger")
                        .w(px(16.0))
                        .h(px(26.0))
                        .rounded(theme.radius_sm)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(if picker_open {
                            theme.accent
                        } else {
                            theme.subtle
                        })
                        .when(picker_open, |btn| btn.bg(theme.selected))
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .when(!picker_open, |btn| {
                            btn.tooltip(|window, cx| {
                                Tooltip::new("展开超级屏与多显示器菜单").build(window, cx)
                            })
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.toggle_display_picker_popover(window, cx);
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::ChevronDown).size(px(11.0))),
                )
                .when(picker_open, |anchor_host| {
                    anchor_host.child(
                        div().absolute().top_full().left_0().child(
                            deferred(
                                anchored()
                                    .anchor(Anchor::TopLeft)
                                    .snap_to_window_with_margin(px(8.0))
                                    .child(render_display_picker_popover(view, theme, cx)),
                            )
                            .with_priority(DEFERRED_PRIORITY_TOPBAR_POPOVER),
                        ),
                    )
                }),
        );
    }

    tabs_row.into_any_element()
}

/// 渲染页签右键上下文菜单：支持拆分为独立副屏窗口、合并回主窗口及单独销毁虚拟屏。
fn render_tab_context_menu(
    display_id: u16,
    multi_display: bool,
    is_detached: bool,
    is_virtual: bool,
    is_super_screen: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let mut panel = popup_surface(theme, px(208.0));

    if multi_display {
        if is_detached {
            panel = panel.child(
                menu_item_row(
                    "tab-ctx-merge",
                    theme,
                    IconName::Columns2,
                    "合并回主窗口",
                    None,
                    false,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.tab_context_menu_for = None;
                    view.merge_display_to_main_window(display_id, cx);
                    view.restore_canvas_capture_state(window, cx);
                })),
            );
        } else {
            panel = panel.child(
                menu_item_row(
                    "tab-ctx-detach",
                    theme,
                    IconName::SquareArrowOutUpRight,
                    "拆分为独立副屏窗口",
                    None,
                    false,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.tab_context_menu_for = None;
                    view.detach_display_to_window(display_id, cx);
                    view.restore_canvas_capture_state(window, cx);
                })),
            );
        }
    } else {
        panel = panel.child(
            menu_item_row(
                "tab-ctx-single-hint",
                theme,
                IconName::Info,
                "新建虚拟屏后可多屏分窗",
                None,
                false,
                false,
            )
            .opacity(0.6)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.tab_context_menu_for = None;
                view.restore_canvas_capture_state(window, cx);
                view.show_banner_with_tone(
                    BannerTone::Info,
                    "当前仅 1 块屏幕，点击右侧 [+] 新建扩展虚拟屏后即可拆分为独立副屏窗口",
                    cx,
                );
            })),
        );
    }

    if is_virtual {
        panel = panel.child(popup_divider(theme)).child(
            menu_item_row(
                "tab-ctx-destroy-vd",
                theme,
                IconName::Trash,
                if is_super_screen {
                    "退出超级屏"
                } else {
                    "销毁此虚拟屏"
                },
                None,
                false,
                true,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                view.tab_context_menu_for = None;
                if is_super_screen {
                    view.restore_physical_displays(window, cx);
                } else {
                    view.detach_single_virtual_display(display_id, window, cx);
                }
            })),
        );
    }

    div()
        .id("session-tab-context-popover")
        .occlude()
        .pt(px(4.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(panel)
        .into_any_element()
}
