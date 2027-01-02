//! 远程会话顶栏显示器页签右键上下文菜单渲染子模块（拆离自 `topbar_tabs.rs` 以保持单文件 `< 500` 行）。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, MouseButton, assets::IconName, div, prelude::*, px};

use crate::{
    session::{RemoteSessionView, capabilities::BannerTone},
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
    },
};

/// 渲染页签右键上下文菜单：支持拆分为独立副屏窗口、合并回主窗口及单独销毁虚拟屏。
pub(super) fn render_tab_context_menu(
    display_id: u16,
    multi_display: bool,
    is_detached: bool,
    is_virtual: bool,
    is_super_screen: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let mut panel = popup_surface(theme, px(244.0));

    if multi_display {
        if is_detached {
            panel = panel.child(
                menu_item_row(
                    "tab-ctx-merge",
                    theme,
                    IconName::Columns2,
                    crate::i18n::t("session.topbar.merge_to_main"),
                    None,
                    false,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.close_topbar_popovers();
                    view.merge_display_to_main_window(display_id, cx);
                    view.dismiss_menus_restoring_capture(window, cx);
                })),
            );
        } else {
            panel = panel.child(
                menu_item_row(
                    "tab-ctx-detach",
                    theme,
                    IconName::SquareArrowOutUpRight,
                    crate::i18n::t("session.topbar.split_to_window"),
                    None,
                    false,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.close_topbar_popovers();
                    view.detach_display_to_window(display_id, cx);
                    view.dismiss_menus_restoring_capture(window, cx);
                })),
            );
        }
    } else {
        panel = panel.child(
            menu_item_row(
                "tab-ctx-single-hint",
                theme,
                IconName::Info,
                crate::i18n::t("session.topbar.single_tab_hint"),
                None,
                false,
                false,
            )
            .opacity(0.6)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|view, _, window, cx| {
                view.dismiss_menus_restoring_capture(window, cx);
                view.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::t("session.topbar.single_tab_hint_toast"),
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
                    crate::i18n::t("session.control_center.display_exit_exclusive")
                } else {
                    crate::i18n::t("session.topbar.destroy_virtual")
                },
                None,
                false,
                true,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, window, cx| {
                view.dismiss_menus_restoring_capture(window, cx);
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
