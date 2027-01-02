//! 远程桌面会话窗口 `Render` 与底层光标/钩子状态同步实现。
//!
//! 拆离自 `session/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use nndesk_domain::{CursorMode, SessionPhase};

use crate::{
    bridge::SessionPointerLockMode,
    session::{
        RemoteSessionView,
        capabilities::BannerTone,
        capture_policy::{
            OsInputLockInput, resolve_fullscreen_input_lock_transition, resolve_os_input_lock_plan,
        },
        fullscreen_hud,
        input_bridge::{LocalShortcutAction, format_local_shortcut},
    },
};

/// 判定无本地遮挡菜单时按 `Esc` 键是否应立即触发取消连接或关闭失败会话：
/// - 建链握手中四阶段返回 `Some("用户按 Esc 取消连接")`；
/// - `SessionPhase::Failed` 或携带异常原因的 `SessionPhase::Closed` 返回 `Some("用户按 Esc 关闭失败会话")`；
/// - 正常推流、自动重连或无错空闲态返回 `None`，绝不误断正常远控会话。
pub fn resolve_escape_disconnect_reason(
    phase: SessionPhase,
    has_last_error: bool,
) -> Option<&'static str> {
    match phase {
        SessionPhase::ResolvingPeer
        | SessionPhase::ConnectingTransport
        | SessionPhase::Authenticating
        | SessionPhase::NegotiatingStream => {
            Some(crate::i18n::t("session.lifecycle.esc_cancel_connect"))
        }
        SessionPhase::Failed => Some(crate::i18n::t("session.lifecycle.esc_close_failed")),
        SessionPhase::Closed if has_last_error => {
            Some(crate::i18n::t("session.lifecycle.esc_close_failed"))
        }
        _ => None,
    }
}

impl RemoteSessionView {
    /// 判断画布当前是否处于可激活系统键盘钩子与游戏相对锁鼠的活跃聚焦控制态（要求 OS 窗口处于激活前台）。
    pub(crate) fn is_canvas_input_active(&self, window: &Window) -> bool {
        self.can_control_remote()
            && !self.has_blocking_overlay()
            && window.is_window_active()
            && self.focus_handle.is_focused(window)
    }

    /// 将当前画布活跃状态与锁定策略同步到底层 OS 键盘钩子及光标限制模式，仅在状态变化时下发避免抖动。
    pub(crate) fn sync_os_input_hooks(&mut self, window: &Window) {
        let plan = resolve_os_input_lock_plan(OsInputLockInput {
            canvas_active: self.is_canvas_input_active(window),
            capture_system_combos: self.capture_system_combos,
            window_input_lock: self.window_input_lock,
            game_relative_locked: self.snapshot.profile.cursor_mode
                == CursorMode::GameRelativeLocked,
            input_temporarily_released: self.input_temporarily_released,
            supports_window_cursor_confinement: self.bridge.supports_window_cursor_confinement(),
        });
        let hook_state = (
            plan.keyboard_hook_active,
            plan.keyboard_capture_system_combos,
        );
        // 始终无条件对齐 InputBridge 捕获标志，消除去重分支与 OS 钩子状态发生漂移的可能。
        self.input_bridge
            .set_capturing(plan.keyboard_hook_active && plan.keyboard_capture_system_combos);
        if self.last_hook_state != Some(hook_state) {
            self.last_hook_state = Some(hook_state);
            self.bridge.set_keyboard_hook_state(
                plan.keyboard_hook_active,
                plan.keyboard_capture_system_combos,
            );
        }
        if self.last_pointer_lock_mode != Some(plan.pointer_lock_mode) {
            let applied = self.bridge.set_pointer_lock_mode(plan.pointer_lock_mode);
            let effective_mode = if applied || plan.pointer_lock_mode == SessionPointerLockMode::Off
            {
                plan.pointer_lock_mode
            } else {
                // 异步前台/全屏切换尚未落地导致激活失败时记录 Off，确保下一帧诚实重试。
                SessionPointerLockMode::Off
            };
            self.last_pointer_lock_mode = Some(effective_mode);
            self.last_pointer_lock_state =
                Some(effective_mode == SessionPointerLockMode::RelativeRaw);
        }
    }

    /// 强制解除底层 OS 系统键盘钩子与指针锁定/围栏（失焦、断线或视图销毁时调用，彻底防止钩子泄漏）。
    pub(crate) fn reset_os_input_hooks(&mut self) {
        let off_hook = (false, false);
        self.input_bridge.set_capturing(false);
        if self.last_hook_state != Some(off_hook) {
            self.last_hook_state = Some(off_hook);
            self.bridge.set_keyboard_hook_state(false, false);
        }
        if self.last_pointer_lock_mode != Some(SessionPointerLockMode::Off) {
            self.last_pointer_lock_mode = Some(SessionPointerLockMode::Off);
            self.last_pointer_lock_state = Some(false);
            let _ = self
                .bridge
                .set_pointer_lock_mode(SessionPointerLockMode::Off);
        }
    }

