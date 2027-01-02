//! 会话观看模式、系统快捷键拦截、遥测浮层与电源/断开动作（自 `session/actions.rs` 拆离）。
//!
//! @author kongweiguang


use gpui_kit::{Context, KeyDownEvent, Window};
use nndesk_application::RemotePowerAction;
use nndesk_domain::AccessMode;

use crate::session::{
    RemoteSessionView,
    capabilities::{BannerTone, SessionFeature},
    control_center::ControlCenterTab,
    input_bridge::LocalShortcutAction,
};

impl RemoteSessionView {
    pub(crate) fn toggle_view_only_mode(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.granted_access_mode == AccessMode::ViewOnly {
            self.show_error_banner(
                crate::i18n::t("session.actions.view_only_locked_by_host"),
                cx,
            );
            return;
        }
        if self.snapshot.access_mode == AccessMode::FullControl {
            self.window_input_lock = false;
            self.input_temporarily_released = false;
            self.release_input_guard(cx);
            self.local_view_only_override = true;
            self.snapshot.access_mode = AccessMode::ViewOnly;
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            self.show_banner_note(crate::i18n::t("session.actions.view_only_enabled"), cx);
        } else {
            self.local_view_only_override = false;
            self.snapshot.access_mode = self.granted_access_mode;
            self.input_bridge
                .set_capturing(self.capture_system_combos && self.is_streaming());
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            self.show_banner_note(crate::i18n::t("session.actions.view_only_disabled"), cx);
        }
    }

    /// 切换「发送系统快捷键到被控端」开关。
    pub(crate) fn toggle_capture_system_combos(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.capture_system_combos = !self.capture_system_combos;
        if !self.capture_system_combos {
            self.release_input_guard(cx);
        } else if self.can_control_remote() {
            self.input_bridge.set_capturing(true);
        }
        if let Some(window) = window {
            self.sync_os_input_hooks(window);
        }
        self.show_banner_note(
            if self.capture_system_combos {
                crate::i18n::t("session.actions.syskeys_enabled")
            } else {
                crate::i18n::t("session.actions.syskeys_disabled")
            },
            cx,
        );
    }

    /// 显隐右下角性能监控浮窗 (HUD) 并立即同步持久化全局偏好。
    pub(crate) fn toggle_telemetry_hud(&mut self, cx: &mut Context<Self>) {
        self.hud_visible = !self.hud_visible;
        self.bridge.set_show_telemetry_hud(self.hud_visible);
        cx.notify();
    }

