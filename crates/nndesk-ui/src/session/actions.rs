//! 远程桌面会话窗口的弹层开关、焦点归还、本地快捷键路由与安全电源/终端工具动作。
//!
//! 键鼠事件派发拆离在 `session/actions_input.rs`，画质/音频/安全控制拆离在 `session/actions_controls.rs`，
//! 多屏与虚拟屏拆离在 `session/actions_display.rs`。
//!
//! @author kongweiguang

use gpui_kit::{Context, KeyDownEvent, Window};
use nndesk_application::RemotePowerAction;
use nndesk_domain::AccessMode;

use crate::session::{
    RemoteSessionView,
    capabilities::{BannerTone, SessionFeature},
    control_center::ControlCenterEntry,
    input_bridge::LocalShortcutAction,
    video_canvas::ScaleMode,
};

impl RemoteSessionView {
    /// 切换控制中心弹出菜单开关并同步通知全屏悬浮栏保活、本地光标显隐与底层 OS 钩子状态。
    pub(crate) fn toggle_control_center(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.control_center.open {
            if let Some(window) = window {
                self.close_control_center_with_focus(window, cx);
            } else {
                self.close_control_center(cx);
            }
        } else {
            self.display_picker_open = false;
            self.security_popover_open = false;
            self.tab_context_menu_for = None;
            self.release_input_guard(cx);
            self.control_center.open_menu();
            self.fullscreen_hud.set_menu_open(true);
            self.sync_local_cursor_visibility();
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            cx.notify();
        }
    }

    /// 关闭控制中心菜单及其二/三级子菜单（无窗口引用路径）。
    pub(crate) fn close_control_center(&mut self, cx: &mut Context<Self>) {
        self.control_center.close_menu();
        self.fullscreen_hud.set_menu_open(false);
        self.sync_local_cursor_visibility();
        cx.notify();
    }