    /// 同步本地系统光标显隐状态：按权威 `CursorRenderDecision` 隐藏/恢复原生光标，
    /// 并将操作系统确认结果回写 `native_hide_failed`，已知失败时绝不绘制自定义叠加。
    ///
    /// 设计约束：隐藏请求必须得到 OS 确认才视为成功；确认失败时立即置位 `native_hide_failed`，
    /// 下一帧裁决将强制回退到 `NativeLocal`，彻底杜绝双光标共存。
    ///
    /// P2-01：将 UI 的桥接隐藏声明 (`local_cursor_hidden_claimed`) 与 OS 恢复重试
    /// 挂起 (`local_cursor_restore_pending`) 分离：
    /// - 隐藏路径：只要本视图尚未持有声明，就无条件调用 `set_local_cursor_hidden(true)`，
    ///   由桥接先作废任何挂起的恢复重试并建立真实声明；不会因上次恢复挂起而跳过隐藏，
    ///   避免在飞恢复任务完成后在嵌入式视频画面上揭开系统光标；
    /// - 释放路径：持有声明或恢复仍挂起时调用 `set_local_cursor_hidden(false)`，
    ///   本地声明位一律清零，恢复挂起位由真实 OS 确认结果决定。
    pub fn sync_local_cursor_visibility(&mut self) {
        let decision = self.resolve_cursor_render_decision();
        self.last_cursor_decision = decision;
        let should_hide = decision.hide_native;
        if should_hide {
            if !self.local_cursor_hidden_claimed {
                // 重新隐藏会先作废任何挂起的恢复重试，再建立新的真实声明；
                // 成功则清除恢复挂起标记。
                let confirmed = self.bridge.set_local_cursor_hidden(true);
                self.native_hide_failed = !confirmed;
                self.local_cursor_hidden_claimed = confirmed;
                self.local_cursor_restore_pending = false;
            }
        } else if self.local_cursor_hidden_claimed || self.local_cursor_restore_pending {
            // 释放路径：无论成功与否，本视图不再持有隐藏声明；
            // 仅当 OS 确认恢复成功才清除恢复挂起与 native_hide_failed。
            let restored = self.bridge.set_local_cursor_hidden(false);
            self.local_cursor_hidden_claimed = false;
            self.local_cursor_restore_pending = !restored;
            if restored {
                self.native_hide_failed = false;
            }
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

    /// 原生切换与本地切换共用入口；外部退出时收起菜单并归还捕获，外部进入时保活已打开的控制中心，
    /// 并按「全屏自动锁定键鼠」策略记录/还原 `window_input_lock` 快照，自动上锁时提示解锁快捷键。
    pub(super) fn sync_window_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let window_fullscreen = window.is_fullscreen();
        if let Some(generation) = self
            .fullscreen_hud
            .sync_with_window_fullscreen(window_fullscreen)
        {
            let closed_popover = self.close_topbar_popovers();
            let was_locked = self.window_input_lock;
            let auto_lock = self.auto_lock_input_in_fullscreen
                && self.bridge.supports_window_cursor_confinement();
            let transition = resolve_fullscreen_input_lock_transition(
                window_fullscreen,
                auto_lock,
                self.window_input_lock,
                self.pre_fullscreen_window_input_lock,
            );
            self.window_input_lock = transition.next_window_input_lock;
            self.pre_fullscreen_window_input_lock = transition.next_pre_fullscreen_lock;
            if transition.clear_temporarily_released {
                self.input_temporarily_released = false;
            }
            if window_fullscreen {
                self.fullscreen_hud.set_menu_open(self.control_center.open);
                self.schedule_fullscreen_auto_hide(generation, cx);
                if !was_locked && self.window_input_lock {
                    self.show_banner_with_tone(
                        BannerTone::Info,
                        crate::i18n::tf(
                            "session.actions.window_input_locked",
                            &[(
                                "shortcut",
                                format_local_shortcut(LocalShortcutAction::ToggleWindowInputLock),
                            )],
                        ),
                        cx,
                    );
                }
            } else if self.control_center.open {
                self.close_control_center_with_focus(window, cx);
            }
            if closed_popover && !self.has_blocking_overlay() {
                self.restore_canvas_capture_state(window, cx);
            }
        }
    }
}
