//! 远程桌面会话窗口 `Render` 与底层光标/钩子状态同步实现。
//!
//! 拆离自 `session/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{Context, IntoElement, Render, Window, deferred, div, prelude::*, px};
use nndesk_domain::{CursorMode, SessionPhase};

use crate::{
    session::{
        DEFERRED_PRIORITY_MODAL, DEFERRED_PRIORITY_TOAST, RemoteSessionView,
        capabilities::{BannerTone, should_refresh_local_display_spec},
        control_center, fullscreen_hud,
        lifecycle::resolve_window_local_display_spec,
        overlays::{
            self, render_phase_overlay, render_power_confirm_overlay, render_uac_warning_bar,
        },
        telemetry_hud::{self, should_render_telemetry_hud},
        topbar,
        video_canvas::{self, ViewportGeometry},
    },
    theme::ThemeTokens,
};

impl RemoteSessionView {
    /// 判断画布当前是否处于可激活系统键盘钩子与游戏相对锁鼠的活跃聚焦控制态。
    pub(crate) fn is_canvas_input_active(&self, window: &Window) -> bool {
        self.can_control_remote()
            && !self.has_blocking_overlay()
            && self.focus_handle.is_focused(window)
    }

    /// 将当前画布活跃状态同步到底层 OS 键盘钩子与游戏相对锁鼠桥接，仅在状态变化时下发避免抖动。
    pub(crate) fn sync_os_input_hooks(&mut self, window: &Window) {
        let canvas_active = self.is_canvas_input_active(window);
        let hook_state = (canvas_active, self.capture_system_combos);
        if self.last_hook_state != Some(hook_state) {
            self.last_hook_state = Some(hook_state);
            self.bridge
                .set_keyboard_hook_state(canvas_active, self.capture_system_combos);
        }
        let pointer_lock =
            canvas_active && self.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked;
        if self.last_pointer_lock_state != Some(pointer_lock) {
            self.last_pointer_lock_state = Some(pointer_lock);
            self.bridge.set_pointer_lock_active(pointer_lock);
        }
    }

    /// 强制解除底层 OS 系统键盘钩子与指针锁定（失焦、断线或视图销毁时调用，彻底防止钩子泄漏）。
    pub(crate) fn reset_os_input_hooks(&mut self) {
        let off_hook = (false, self.capture_system_combos);
        if self.last_hook_state != Some(off_hook) {
            self.last_hook_state = Some(off_hook);
            self.bridge
                .set_keyboard_hook_state(false, self.capture_system_combos);
        }
        if self.last_pointer_lock_state != Some(false) {
            self.last_pointer_lock_state = Some(false);
            self.bridge.set_pointer_lock_active(false);
        }
    }

    /// 同步本地系统光标显隐状态：启用自定义光标叠加时隐藏冗余系统光标，移出画布或弹窗时立即恢复。
    pub(crate) fn sync_local_cursor_visibility(&mut self) {
        let should_hide = self.should_render_custom_cursor();
        if should_hide != self.local_cursor_hidden {
            self.local_cursor_hidden = should_hide;
            self.bridge.set_local_cursor_hidden(should_hide);
        }
    }

    /// 执行失焦/切换/断线防卡键守卫：清空本地追踪键并在可控制态仅发送一次 `ReleaseAllModifiers`。
    pub(crate) fn release_input_guard(&mut self, cx: &mut Context<Self>) {
        let can_send = self.can_control_remote();
        let events = self.input_bridge.on_focus_lost(self.snapshot.access_mode);
        if can_send {
            for event in events {
                let _ = self.bridge.send_reliable_input(event);
            }
        }
        cx.notify();
    }

    /// 启动携带代次守卫的 `2500ms` 全屏顶部悬浮栏自动淡出定时器。
    pub(crate) fn schedule_fullscreen_auto_hide(&self, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(fullscreen_hud::FULLSCREEN_INITIAL_REVEAL_DURATION)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.fullscreen_hud.on_initial_reveal_timeout(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 与操作系统原生窗口全屏态保持单一真值同步。
    fn sync_window_fullscreen(&mut self, window_fullscreen: bool, cx: &mut Context<Self>) {
        if let Some(generation) = self
            .fullscreen_hud
            .sync_with_window_fullscreen(window_fullscreen)
            && window_fullscreen
        {
            self.schedule_fullscreen_auto_hide(generation, cx);
        }
    }
}

impl Render for RemoteSessionView {
    /// 绘制前回收退休视频/光标纹理、同步 DPI 与 OS 输入钩子、消费待处理 Ack，再组合整窗界面。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame_store.flush_retired(window);
        self.cursor_overlay.flush_retired(window);
        let current_scale_factor = window.scale_factor();
        if should_refresh_local_display_spec(self.window_scale_factor, current_scale_factor) {
            self.local_display_spec =
                resolve_window_local_display_spec(self.bridge.as_ref(), window, cx);
            if let Some(bounds) = self.canvas_bounds {
                let res = self.effective_resolution();
                self.native_scroll = ViewportGeometry::clamp_native_scroll_with_scale(
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height),
                    res.0,
                    res.1,
                    current_scale_factor,
                    self.native_scroll,
                );
            }
        }
        self.drain_and_apply_system_control_acks(cx);
        self.sync_window_fullscreen(window.is_fullscreen(), cx);
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);

