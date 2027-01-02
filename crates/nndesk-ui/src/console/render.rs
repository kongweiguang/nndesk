//! 主控制台根视图 `Render` 实现：组装标题栏、固定侧栏、主内容区、文件/端口抽屉、模态框与底部轻提示。
//!
//! 拆离自 `console/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{
    Context, Focusable as _, IntoElement, KeyDownEvent, Render, TestSupportExt as _, Window, div,
    prelude::*,
};

use crate::{
    console::{
        ConsoleNav, MainConsoleView, NoticeKind, account_view, controlled_view, device_detail,
        device_info_view, file_drawer, modals, quick_assist, settings_drivers_actions,
        settings_view, sidebar, titlebar, update_panel,
    },
    theme::ThemeTokens,
};

impl Render for MainConsoleView {
    /// 组装无框极简标题栏、固定侧栏、主内容区、右侧文件传输抽屉、确认弹层与底部轻提示。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 导航等无 Window 的关闭路径也必须在下一帧前清密，失败重试时则因模态仍打开而保留输入。
        let current_locale = crate::i18n::current_locale();
        if current_locale != self.last_locale {
            self.last_locale = current_locale;
            self.refresh_input_placeholders(window, cx);
            // 语言切换同步刷新驱动下拉选项、未受管密码占位符与本地化快照，避免首帧残余旧语言文案。
            self.node_status = self.bridge.local_node_status();
            self.more_devices = self.bridge.more_devices();
            self.peripheral_drivers = self.bridge.peripheral_driver_snapshot();
            self.account_snapshot = self.bridge.account_snapshot();
            self.update_status = self.bridge.update_status();
            self.host_service_status = self.bridge.host_service_status();
            self.driver_selects_dirty = true;
            self.unattended_placeholder_dirty = true;
        }
        let should_clear_lan_credential = !matches!(
            &self.active_modal,
            Some(
                modals::ConsoleModal::ConnectLanPeer { .. }
                    | modals::ConsoleModal::PromptPeerPassword { .. }
            )
        ) && (self.lan_connect_error.is_some()
            || !self
                .lan_connect_credential_input
                .read(cx)
                .value()
                .is_empty());
        if should_clear_lan_credential {
            self.clear_lan_connect_credential(window, cx);
        }
        if self.pending_root_focus {
            self.pending_root_focus = false;
            if matches!(
                self.active_modal,
                Some(modals::ConsoleModal::PortForward { .. })
            ) {
                // 端口映射入口暂无 Window 参数，在首帧渲染前捕获触发前焦点并迁入规则名输入框，而非归还根节点。
                let modal_focus = self.pf_rule_name_input.read(cx).focus_handle(cx);
                self.begin_modal_focus(&modal_focus, window, cx);
            } else {
                let target = self
                    .app_return_focus
                    .take()
                    .unwrap_or_else(|| self.focus_handle.clone());
                window.focus(&target, cx);
            }
        }
        if self.settings_ui_sync_dirty {
            self.settings_ui_sync_dirty = false;
            self.sync_settings_ui_with_window(window, cx);
        }
        if self.unattended_placeholder_dirty {
            self.unattended_placeholder_dirty = false;
            settings_view::security_tab::sync_unattended_password_placeholder(self, window, cx);
        }
        if self.driver_selects_dirty {
            self.driver_selects_dirty = false;
            settings_drivers_actions::sync_driver_select_states(self, window, cx);
        }
        if self.pending_driver_silent_refresh {
            self.pending_driver_silent_refresh = false;
            settings_drivers_actions::trigger_silent_refresh_peripheral_drivers(self, window, cx);
        }
        let theme = ThemeTokens::current(window, cx);
        let main_pane = match &self.active_nav {
            ConsoleNav::Device(id) => device_detail::render_device_detail(self, *id, theme, cx),
            ConsoleNav::DeviceInfo(endpoint_id) => {
                device_info_view::render(self, endpoint_id, theme, cx)
            }
            ConsoleNav::BeingControlled => controlled_view::render(self, theme, cx),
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
            .capture_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                view.app_keys(event, window, cx);
            }))
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.to_ascii_lowercase();
                if matches!(key.as_str(), "escape" | "esc") {
                    // 活动模态弹层的 Escape 统一由捕获阶段 `app_keys` 处理（含 IME 组字守卫与焦点归还），此处不再兑底。
                    if view.active_modal.is_some() {
                        return;
                    }
                    let mut handled = false;
                    if view.confirming_cancel_transfer.take().is_some() {
                        cx.notify();
                        handled = true;
                    } else if view.file_drawer_open {
                        view.close_file_drawer(cx);
                        handled = true;
                    } else if view.device_menu_open || view.more_actions_open {
                        view.device_menu_open = false;
                        view.more_actions_open = false;
                        cx.notify();
                        handled = true;
                    } else if view.update_panel.is_open() {
                        view.dismiss_update_panel(cx);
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
            .when_some(update_panel::render(self, theme, cx), |root, panel| {
                root.child(panel)
            })
            .when_some(self.active_modal.clone(), |root, modal| {
                root.child(modals::render_console_modal(
                    self, &modal, theme, window, cx,
                ))
            })
            .when_some(self.notice.clone(), |root, notice| {
                let tone = match notice.kind {
                    NoticeKind::Success => crate::theme::ui_surface::ToastTone::Success,
                    NoticeKind::Error => crate::theme::ui_surface::ToastTone::Error,
                    NoticeKind::Info => crate::theme::ui_surface::ToastTone::Info,
                };
                let update_panel_visible = !self.file_drawer_open && self.update_panel.is_open();
                root.child(
                    crate::theme::ui_surface::render_toast_overlay(
                        theme,
                        tone,
                        notice.text.clone(),
                        20.0,
                        if update_panel_visible { 16.0 } else { 0.0 },
                        if update_panel_visible { 392.0 } else { 0.0 },
                    )
                    .id("console-notice")
                    .test_support()
                    .aria_label(notice.text),
                )
            })
    }
}
