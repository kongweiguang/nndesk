//! 远程桌面会话窗口的弹层开关、焦点归还、本地快捷键路由与安全电源/终端工具动作。
//!
//! 键鼠事件派发拆离在 `session/actions_input.rs`，画质/音频/安全控制拆离在 `session/actions_controls.rs`，
//! 多屏与虚拟屏拆离在 `session/actions_display.rs`。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{Context, Window};

use crate::session::{
    RemoteSessionView, TopbarPopover, capabilities::SessionFeature,
    capture_policy::can_open_session_topbar_popovers, control_center::ControlCenterTab,
    video_canvas::ScaleMode,
};

/// 手动重连 UI 保险丝超时：略大于桥接侧 25s 有界重连截止时间，兜底保证按钮绝不永久转圈。
pub const RECONNECT_UI_GUARD_TIMEOUT: Duration = Duration::from_secs(30);

/// 手动重连 UI 保险丝超时后向用户展示的恢复提示文案。
pub const RECONNECT_UI_TIMEOUT_MESSAGE: &str = "重新连接超时，请检查网络后重试";

/// 消费桥接侧异步重连失败反馈：收到错误时必须清除在途标记，并返回待展示给用户的错误文案。
pub fn apply_reconnect_bridge_feedback(
    reconnect_in_flight: &mut bool,
    bridge_error: Option<String>,
) -> Option<String> {
    let error = bridge_error?;
    *reconnect_in_flight = false;
    Some(error)
}