    /// 打开危险电源动作（重启 / 关机）二次确认弹层并立即收起顶栏/控制中心弹层、暂停远端输入钩子。
    pub(crate) fn open_power_confirm(
        &mut self,
        action: RemotePowerAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_topbar_popovers();
        self.close_control_center(cx);
        self.release_input_guard(cx);
        self.pending_power_confirm = Some(action);
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);
        cx.notify();
    }

    /// 向远端发送安全组合键 `Ctrl+Alt+Del`。
    pub(crate) fn send_ctrl_alt_del(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
        let decision = self.feature_capability(SessionFeature::CtrlAltDel);
        if !decision.enabled {
            self.show_error_banner(
                decision.disabled_reason.unwrap_or_else(|| {
                    crate::i18n::t("session.actions.cad_unsupported").to_owned()
                }),
                cx,
            );
            return;
        }
        match self
            .bridge
            .send_power_action(RemotePowerAction::SendCtrlAltDel)
        {
            Ok(()) => self.show_banner_with_tone(
                BannerTone::Info,
                crate::i18n::t("session.actions.cad_sent"),
                cx,
            ),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 发送已经过二次确认的电源动作，完整恢复画布焦点、键盘捕获与 OS 钩子并等待被控端 `SystemControlAck` 反馈。
    pub(crate) fn execute_confirmed_power_action(
        &mut self,
        action: RemotePowerAction,
        pending_msg: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_power_confirm = None;
        self.restore_canvas_capture_state(window, cx);
        match self.bridge.send_power_action(action) {
            Ok(()) => self.show_banner_with_tone(BannerTone::Info, pending_msg, cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 处理拖拽到本地画布指定归一化落点 `(display_id, x_norm, y_norm)` 的文件上传请求。
    pub(crate) fn handle_dropped_files_at(
        &mut self,
        paths: Vec<String>,
        drop_target: Option<(u16, u16, u16)>,
        cx: &mut Context<Self>,
    ) {
        let count = paths.len();
        match self.bridge.upload_dropped_files_at(paths, drop_target) {
            Ok(()) => self.show_banner_note(
                crate::i18n::tf(
                    "session.actions.dropped_files_queued",
                    &[("count", &count.to_string())],
                ),
                cx,
            ),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 原子触发断开会话并可选执行断开前自动锁屏，同时彻底释放顶栏弹层、OS 键鼠钩子与本地光标隐藏状态。
    pub(crate) fn disconnect_session(&mut self, _reason: &str, cx: &mut Context<Self>) {
        // 主动断开立即取消等待首帧定时器与重连保险丝，避免会话关闭后旧任务仍尝试唤醒视图。
        self.clear_waiting_frame_overlay_state();
        self.reconnect_in_flight = false;
        self.reconnect_guard_timer = None;
        self.close_topbar_popovers();
        self.window_input_lock = false;
        self.pre_fullscreen_window_input_lock = None;
        self.input_temporarily_released = false;
        self.local_pointer_canvas = None;
        self.sync_local_cursor_visibility();
        self.reset_os_input_hooks();
        self.release_input_guard(cx);
        let lock_before_disconnect = self.lock_on_disconnect && self.can_control_remote();
        if let Err(err) = self
            .bridge
            .disconnect_with_auto_lock(lock_before_disconnect)
        {
            self.show_error_banner(err, cx);
        }
    }

    /// 控制中心展开时的轻量键盘导航：支持 `←`/`→` 与数字键 `1`~`5` 切换 5 个分段标签页及 `Esc` 收起。
    pub(crate) fn handle_control_center_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let m = event.keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return false;
        }
        match event.keystroke.key.to_ascii_lowercase().as_str() {
            "escape" | "esc" => {
                let _ = self.dismiss_top_overlay_on_escape(window, cx);
            }
            "left" | "arrowleft" => {
                if self.control_center.step_tab(-1) {
                    let tab = self.control_center.active_tab;
                    self.on_control_center_tab_changed(tab);
                    cx.notify();
                }
            }
            "right" | "arrowright" => {
                if self.control_center.step_tab(1) {
                    let tab = self.control_center.active_tab;
                    self.on_control_center_tab_changed(tab);
                    cx.notify();
                }
            }
            "1" => self.select_control_center_tab(ControlCenterTab::Quality, cx),
            "2" => self.select_control_center_tab(ControlCenterTab::Display, cx),
            "3" => self.select_control_center_tab(ControlCenterTab::Audio, cx),
            "4" => self.select_control_center_tab(ControlCenterTab::Security, cx),
            "5" => self.select_control_center_tab(ControlCenterTab::Tools, cx),
            _ => return false,
        }
        cx.stop_propagation();
        window.prevent_default();
        true
    }

    /// 执行已拦截的最高优先级本地保留组合键动作。
    pub(crate) fn execute_local_shortcut(
        &mut self,
        action: LocalShortcutAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            LocalShortcutAction::ToggleFullscreen => self.toggle_fullscreen(window, cx),
            LocalShortcutAction::PrevDisplay => self.switch_prev_display(cx),
            LocalShortcutAction::NextDisplay => self.switch_next_display(cx),
            LocalShortcutAction::ToggleControlCenter => {
                self.toggle_control_center(Some(window), cx)
            }
            LocalShortcutAction::ToggleCursorMode => {
                self.toggle_game_pointer_lock(Some(window), cx)
            }
            LocalShortcutAction::ToggleWindowInputLock => {
                self.toggle_window_input_lock(Some(window), cx)
            }
            LocalShortcutAction::ToggleHideFullscreenStrip => self.toggle_hide_fullscreen_strip(cx),
            LocalShortcutAction::ToggleTelemetryHud => self.toggle_telemetry_hud(cx),
            LocalShortcutAction::SendCtrlAltDel => self.send_ctrl_alt_del(Some(window), cx),
            LocalShortcutAction::ToggleMiniWindow => self.toggle_mini_window_mode(window, cx),
            LocalShortcutAction::OpenRemoteTerminal => {
                self.open_remote_terminal_window(Some(window), cx)
            }
            LocalShortcutAction::DisconnectSession => self
                .disconnect_session(crate::i18n::t("session.actions.disconnect_by_shortcut"), cx),
            LocalShortcutAction::ToggleViewOnly => self.toggle_view_only_mode(Some(window), cx),
        }
    }
}
