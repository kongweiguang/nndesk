//! 会话内端口映射弹框与窗口模式动作（自 `session/actions_security.rs` 拆离）。
//!
//! @author kongweiguang

use super::actions_security::notice_to_banner_tone;
use std::sync::Arc;

use gpui_kit::{Context, Window};
use uuid::Uuid;

use crate::{
    console::port_forward_drawer::{
            resolve_port_forward_add_feedback, resolve_port_forward_toggle_feedback,
        },
    session::{
        RemoteSessionView,
        actions_controls::close_blocking_popovers_for_mini_mode,
        capabilities::BannerTone,
    },
};


impl RemoteSessionView {
    pub(crate) fn open_session_port_forward_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !crate::session::capture_policy::can_open_session_topbar_popovers(self.snapshot.phase) {
            return;
        }
        self.close_control_center(cx);
        self.close_topbar_popovers();
        self.release_input_guard(cx);
        self.port_forward_modal_open = true;
        self.port_forward_error = None;
        self.port_forward_rules = self.bridge.port_forward_rules();
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);
        cx.notify();
    }

    /// 关闭远控会话窗口内的居中端口映射模态弹框，无损恢复画布焦点、键盘捕获与底层 OS 钩子。
    pub(crate) fn close_session_port_forward_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.port_forward_modal_open = false;
        self.port_forward_error = None;
        self.restore_canvas_capture_state(window, cx);
    }

    /// 校验并在后台线程提交会话内新增端口映射规则，完成后刷新规则快照并弹出诚实 Toast。
    pub(crate) fn submit_session_port_forward(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.port_forward_busy {
            return;
        }
        let name_raw = self.pf_name_input.read(cx).value().trim().to_owned();
        let local_raw = self.pf_local_port_input.read(cx).value().trim().to_owned();
        let host_raw = self.pf_remote_host_input.read(cx).value().trim().to_owned();
        let remote_raw = self.pf_remote_port_input.read(cx).value().trim().to_owned();

        let Ok(local_port) = local_raw.parse::<u16>() else {
            self.port_forward_error =
                Some(crate::i18n::t("session.port_forward.err_invalid_local_port").to_owned());
            cx.notify();
            return;
        };
        if local_port == 0 {
            self.port_forward_error =
                Some(crate::i18n::t("session.port_forward.err_local_port_zero").to_owned());
            cx.notify();
            return;
        }
        let remote_host = if host_raw.is_empty() {
            "127.0.0.1".to_owned()
        } else {
            host_raw
        };
        let Ok(remote_port) = remote_raw.parse::<u16>() else {
            self.port_forward_error =
                Some(crate::i18n::t("session.port_forward.err_invalid_remote_port").to_owned());
            cx.notify();
            return;
        };
        if remote_port == 0 {
            self.port_forward_error =
                Some(crate::i18n::t("session.port_forward.err_remote_port_zero").to_owned());
            cx.notify();
            return;
        }
        let optional_name = (!name_raw.is_empty()).then_some(name_raw);

        self.port_forward_busy = true;
        self.port_forward_error = None;
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let created = bridge.add_port_forward_rule(
                        optional_name,
                        local_port,
                        remote_host,
                        remote_port,
                    )?;
                    let rules = bridge.port_forward_rules();
                    Ok::<_, String>((created, rules))
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.port_forward_busy = false;
                match result {
                    Ok((created, rules)) => {
                        view.port_forward_rules = rules;
                        view.port_forward_error = None;
                        view.pf_name_input
                            .update(cx, |s, cx| s.set_value(String::new(), window, cx));
                        view.pf_local_port_input
                            .update(cx, |s, cx| s.set_value(String::new(), window, cx));
                        view.pf_remote_port_input
                            .update(cx, |s, cx| s.set_value(String::new(), window, cx));
                        let (kind, msg) = resolve_port_forward_add_feedback(&created);
                        view.show_banner_with_tone(notice_to_banner_tone(kind), msg, cx);
                    }
                    Err(err) => {
                        view.port_forward_error = Some(err);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 在后台线程启停会话内端口映射规则。
    pub(crate) fn toggle_session_port_forward_async(
        &mut self,
        rule_id: Uuid,
        next_enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.port_forward_busy {
            return;
        }
        self.port_forward_busy = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let updated = bridge.toggle_port_forward_rule(rule_id, next_enabled)?;
                    let rules = bridge.port_forward_rules();
                    Ok::<_, String>((updated, rules))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.port_forward_busy = false;
                match res {
                    Ok((updated, rules)) => {
                        view.port_forward_rules = rules;
                        view.port_forward_error = None;
                        let (kind, msg) =
                            resolve_port_forward_toggle_feedback(&updated, next_enabled);
                        view.show_banner_with_tone(notice_to_banner_tone(kind), msg, cx);
                    }
                    Err(err) => {
                        view.port_forward_error = Some(err.clone());
                        view.show_error_banner(err, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// 在后台线程删除会话内端口映射规则。
    pub(crate) fn remove_session_port_forward_async(
        &mut self,
        rule_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        if self.port_forward_busy {
            return;
        }
        self.port_forward_busy = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    bridge.remove_port_forward_rule(rule_id)?;
                    Ok::<_, String>(bridge.port_forward_rules())
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.port_forward_busy = false;
                match res {
                    Ok(rules) => {
                        view.port_forward_rules = rules;
                        view.port_forward_error = None;
                        view.show_banner_with_tone(
                            BannerTone::Info,
                            crate::i18n::t("session.port_forward.rule_removed"),
                            cx,
                        );
                    }
                    Err(err) => {
                        view.port_forward_error = Some(err.clone());
                        view.show_error_banner(err, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// 切换窗口置顶状态。
    pub(crate) fn toggle_always_on_top(&mut self, cx: &mut Context<Self>) {
        let next = !self.always_on_top;
        match self.bridge.set_always_on_top(next) {
            Ok(()) => {
                self.always_on_top = next;
                self.show_banner_note(
                    if next {
                        crate::i18n::t("session.actions.always_on_top_enabled")
                    } else {
                        crate::i18n::t("session.actions.always_on_top_disabled")
                    },
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换小窗悬浮模式（`Ctrl+Alt+U` / `⌃⌥U`），成功后立即收起控制中心及顶栏阻挡弹层并恢复画布键鼠捕获态。
    pub(crate) fn toggle_mini_window_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.mini_window_mode;
        match self.bridge.set_mini_window_mode(next) {
            Ok(()) => {
                self.mini_window_mode = next;
                if next {
                    self.pre_mini_always_on_top = Some(self.always_on_top);
                    self.always_on_top = true;
                } else {
                    let restore_top = self.pre_mini_always_on_top.take().unwrap_or(false);
                    self.always_on_top = restore_top && self.bridge.set_always_on_top(true).is_ok();
                }
                close_blocking_popovers_for_mini_mode(
                    &mut self.control_center,
                    &mut self.active_topbar_popover,
                );
                self.close_control_center(cx);
                self.restore_canvas_capture_state(window, cx);
                self.show_banner_note(
                    if next {
                        crate::i18n::t("session.actions.mini_window_enabled")
                    } else {
                        crate::i18n::t("session.actions.mini_window_disabled")
                    },
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 调节远程会话窗口不透明度（`0.4..=1.0`，支持 `100% / 80% / 60% / 40%`）。
    pub(crate) fn set_window_opacity(&mut self, opacity: f32, cx: &mut Context<Self>) {
        let clamped = opacity.clamp(0.4, 1.0);
        match self.bridge.set_window_opacity(clamped) {
            Ok(()) => {
                self.window_opacity = clamped;
                let pct = (clamped * 100.0).round() as u8;
                self.show_banner_note(
                    crate::i18n::tf(
                        "session.actions.window_opacity_changed",
                        &[("pct", &pct.to_string())],
                    ),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }
}