/// 判定重连 UI 保险丝定时器是否应结束当前在途态：仅同一尝试且仍在途时生效，避免旧任务误清新重连。
pub const fn should_finish_reconnect_guard(
    attempt_matches: bool,
    generation_matches: bool,
    in_flight: bool,
) -> bool {
    attempt_matches && generation_matches && in_flight
}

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
            if !can_open_session_topbar_popovers(self.snapshot.phase) {
                return;
            }
            self.close_topbar_popovers();
            self.release_input_guard(cx);
            self.refresh_cached_audio_devices();
            self.control_center.open_menu();
            self.fullscreen_hud.set_menu_open(true);
            self.sync_local_cursor_visibility();
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            cx.notify();
        }
    }

    /// 刷新本地音频输出与输入设备列表缓存（打开控制中心时执行一次，避免 `render()` 热路径每帧枚举 COM/WASAPI）。
    pub(crate) fn refresh_cached_audio_devices(&mut self) {
        self.cached_audio_output_devices = self.bridge.audio_output_devices();
        self.cached_audio_input_devices = self.bridge.audio_input_devices();
    }

    /// 切换控制中心分段标签页，按需刷新目标分页依赖的显示模式或本地音频设备列表缓存。
    pub(crate) fn select_control_center_tab(
        &mut self,
        tab: ControlCenterTab,
        cx: &mut Context<Self>,
    ) {
        if self.control_center.select_tab(tab) {
            self.on_control_center_tab_changed(tab);
            cx.notify();
        }
    }

    /// 切换至目标分页时按需触发一次远端显示模式或本地音频设备列表刷新。
    pub(crate) fn on_control_center_tab_changed(&mut self, tab: ControlCenterTab) {
        match tab {
            ControlCenterTab::Display => self.request_display_modes_if_needed(),
            ControlCenterTab::Audio => self.refresh_cached_audio_devices(),
            _ => {}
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

    /// 统一互斥切换任意顶栏弹出层（安全状态 / 网络详情 / 显示器选择器 / 页签右键菜单）：
    /// - 再次点击同一触发器时收起并完整归还画布焦点与键鼠钩子；
    /// - 切换到其他弹层时自动互斥替换旧顶栏弹层与控制中心，并安全释放远端修饰键防止卡键。
    pub(crate) fn toggle_topbar_popover(
        &mut self,
        target: TopbarPopover,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_topbar_popover == Some(target) {
            self.active_topbar_popover = None;
            self.restore_canvas_capture_state(window, cx);
        } else {
            if !can_open_session_topbar_popovers(self.snapshot.phase) {
                return;
            }
            self.active_topbar_popover = Some(target);
            self.close_control_center(cx);
            self.release_input_guard(cx);
            self.sync_os_input_hooks(window);
            cx.notify();
        }
    }

    /// 开关顶栏多屏页签右键上下文菜单。
    pub(crate) fn open_tab_context_menu(
        &mut self,
        display_id: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_topbar_popover(TopbarPopover::TabContext(display_id), window, cx);
    }

    /// 统一开关顶栏显示器选择器浮层。
    pub(crate) fn toggle_display_picker_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_topbar_popover(TopbarPopover::DisplayPicker, window, cx);
    }

    /// 统一开关顶栏安全状态浮层。
    pub(crate) fn toggle_security_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_topbar_popover(TopbarPopover::Security, window, cx);
    }

    /// 统一开关顶栏信号格「网络与画面详情」浮层。
    pub(crate) fn toggle_network_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_topbar_popover(TopbarPopover::NetworkStats, window, cx);
    }

    /// 从失败/中断覆盖层触发单次防重入重连请求，并挂载带尝试序号与代次守卫的有界 UI 保险丝。
    pub(crate) fn trigger_reconnect_from_overlay(&mut self, cx: &mut Context<Self>) {
        self.trigger_overlay_reconnect_inner(false, None, cx);
    }

    /// 经用户在冲突覆盖层显式点击「确认接管」后发起带 `force_takeover = true` 的单次防重入接管重连。
    pub(crate) fn trigger_takeover_from_overlay(&mut self, cx: &mut Context<Self>) {
        self.trigger_overlay_reconnect_inner(true, None, cx);
    }

    /// 经用户在认证失败覆盖层重新输入凭据后发起原地重连；仅在桥接受理成功后清空输入框。
    pub(crate) fn trigger_reconnect_with_credential_from_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self.failed_auth_input.read(cx).value().to_string();
        let trimmed = raw.trim().to_owned();
        if trimmed.is_empty() {
            self.trigger_overlay_reconnect_inner(false, None, cx);
            return;
        }
        let remember = self.failed_auth_remember;
        let ok = self.trigger_overlay_reconnect_inner(false, Some((trimmed, remember)), cx);
        if ok {
            self.failed_auth_input
                .update(cx, |input, cx| input.set_value(String::new(), window, cx));
            self.failed_auth_remember = false;
        }
    }

    /// 统一驱动覆盖层重连、显式接管重连或携新凭据重连，复用防重入、代次守卫与 25s UI 保险丝。
    fn trigger_overlay_reconnect_inner(
        &mut self,
        force_takeover: bool,
        credential: Option<(String, bool)>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.reconnect_in_flight {
            return false;
        }
        self.reconnect_in_flight = true;
        self.reconnect_attempt_id = self.reconnect_attempt_id.wrapping_add(1);
        let attempt_id = self.reconnect_attempt_id;
        self.reconnect_guard_timer = None;
        cx.notify();
        let dispatch_res = if let Some((secret, remember)) = credential {
            self.bridge.reconnect_with_credential(secret, remember)
        } else if force_takeover {
            self.bridge.reconnect_with_takeover()
        } else {
            self.bridge.reconnect()
        };
        if let Err(err) = dispatch_res {
            self.reconnect_in_flight = false;
            self.show_error_banner(err, cx);
            return false;
        }
        let generation = self.snapshot.generation;
        self.reconnect_guard_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(RECONNECT_UI_GUARD_TIMEOUT)
                .await;
            let _ = this.update(cx, |view, cx| {
                if !should_finish_reconnect_guard(
                    view.reconnect_attempt_id == attempt_id,
                    view.snapshot.generation == generation,
                    view.reconnect_in_flight,
                ) {
                    return;
                }
                view.reconnect_in_flight = false;
                view.reconnect_guard_timer = None;
                view.show_error_banner(crate::i18n::t("session.actions.reconnect_ui_timeout"), cx);
            });
        }));
        true
    }

    /// 鼠标与快捷键共享同一原生请求入口；合并在途请求，由窗口确认后的渲染帧统一切换布局。
    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .fullscreen_hud
            .request_toggle(window.is_fullscreen(), std::time::Instant::now())
        {
            return;
        }
        self.close_topbar_popovers();
        self.close_control_center(cx);
        window.toggle_fullscreen();
        self.restore_canvas_capture_state(window, cx);
    }

    /// 切换「隐藏全屏顶部提示条」开关（对应 `Ctrl+Alt+G` 与工具页）。
    pub(crate) fn toggle_hide_fullscreen_strip(&mut self, cx: &mut Context<Self>) {
        let hidden = self.fullscreen_hud.toggle_hide_trigger_strip();
        self.show_banner_note(
            if hidden {
                crate::i18n::t("session.actions.fullscreen_strip_hidden")
            } else {
                crate::i18n::t("session.actions.fullscreen_strip_shown")
            },
            cx,
        );
    }

    /// 打开绑定当前会话的独立原生 GPUI 远程终端窗口（对应 `Ctrl+Alt+T` 与工具菜单）；
    /// 成功打开新窗时释放钩子避免跨窗抢夺光标，能力不足或桥接失败时完整归还画布焦点与键鼠捕获态。
    pub(crate) fn open_remote_terminal_window(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let decision = self.feature_capability(SessionFeature::RemoteTerminal);
        if !decision.enabled {
            if let Some(window) = window {
                self.close_control_center_with_focus(window, cx);
            } else {
                self.close_control_center(cx);
            }
            self.show_error_banner(
                decision.disabled_reason.unwrap_or_else(|| {
                    crate::i18n::t("session.actions.remote_terminal_unsupported").to_owned()
                }),
                cx,
            );
            return;
        }
        match self.bridge.open_remote_terminal() {
            Ok(()) => {
                self.close_control_center(cx);
                self.reset_os_input_hooks();
                self.show_banner_note(crate::i18n::t("session.actions.remote_terminal_opened"), cx);
            }
            Err(err) => {
                if let Some(window) = window {
                    self.close_control_center_with_focus(window, cx);
                } else {
                    self.close_control_center(cx);
                }
                self.show_error_banner(err, cx);
            }
        }
    }

    /// 从控制中心外设菜单跳转打开主控台「设置 → 键盘」快捷键页；
    /// 成功跳转时释放钩子避免跨窗抢夺光标，桥接失败时恢复画布焦点与键鼠捕获态。
    pub(crate) fn open_shortcut_settings_from_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.open_shortcut_settings() {
            Ok(()) => {
                self.close_control_center(cx);
                self.reset_os_input_hooks();
                self.show_banner_note(
                    crate::i18n::t("session.actions.shortcut_settings_opened"),
                    cx,
                );
            }
            Err(err) => {
                self.close_control_center_with_focus(window, cx);
                self.show_error_banner(err, cx);
            }
        }
    }

    /// 切换画布缩放模式、归零 1:1 滚动偏移并立即后台持久化，同时关闭控制中心归还焦点。
    pub(crate) fn set_scale_mode(
        &mut self,
        mode: ScaleMode,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.scale_mode = mode;
        self.native_scroll = (0.0, 0.0);
        self.bridge.set_remembered_scale_mode(mode);
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
    }
}