    /// 关闭控制中心菜单、将键盘焦点安全归还远程画布并立即恢复键盘捕获与底层 OS 键鼠钩子。
    pub(crate) fn close_control_center_with_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_control_center(cx);
        self.restore_canvas_capture_state(window, cx);
    }

    /// 统一恢复远程画布焦点、键盘系统热键捕获与底层 OS 钩子状态。
    pub(crate) fn restore_canvas_capture_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_capture = self.capture_system_combos
            && self.is_streaming()
            && self.snapshot.access_mode == AccessMode::FullControl
            && !self.has_blocking_overlay();
        self.input_bridge.set_capturing(should_capture);
        window.focus(&self.focus_handle, cx);
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);
        cx.notify();
    }

    /// 开关顶栏多屏页签右键上下文菜单。
    pub(crate) fn open_tab_context_menu(
        &mut self,
        display_id: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tab_context_menu_for == Some(display_id) {
            self.tab_context_menu_for = None;
            self.restore_canvas_capture_state(window, cx);
        } else {
            self.tab_context_menu_for = Some(display_id);
            self.display_picker_open = false;
            self.security_popover_open = false;
            self.close_control_center(cx);
            self.release_input_guard(cx);
            self.sync_os_input_hooks(window);
            cx.notify();
        }
    }

    /// 统一开关顶栏显示器选择器浮层。
    pub(crate) fn toggle_display_picker_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = !self.display_picker_open;
        self.display_picker_open = next;
        self.tab_context_menu_for = None;
        if next {
            self.security_popover_open = false;
            self.close_control_center(cx);
            self.release_input_guard(cx);
            self.sync_os_input_hooks(window);
            cx.notify();
        } else {
            self.restore_canvas_capture_state(window, cx);
        }
    }

    /// 统一开关顶栏安全状态浮层。
    pub(crate) fn toggle_security_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.security_popover_open;
        self.security_popover_open = next;
        self.tab_context_menu_for = None;
        if next {
            self.display_picker_open = false;
            self.close_control_center(cx);
            self.release_input_guard(cx);
            self.sync_os_input_hooks(window);
            cx.notify();
        } else {
            self.restore_canvas_capture_state(window, cx);
        }
    }

    /// 从失败/中断覆盖层触发单次防重入重连请求。
    pub(crate) fn trigger_reconnect_from_overlay(&mut self, cx: &mut Context<Self>) {
        if self.reconnect_in_flight {
            return;
        }
        self.reconnect_in_flight = true;
        cx.notify();
        if let Err(err) = self.bridge.reconnect() {
            self.reconnect_in_flight = false;
            self.show_error_banner(err, cx);
        }
    }

    /// 切换独占全屏模式并启动 `2500ms` 顶部悬浮栏自动淡出计时器。
    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_active = !window.is_fullscreen();
        window.toggle_fullscreen();
        let generation = self.fullscreen_hud.set_active(next_active);
        if next_active {
            self.schedule_fullscreen_auto_hide(generation, cx);
        }
        cx.notify();
    }

    /// 切换全屏状态隐藏顶部悬浮球开关（对应 `Ctrl+Alt+G` 与更多菜单）。
    pub(crate) fn toggle_hide_fullscreen_strip(&mut self, cx: &mut Context<Self>) {
        let hidden = self.fullscreen_hud.toggle_hide_trigger_strip();
        self.show_banner_note(
            if hidden {
                "全屏收起时已隐藏顶部悬浮球（移至顶边或按快捷键仍可唤出）"
            } else {
                "已恢复显示全屏顶部悬浮球"
            },
            cx,
        );
    }

    /// 打开绑定当前会话的独立原生 GPUI 远程终端窗口（对应 `Ctrl+Alt+T` 与工具菜单）。
    pub(crate) fn open_remote_terminal_window(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
        let decision = self.feature_capability(SessionFeature::RemoteTerminal);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端被控主机暂未开启远程终端".to_owned()),
                cx,
            );
            return;
        }
        match self.bridge.open_remote_terminal() {
            Ok(()) => self.show_banner_note("已打开远程持久化终端窗口", cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 从控制中心外设菜单跳转打开主控台「设置 → 键盘」快捷键页。
    pub(crate) fn open_shortcut_settings_from_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_control_center_with_focus(window, cx);
        match self.bridge.open_shortcut_settings() {
            Ok(()) => self.show_banner_note("已打开主控台快捷键配置页", cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换画布缩放模式、归零 1:1 滚动偏移并关闭控制中心归还焦点。
    pub(crate) fn set_scale_mode(
        &mut self,
        mode: ScaleMode,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.scale_mode = mode;
        self.native_scroll = (0.0, 0.0);
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
    }

    /// 在完全控制模式与观看模式间安全切换；被控端仅授予观看权限时拒绝客户端越权升级。
    pub(crate) fn toggle_view_only_mode(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.granted_access_mode == AccessMode::ViewOnly {
            self.show_error_banner("当前会话由被控端限定为仅观看权限，无法切回控制模式", cx);
            return;
        }
        if self.snapshot.access_mode == AccessMode::FullControl {
            self.release_input_guard(cx);
            self.local_view_only_override = true;
            self.snapshot.access_mode = AccessMode::ViewOnly;
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            self.show_banner_note("已启用观看模式（屏蔽远端键鼠输入）", cx);
        } else {
            self.local_view_only_override = false;
            self.snapshot.access_mode = self.granted_access_mode;
            self.input_bridge
                .set_capturing(self.capture_system_combos && self.is_streaming());
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            self.show_banner_note("已退出观看模式，恢复完全控制", cx);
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
                "已开启发送系统快捷键到被控端"
            } else {
                "已关闭发送系统快捷键到被控端"
            },
            cx,
        );
    }

    /// 显隐右下角性能监控浮窗 (HUD)。
    pub(crate) fn toggle_telemetry_hud(&mut self, cx: &mut Context<Self>) {
        self.hud_visible = !self.hud_visible;
        cx.notify();
    }

    /// 打开危险电源动作（重启 / 关机）二次确认弹层并立即暂停远端输入钩子。
    pub(crate) fn open_power_confirm(
        &mut self,
        action: RemotePowerAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端不支持 Ctrl+Alt+Del 安全组合键".to_owned()),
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
                "已发送 Ctrl+Alt+Del 安全组合键请求，等待被控端确认…",
                cx,
            ),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 发送已经过二次确认的电源动作，归还画布焦点并等待被控端 `SystemControlAck` 反馈结果。
    pub(crate) fn execute_confirmed_power_action(
        &mut self,
        action: RemotePowerAction,
        pending_msg: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_power_confirm = None;
        self.sync_local_cursor_visibility();
        window.focus(&self.focus_handle, cx);
        self.sync_os_input_hooks(window);
        match self.bridge.send_power_action(action) {
            Ok(()) => self.show_banner_with_tone(BannerTone::Info, pending_msg, cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 处理拖拽到本地画布的文件路径上传请求。
    pub(crate) fn handle_dropped_files(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        let count = paths.len();
        match self.bridge.upload_dropped_files(paths) {
            Ok(()) => self.show_banner_note(format!("已加入 {count} 个拖拽文件至传输队列"), cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 原子触发断开会话并可选执行断开前自动锁屏，同时彻底释放 OS 键鼠钩子与本地光标隐藏状态。
    pub(crate) fn disconnect_session(&mut self, _reason: &str, cx: &mut Context<Self>) {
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

    /// 控制中心菜单展开时的方向键、回车与 Escape 导航处理。
    pub(crate) fn handle_control_center_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match event.keystroke.key.to_ascii_lowercase().as_str() {
            "escape" | "esc" => {
                if self.control_center.open_flyout.take().is_some() {
                    cx.notify();
                } else {
                    self.close_control_center_with_focus(window, cx);
                }
            }
            "up" | "arrowup" => {
                self.control_center.move_selection(-1);
                if self.control_center.open_submenu == Some(ControlCenterEntry::VirtualDisplay) {
                    self.request_display_modes_if_needed();
                }
                cx.notify();
            }
            "down" | "arrowdown" => {
                self.control_center.move_selection(1);
                if self.control_center.open_submenu == Some(ControlCenterEntry::VirtualDisplay) {
                    self.request_display_modes_if_needed();
                }
                cx.notify();
            }
            "left" | "arrowleft" => {
                let entry = self.control_center.active_entry();
                if entry.has_submenu() {
                    self.control_center.set_open_submenu(Some(entry));
                    if entry == ControlCenterEntry::VirtualDisplay {
                        self.request_display_modes_if_needed();
                    }
                    cx.notify();
                }
            }
            "right" | "arrowright" => {
                if self.control_center.open_flyout.take().is_none() {
                    self.control_center.set_open_submenu(None);
                }
                cx.notify();
            }
            "enter" | "return" => match self.control_center.active_entry() {
                ControlCenterEntry::NextDisplay => {
                    self.switch_next_display(cx);
                    self.close_control_center_with_focus(window, cx);
                }
                ControlCenterEntry::Fullscreen => {
                    self.close_control_center_with_focus(window, cx);
                    self.toggle_fullscreen(window, cx);
                }
                ControlCenterEntry::Disconnect => {
                    self.close_control_center(cx);
                    self.disconnect_session("用户主动退出远控", cx);
                }
                other if other.has_submenu() => {
                    self.control_center.set_open_submenu(Some(other));
                    if other == ControlCenterEntry::VirtualDisplay {
                        self.request_display_modes_if_needed();
                    }
                    cx.notify();
                }
                _ => {}
            },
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
            LocalShortcutAction::ToggleHideFullscreenStrip => self.toggle_hide_fullscreen_strip(cx),
            LocalShortcutAction::ToggleTelemetryHud => self.toggle_telemetry_hud(cx),
            LocalShortcutAction::SendCtrlAltDel => self.send_ctrl_alt_del(Some(window), cx),
            LocalShortcutAction::ToggleMiniWindow => self.toggle_mini_window_mode(cx),
            LocalShortcutAction::OpenRemoteTerminal => {
                self.open_remote_terminal_window(Some(window), cx)
            }
            LocalShortcutAction::ToggleViewOnly => self.toggle_view_only_mode(Some(window), cx),
        }
    }
}
