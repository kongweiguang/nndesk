//! 远程会话窗口 `Render` 实现（自 `session/render.rs` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::{Context, IntoElement, Render, Window, deferred, div, prelude::*, px};
use nndesk_proto::SessionPhase;

use crate::{
    session::{
        DEFERRED_PRIORITY_MODAL, DEFERRED_PRIORITY_TOAST, RemoteSessionView,
        capabilities::{BannerTone, should_refresh_local_display_spec},
        control_center, fullscreen_hud,
        input_bridge::InputBridge,
        lifecycle::resolve_window_local_display_spec,
        overlays::{
            self, render_offered_files_bar, render_phase_overlay, render_power_confirm_overlay,
            render_uac_warning_bar,
        },
        port_forward_modal,
        telemetry_hud::{self, should_render_telemetry_hud_for_layout},
        topbar,
        video_canvas::{self, ViewportGeometry},
    },
    theme::ThemeTokens,
};

use super::render::*;

impl Render for RemoteSessionView {
    /// 按窗口报告的全屏、悬停与 DPI 同步布局；原生鼠标离窗即使未产生最后一次移动也须清除悬停。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame_store.flush_retired(window);
        self.cursor_overlay.flush_retired(window);
        let current_scale_factor = window.scale_factor();
        if should_refresh_local_display_spec(self.window_scale_factor, current_scale_factor) {
            self.window_scale_factor = current_scale_factor;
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
        self.sync_window_fullscreen(window, cx);
        if !window.is_window_hovered() || self.has_modal_dialog() {
            self.fullscreen_hud.set_hovered(false);
        }
        if window.is_window_active() && window.focused(cx).is_none() {
            window.focus(&self.focus_handle, cx);
        }
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);

        let locale = crate::i18n::current_locale();
        if self.last_locale != locale {
            self.last_locale = locale;
            self.pf_name_input.update(cx, |state, cx| {
                state.set_placeholder(
                    crate::i18n::t("session.port_forward.name_placeholder"),
                    window,
                    cx,
                );
            });
        }
        let theme = ThemeTokens::current(window, cx);
        let fullscreen = self.fullscreen_hud.is_active();
        let elapsed_text = self.formatted_elapsed();
        let viewport = window.viewport_size();
        let phase_overlay = render_phase_overlay(self, theme, cx);
        let show_hud = phase_overlay.is_none()
            && should_render_telemetry_hud_for_layout(
                self.hud_visible,
                self.has_blocking_overlay(),
                fullscreen,
                f32::from(viewport.width),
                f32::from(viewport.height),
            );
        let reconnecting_attempt = match self.snapshot.phase {
            SessionPhase::Reconnecting { attempt } => Some(attempt),
            _ => None,
        };
        let show_uac_warning = self.should_show_uac_warning_bar();
        let offered_files = if phase_overlay.is_none() {
            self.visible_offered_files_summary()
        } else {
            None
        };
        let has_top_status_bars =
            show_uac_warning || reconnecting_attempt.is_some() || offered_files.is_some();