        let theme = ThemeTokens::current(window, cx);
        let fullscreen = self.fullscreen_hud.is_active();
        let elapsed_text = self.formatted_elapsed();
        let viewport = window.viewport_size();
        let show_hud = should_render_telemetry_hud(
            self.hud_visible,
            self.has_blocking_overlay(),
            f32::from(viewport.width),
            f32::from(viewport.height),
        );
        let phase_overlay = render_phase_overlay(self, theme, cx);
        let reconnecting_attempt = match self.snapshot.phase {
            SessionPhase::Reconnecting { attempt } => Some(attempt),
            _ => None,
        };
        let has_top_status_bars = self.uac_secure_desktop_warning || reconnecting_attempt.is_some();

        div()
            .id("nndesk-session-window")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.hero_canvas_bg)
            .text_color(theme.foreground)
            .on_key_down(
                cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.as_str();
                    if key == "escape" {
                        if view.pending_power_confirm.is_some() {
                            view.pending_power_confirm = None;
                            view.restore_canvas_capture_state(window, cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        } else if view.control_center.open {
                            if view.control_center.open_flyout.take().is_some() {
                                cx.notify();
                            } else {
                                view.close_control_center_with_focus(window, cx);
                            }
                            cx.stop_propagation();
                            window.prevent_default();
                        } else if view.display_picker_open
                            || view.security_popover_open
                            || view.tab_context_menu_for.is_some()
                        {
                            view.display_picker_open = false;
                            view.security_popover_open = false;
                            view.tab_context_menu_for = None;
                            view.restore_canvas_capture_state(window, cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        } else if matches!(
                            view.snapshot.phase,
                            SessionPhase::ResolvingPeer
                                | SessionPhase::ConnectingTransport
                                | SessionPhase::Authenticating
                                | SessionPhase::NegotiatingStream
                        ) {
                            view.disconnect_session("用户按 Esc 取消连接", cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        }
                    } else if (key == "enter" || key == "return")
                        && (view.snapshot.phase == SessionPhase::Failed
                            || (view.snapshot.phase == SessionPhase::Closed
                                && view.snapshot.last_error.is_some()))
                    {
                        view.trigger_reconnect_from_overlay(cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }),
            )
            .when(!fullscreen, |win| {
                win.child(topbar::render(self, theme, window, cx))
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(video_canvas::render(self, current_scale_factor, theme, cx))
                    .when(show_hud, |vp| {
                        vp.child(telemetry_hud::render(
                            elapsed_text,
                            self.effective_resolution(),
                            &self.snapshot.telemetry,
                            theme,
                        ))
                    })
                    .when(has_top_status_bars, |vp| {
                        vp.child(
                            div()
                                .absolute()
                                .top(if fullscreen { px(48.0) } else { px(10.0) })
                                .left_0()
                                .right_0()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(6.0))
                                .when(self.uac_secure_desktop_warning, |stack| {
                                    stack.child(render_uac_warning_bar(theme))
                                })
                                .when_some(reconnecting_attempt, |stack, attempt| {
                                    stack.child(overlays::render_reconnecting_bar(
                                        attempt, theme, cx,
                                    ))
                                }),
                        )
                    })
                    .when_some(phase_overlay, |vp, overlay| vp.child(overlay)),
            )
            .when(fullscreen, |win| {
                win.child(fullscreen_hud::render(self, theme, cx))
            })
            .when(self.control_center.open, |win| {
                win.child(control_center::render(self, theme, window, cx))
            })
            .when_some(self.pending_power_confirm, |win, action| {
                win.child(
                    deferred(render_power_confirm_overlay(self, action, theme, cx))
                        .with_priority(DEFERRED_PRIORITY_MODAL),
                )
            })
            .when_some(self.banner_note.clone(), |win, (_, tone, text)| {
                let (icon, bg, fg, border) = match tone {
                    BannerTone::Success => (
                        gpui_kit::assets::IconName::CircleCheck,
                        theme.success_pill_bg,
                        theme.primary_foreground,
                        theme.success_pill_border,
                    ),
                    BannerTone::Error => (
                        gpui_kit::assets::IconName::CircleAlert,
                        theme.danger,
                        theme.foreground_on(theme.danger),
                        theme.danger,
                    ),
                    BannerTone::Info => (
                        gpui_kit::assets::IconName::Info,
                        theme.popup_surface,
                        theme.foreground,
                        theme.border_strong,
                    ),
                };
                win.child(
                    deferred(
                        div()
                            .absolute()
                            .bottom(px(16.0))
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(crate::theme::ui_surface::toast_pill(
                                theme, icon, bg, fg, border, text,
                            )),
                    )
                    .with_priority(DEFERRED_PRIORITY_TOAST),
                )
            })
    }
}
