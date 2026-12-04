//! 远程桌面会话窗口的交互编排、焦点管理与键鼠事件派发方法。
//!
//! 显示、画质、音频、窗口与安全控制命令拆离在 `session/actions_controls.rs`；
//! 本文件聚焦控制中心开关与键盘导航、全屏/缩放/观看模式切换、安全电源确认与远端键鼠事件派发。
//!
//! @author kongweiguang

use gpui_kit::{
    Context, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseButton, Pixels, Point, Window,
};
use nndesk_application::{KeyState, RemotePowerAction};
use nndesk_domain::{AccessMode, CursorMode};

use crate::session::{
    RemoteSessionView,
    capabilities::{BannerTone, SessionFeature},
    control_center::ControlCenterEntry,
    input_bridge::{KeyDispatchOutcome, LocalShortcutAction},
    video_canvas::{ScaleMode, map_window_point},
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

    /// 关闭控制中心菜单及其二级子菜单（无窗口引用路径）。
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

    /// 统一恢复远程画布焦点、键盘系统热键捕获与底层 OS 钩子状态；
    /// 仅在推流中、完全控制模式且无任何遮挡弹窗/菜单时重新开启捕获，避免关闭菜单后系统快捷键永久失灵。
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

    /// 统一开关顶栏显示器选择器浮层：打开时释放输入守卫并关闭其余浮层，关闭时归还画布焦点与输入捕获。
    pub(crate) fn toggle_display_picker_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = !self.display_picker_open;
        self.display_picker_open = next;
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

    /// 统一开关顶栏安全状态浮层：打开时释放输入守卫并关闭其余浮层，关闭时归还画布焦点与输入捕获。
    pub(crate) fn toggle_security_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.security_popover_open;
        self.security_popover_open = next;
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

    /// 从失败/中断覆盖层触发单次防重入重连请求，避免连续点击或连按回车重复派发重连任务。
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

    /// 切换独占全屏模式并启动携带 `generation` 的 `2500ms` 顶部悬浮栏自动淡出计时器。
    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_active = !window.is_fullscreen();
        window.toggle_fullscreen();
        let generation = self.fullscreen_hud.set_active(next_active);
        if next_active {
            self.schedule_fullscreen_auto_hide(generation, cx);
        }
        cx.notify();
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
            self.show_banner_note("已切换至观看模式（屏蔽远端键鼠输入）", cx);
        } else {
            self.local_view_only_override = false;
            self.snapshot.access_mode = self.granted_access_mode;
            self.input_bridge
                .set_capturing(self.capture_system_combos && self.is_streaming());
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            self.show_banner_note("已恢复完全控制模式", cx);
        }
    }

    /// 切换「发送系统快捷键到被控端」（`NndeskRemoteCaptured` 作用域与 OS 键盘钩子）开关。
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

    /// 向远端发送安全组合键 `Ctrl+Alt+Del`（受远端能力门控，以真实 Ack 确认执行结果）。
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

    /// 响应画布悬停进入/离开：离开画布立即清空本地指针并恢复系统光标，避免光标永久消失。
    pub(crate) fn handle_canvas_hover(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if !hovered && self.local_pointer_canvas.take().is_some() {
            self.sync_local_cursor_visibility();
            cx.notify();
        }
    }

    /// 处理鼠标移动：同步 0ms 本地硬件光标位置，并按桌面/游戏模式向远端发送坐标或相对位移。
    pub(crate) fn handle_mouse_move(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(bounds) = self.canvas_bounds {
            self.local_pointer_canvas = Some((
                f32::from(position.x - bounds.origin.x),
                f32::from(position.y - bounds.origin.y),
            ));
        }
        self.sync_local_cursor_visibility();
        if self.should_render_custom_cursor() {
            cx.notify();
        }

        if !self.is_streaming() || self.pending_power_confirm.is_some() {
            return;
        }
        if self.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked {
            if let Some((dx, dy)) = self.input_bridge.on_relative_mouse_move(
                f32::from(position.x),
                f32::from(position.y),
                self.snapshot.access_mode,
            ) {
                let _ = self.bridge.send_mouse_relative(dx, dy);
            }
            return;
        }
        let Some(coord) = map_window_point(self, position) else {
            return;
        };
        if let Some(allowed) = self
            .input_bridge
            .on_mouse_move(coord, self.snapshot.access_mode)
        {
            let display_id = self.snapshot.active_display_id.unwrap_or(0);
            let _ = self
                .bridge
                .send_mouse_move(display_id, allowed.x, allowed.y);
        }
    }

    /// 处理鼠标按下与抬起，经由 `InputBridge` 严格执行观看模式屏蔽与可靠通道发送。
    pub(crate) fn handle_mouse_button(
        &mut self,
        button: MouseButton,
        state: KeyState,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if !self.is_streaming() {
            return;
        }
        let coord = map_window_point(self, position);
        let display_id = self.snapshot.active_display_id.unwrap_or(0);
        if let Some(event) = self.input_bridge.on_mouse_button(
            button,
            state,
            display_id,
            coord,
            self.snapshot.access_mode,
        ) {
            let _ = self.bridge.send_reliable_input(event);
            cx.stop_propagation();
        }
    }

    /// 处理在画布外抬起的鼠标按钮：仅释放曾经在画布内按下的拖拽按钮，绝不截断顶栏等外部 UI 点击事件冒泡。
    pub(crate) fn handle_mouse_button_out(
        &mut self,
        button: MouseButton,
        position: Point<Pixels>,
        _cx: &mut Context<Self>,
    ) {
        if !self.is_streaming() {
            return;
        }
        let coord = map_window_point(self, position);
        let display_id = self.snapshot.active_display_id.unwrap_or(0);
        if let Some(event) = self.input_bridge.on_mouse_button(
            button,
            KeyState::Released,
            display_id,
            coord,
            self.snapshot.access_mode,
        ) {
            let _ = self.bridge.send_reliable_input(event);
        }
    }

    /// 处理键盘按下：弹层展开时优先服务本地交互，否则先检保留快捷键再透传远端并阻止本地默认焦点/菜单导航。
    pub(crate) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_power_confirm.is_some() {
            let key = event.keystroke.key.to_ascii_lowercase();
            if matches!(key.as_str(), "escape" | "esc") {
                self.pending_power_confirm = None;
                self.sync_local_cursor_visibility();
                window.focus(&self.focus_handle, cx);
                self.sync_os_input_hooks(window);
                cx.notify();
            }
            cx.stop_propagation();
            window.prevent_default();
            return;
        }
        if (self.display_picker_open || self.security_popover_open)
            && matches!(
                event.keystroke.key.to_ascii_lowercase().as_str(),
                "escape" | "esc"
            )
        {
            self.display_picker_open = false;
            self.security_popover_open = false;
            self.sync_local_cursor_visibility();
            window.focus(&self.focus_handle, cx);
            self.sync_os_input_hooks(window);
            cx.notify();
            cx.stop_propagation();
            window.prevent_default();
            return;
        }
        if self.control_center.open && self.handle_control_center_key(event, window, cx) {
            return;
        }
        match self.input_bridge.on_key_down(
            &event.keystroke,
            self.snapshot.access_mode,
            self.is_streaming(),
            event.prefer_character_input,
        ) {
            KeyDispatchOutcome::LocalShortcut { action, pre_events } => {
                for pre in pre_events {
                    let _ = self.bridge.send_reliable_input(pre);
                }
                if !event.is_held {
                    self.execute_local_shortcut(action, window, cx);
                }
                cx.stop_propagation();
                window.prevent_default();
            }
            KeyDispatchOutcome::RemoteEvents(events) => {
                if self.is_streaming() {
                    for item in events {
                        let _ = self.bridge.send_reliable_input(item);
                    }
                    cx.stop_propagation();
                    window.prevent_default();
                }
            }
            KeyDispatchOutcome::Ignored => {}
        }
    }

    /// 处理键盘抬起并透传可靠释放事件，同时调用 `window.prevent_default()` 防止 `Tab`/`Alt` 触发本地菜单导航。
    pub(crate) fn handle_key_up(
        &mut self,
        event: &KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_streaming() {
            return;
        }
        if let Some(released) = self
            .input_bridge
            .on_key_up(&event.keystroke, self.snapshot.access_mode)
        {
            let _ = self.bridge.send_reliable_input(released);
            cx.stop_propagation();
            window.prevent_default();
        }
    }

    /// 处理系统修饰键状态变化，差分同步远端修饰键避免漏释（含 macOS Cmd 吞键补偿）。
    ///
    /// 当画布聚焦且处于可控制推流态时阻止本地默认行为，防止裸按 `Alt` 激活本地 Windows `SC_KEYMENU`。
    pub(crate) fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !self.is_streaming() {
            return;
        }
        let events = self
            .input_bridge
            .on_modifiers_changed(event.modifiers, self.snapshot.access_mode);
        for item in events {
            let _ = self.bridge.send_reliable_input(item);
        }
        if self.is_canvas_input_active(window) {
            window.prevent_default();
        }
    }

    /// 控制中心菜单展开时的方向键、回车与 Escape 导航处理。
    fn handle_control_center_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match event.keystroke.key.to_ascii_lowercase().as_str() {
            "escape" | "esc" => self.close_control_center_with_focus(window, cx),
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
                    self.control_center.open_submenu = Some(entry);
                    if entry == ControlCenterEntry::VirtualDisplay {
                        self.request_display_modes_if_needed();
                    }
                    cx.notify();
                }
            }
            "right" | "arrowright" => {
                self.control_center.open_submenu = None;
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
                    self.control_center.open_submenu = Some(other);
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
    fn execute_local_shortcut(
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
                let next_mode = match self.snapshot.profile.cursor_mode {
                    CursorMode::DesktopLocal => CursorMode::GameRelativeLocked,
                    CursorMode::GameRelativeLocked => CursorMode::DesktopLocal,
                };
                self.set_cursor_mode(next_mode, Some(window), cx);
            }
            LocalShortcutAction::ToggleTelemetryHud => self.toggle_telemetry_hud(cx),
            LocalShortcutAction::SendCtrlAltDel => self.send_ctrl_alt_del(Some(window), cx),
            LocalShortcutAction::ToggleMiniWindow => self.toggle_mini_window_mode(cx),
            LocalShortcutAction::ToggleGameMode => self.toggle_game_mode(Some(window), cx),
        }
    }
}
