//! 主控制台根视图 `Render` 实现：组装标题栏、固定侧栏、主内容区、文件/端口抽屉、模态框与底部轻提示。
//!
//! 拆离自 `console/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{Context, IntoElement, KeyDownEvent, Render, Window, div, prelude::*, px};

use crate::{
    console::{
        ConsoleNav, MainConsoleView, NoticeKind, account_view, device_detail, file_drawer, modals,
        port_forward_drawer, quick_assist, settings_view, sidebar, titlebar,
    },
    theme::ThemeTokens,
};

impl Render for MainConsoleView {
    /// 组装无框极简标题栏、固定侧栏、主内容区、右侧文件传输抽屉、确认弹层与底部轻提示。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_root_focus {
            self.pending_root_focus = false;
            window.focus(&self.focus_handle, cx);
        }
        let theme = ThemeTokens::current(window, cx);
        let main_pane = match self.active_nav {
            ConsoleNav::Device(id) => device_detail::render_device_detail(self, id, theme, cx),
            ConsoleNav::AllDevices => device_detail::render_device_grid(self, false, theme, cx),
            ConsoleNav::Favorites => device_detail::render_device_grid(self, true, theme, cx),
            ConsoleNav::QuickAssist => quick_assist::render(self, theme, cx),
            ConsoleNav::Account => account_view::render(self, theme, cx),
            ConsoleNav::Settings => settings_view::render(self, theme, cx),
        };

        div()
            .id("nndesk-console-window")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.to_ascii_lowercase();
                if matches!(key.as_str(), "escape" | "esc") {
                    let mut handled = false;
                    if view.active_modal.is_some() {
                        view.close_modal(cx);
                        handled = true;
                    } else if view.confirming_cancel_transfer.take().is_some() {
                        cx.notify();
                        handled = true;
                    } else if view.file_drawer_open {
                        view.close_file_drawer(cx);
                        handled = true;
                    } else if view.port_forward_drawer_open {
                        view.close_port_forward_drawer(cx);
                        handled = true;
                    } else if view.device_menu_open || view.more_actions_open {
                        view.device_menu_open = false;
                        view.more_actions_open = false;
                        cx.notify();
                        handled = true;
                    }
                    if handled {
                        window.focus(&view.focus_handle, cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }
            }))
            .child(titlebar::render(self, theme, window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .child(sidebar::render(self, theme, cx))
                    .child(main_pane),
            )
            .when(self.file_drawer_open, |root| {
                root.child(file_drawer::render(self, theme, cx))
            })
            .when(self.port_forward_drawer_open, |root| {
                root.child(port_forward_drawer::render(self, theme, cx))
            })
            .when_some(self.active_modal.clone(), |root, modal| {
                root.child(modals::render_console_modal(
                    self, &modal, theme, window, cx,
                ))
            })
            .when_some(self.notice.clone(), |root, notice| {
                let (icon, bg, fg, border) = match notice.kind {
                    NoticeKind::Success => (
                        gpui_kit::assets::IconName::CircleCheck,
                        theme.success_pill_bg,
                        theme.primary_foreground,
                        theme.success_pill_border,
                    ),
                    NoticeKind::Error => (
                        gpui_kit::assets::IconName::CircleAlert,
                        theme.danger,
                        theme.foreground_on(theme.danger),
                        theme.danger,
                    ),
                    NoticeKind::Info => (
                        gpui_kit::assets::IconName::Info,
                        theme.popup_surface,
                        theme.foreground,
                        theme.border_strong,
                    ),
                };
                root.child(
                    div()
                        .absolute()
                        .bottom(px(20.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(crate::theme::ui_surface::toast_pill(
                            theme,
                            icon,
                            bg,
                            fg,
                            border,
                            notice.text,
                        )),
                )
            })
    }
}