        div()
            .id("nndesk-session-window")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.stage_bg)
            .text_color(theme.foreground)
            .on_key_down(
                cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.to_ascii_lowercase();
                    if matches!(key.as_str(), "escape" | "esc")
                        && view.dismiss_top_overlay_on_escape(window, cx)
                    {
                        cx.stop_propagation();
                        window.prevent_default();
                        return;
                    }
                    // 在外层容器兜底拦截本地保留快捷键，修复焦点落在顶栏/覆盖层等非画布元素时快捷键失灵。
                    if !view.has_modal_dialog()
                        && !event.is_held
                        && let Some(action) = InputBridge::match_local_shortcut(&event.keystroke)
                    {
                        let pre = view.input_bridge.release_for_local_shortcut(
                            view.snapshot.access_mode,
                            view.is_streaming(),
                        );
                        for ev in pre {
                            let _ = view.bridge.send_reliable_input(ev);
                        }
                        view.execute_local_shortcut(action, window, cx);
                        cx.stop_propagation();
                        window.prevent_default();
                        return;
                    }
                    if view.is_waiting_first_frame_overlay_visible() {
                        let stage = view.waiting_frame_overlay_model().stage;
                        match overlays::resolve_waiting_overlay_key_action(
                            stage,
                            &event.keystroke,
                            event.is_held,
                        ) {
                            overlays::WaitingOverlayKeyAction::Disconnect => {
                                view.disconnect_session(
                                    overlays::WAITING_FIRST_FRAME_DISCONNECT_REASON,
                                    cx,
                                );
                                cx.stop_propagation();
                                window.prevent_default();
                            }
                            overlays::WaitingOverlayKeyAction::RequestFrame => {
                                view.request_waiting_frame_refresh(cx);
                                cx.stop_propagation();
                                window.prevent_default();
                            }
                            overlays::WaitingOverlayKeyAction::AllowFocusTraversal
                            | overlays::WaitingOverlayKeyAction::BlockRemote => {}
                        }
                        return;
                    }
                    if matches!(key.as_str(), "escape" | "esc") {
                        if let Some(reason) = resolve_escape_disconnect_reason(
                            view.snapshot.phase,
                            view.snapshot.last_error.is_some(),
                        ) {
                            view.disconnect_session(reason, cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        }
                    } else if matches!(key.as_str(), "enter" | "return")
                        && view.focus_handle.is_focused(window)
                        && !view.has_blocking_overlay()
                        && (view.snapshot.phase == SessionPhase::Failed
                            || (view.snapshot.phase == SessionPhase::Closed
                                && view.snapshot.last_error.is_some()))
                    {
                        if view
                            .bridge
                            .last_takeover_conflict()
                            .is_some_and(|c| c.takeover_allowed)
                        {
                            view.trigger_takeover_from_overlay(cx);
                        } else {
                            view.trigger_reconnect_from_overlay(cx);
                        }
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
                        let max_bar_width =
                            px(720.0).min((viewport.width - px(24.0)).max(px(220.0)));
                        vp.child(
                            div()
                                .absolute()
                                .top(if fullscreen { px(48.0) } else { px(10.0) })
                                .left_0()
                                .right_0()
                                .px(px(12.0))
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(6.0))
                                .when(show_uac_warning, |stack| {
                                    stack.child(render_uac_warning_bar(
                                        self,
                                        max_bar_width,
                                        theme,
                                        cx,
                                    ))
                                })
                                .when_some(reconnecting_attempt, |stack, attempt| {
                                    stack.child(overlays::render_reconnecting_bar(
                                        attempt, theme, cx,
                                    ))
                                })
                                .when_some(offered_files, |stack, summary| {
                                    stack.child(render_offered_files_bar(
                                        self,
                                        summary,
                                        max_bar_width,
                                        theme,
                                        cx,
                                    ))
                                }),
                        )
                    })
                    .when_some(phase_overlay, |vp, overlay| vp.child(overlay)),
            )
            // 顶栏 4 类互斥弹层（安全/网络/切屏/页签右键）共享顶栏下方透明外点收起层：
            // `.occlude()` 只覆盖顶栏以下内容区，既阻止命中穿透到底层画布，又不遮挡顶栏按钮与
            // Windows 右上角原生窗口控制键；鼠标按下后停止冒泡并收起浮层，避免误启动窗口拖动。
            .when(
                self.active_topbar_popover.is_some() && !self.control_center.open,
                |win| {
                    win.child(
                        div()
                            .id("topbar-popover-backdrop")
                            .occlude()
                            .absolute()
                            .top(if fullscreen {
                                px(0.0)
                            } else {
                                theme.metrics.session_topbar_height
                            })
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .on_mouse_down(
                                gpui_kit::MouseButton::Left,
                                cx.listener(|view, _ev, window, cx| {
                                    view.active_topbar_popover = None;
                                    view.restore_canvas_capture_state(window, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_mouse_down(
                                gpui_kit::MouseButton::Right,
                                cx.listener(|view, _ev, window, cx| {
                                    view.active_topbar_popover = None;
                                    view.restore_canvas_capture_state(window, cx);
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                },
            )
            // 控制中心遮罩层置于全屏顶部悬浮栏下方，确保点击全屏栏「固定 / 退出全屏」一步生效不被遮挡；
            // 控制中心面板本身经 `deferred(DEFERRED_PRIORITY_CC_MAIN)` 绘制于 y=44px 之下，互不重叠。
            .when(self.control_center.open, |win| {
                win.child(control_center::render(self, theme, window, cx))
            })
            .when(fullscreen, |win| {
                win.child(fullscreen_hud::render(self, theme, cx))
            })
            .when(self.port_forward_modal_open, |win| {
                win.child(
                    deferred(port_forward_modal::render(self, theme, window, cx))
                        .with_priority(DEFERRED_PRIORITY_MODAL),
                )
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
