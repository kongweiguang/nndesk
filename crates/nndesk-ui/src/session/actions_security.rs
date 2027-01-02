//! 远程桌面会话窗口的安全策略控制（防窥、静音、断开锁屏、锁键鼠）、鼠标光标三态/游戏锁鼠、窗口形态与端口映射动作。
//!
//! 拆离自 `session/actions_controls.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang


use gpui_kit::{Context, Window};
use nndesk_domain::{AccessMode, CursorMode, PrivacyScreenMode};

use crate::{
    console::NoticeKind,
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        capture_policy::resolve_window_input_lock_toggle,
        control_center_security::{
            evaluate_host_audio_switch_gates_with_confirmation, restore_host_audio_switch_disabled,
        },
        input_bridge::{LocalShortcutAction, format_local_shortcut},
        security_popover::next_input_lock_toggle_target,
    },
};

/// 将主控台提示级别转换为会话窗底部轻提示色调。
pub(super) const fn notice_to_banner_tone(kind: NoticeKind) -> BannerTone {
    match kind {
        NoticeKind::Success => BannerTone::Success,
        NoticeKind::Error => BannerTone::Error,
        NoticeKind::Info => BannerTone::Info,
    }
}

impl RemoteSessionView {
    /// 同步「远程结束后，被控端自动锁屏」开关。
    pub(crate) fn set_lock_on_disconnect(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.lock_on_disconnect = enabled;
        self.bridge.set_lock_on_disconnect(enabled);
        self.show_banner_note(
            if enabled {
                crate::i18n::t("session.actions.auto_lock_enabled")
            } else {
                crate::i18n::t("session.actions.auto_lock_disabled")
            },
            cx,
        );
    }

    /// 同步「远程结束后，恢复被控端声音设置」策略至被控端。
    pub(crate) fn set_restore_host_audio(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let control_ack = self.control_ack_snapshot();
        let mute_cap = self.feature_capability(SessionFeature::HostMute);
        let gate = evaluate_host_audio_switch_gates_with_confirmation(
            self.is_streaming(),
            self.effective_access_mode() == AccessMode::FullControl,
            mute_cap.enabled,
            control_ack.pending_host_mute.is_some(),
            control_ack.pending_host_mute.is_some(),
            self.snapshot.remote_capabilities.is_some(),
        );
        // 开关与动作使用同一门禁；即使当前已勾选，也不能在不可用状态下再次派发。
        if restore_host_audio_switch_disabled(&gate, control_ack.restore_host_audio) {
            let reason = gate
                .restore_disabled_reason
                .or(gate.disabled_reason)
                .or(mute_cap.disabled_reason)
                .unwrap_or_else(|| {
                    crate::i18n::t("session.actions.restore_audio_unavailable").to_owned()
                });
            self.show_error_banner(reason, cx);
            return;
        }
        match self.bridge.set_restore_host_audio(enabled) {
            Ok(()) => {
                self.with_control_ack(|ack| ack.restore_host_audio = enabled);
                self.show_banner_note(
                    if enabled {
                        crate::i18n::t("session.actions.restore_audio_on")
                    } else {
                        crate::i18n::t("session.actions.restore_audio_off")
                    },
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 开关被控端外放静音。
    pub(crate) fn toggle_host_muted(&mut self, cx: &mut Context<Self>) {
        let control_ack = self.control_ack_snapshot();
        if control_ack.pending_host_mute.is_some() {
            return;
        }
        let decision = self.feature_capability(SessionFeature::HostMute);
        let gate = evaluate_host_audio_switch_gates_with_confirmation(
            self.is_streaming(),
            self.effective_access_mode() == AccessMode::FullControl,
            decision.enabled,
            false,
            control_ack.pending_host_mute.is_some(),
            self.snapshot.remote_capabilities.is_some(),
        );
        if !gate.mute_enabled {
            self.show_error_banner(
                gate.disabled_reason
                    .or(decision.disabled_reason)
                    .unwrap_or_else(|| {
                        crate::i18n::t("session.actions.host_mute_unavailable").to_owned()
                    }),
                cx,
            );
            return;
        }
        let next = !control_ack.host_muted;
        match self.bridge.set_host_muted(next) {
            Ok(()) => {
                let note = self.with_control_ack(|ack| ack.begin_host_mute(next));
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 精细切换被控端防窥模式（关闭 / 隐私黑屏 / 关闭物理屏）。
    pub(crate) fn set_privacy_mode(&mut self, mode: PrivacyScreenMode, cx: &mut Context<Self>) {
        let control_ack = self.control_ack_snapshot();
        if control_ack.pending_privacy_screen.is_some() {
            return;
        }
        let decision = self.feature_capability(SessionFeature::PrivacyScreen);
        if !decision.enabled {
            self.show_error_banner(
                decision.disabled_reason.unwrap_or_else(|| {
                    crate::i18n::t("session.actions.privacy_unsupported").to_owned()
                }),
                cx,
            );
            return;
        }
        // 回执超时后进入待对账态或恢复未完成态：仅放行显式 `Off` 作为安全恢复路径，阻断新的开启/切屏盲发。
        if (control_ack.privacy_reconcile_required() || control_ack.privacy_recovery_pending)
            && mode != PrivacyScreenMode::Off
        {
            let msg = if control_ack.privacy_recovery_pending {
                crate::i18n::t("session.actions.privacy_recovery_only_off")
            } else {
                crate::i18n::t("session.actions.privacy_reconcile_only_off")
            };
            self.show_error_banner(msg.to_owned(), cx);
            return;
        }
        // 显式 `Off` 始终放行作为远端状态漂移/超时后的安全恢复路径，
        // 仅抑制与已确认模式重复的非 `Off` 请求。
        if !control_ack.should_send_privacy_mode(mode) {
            return;
        }
        let tracked = self.bridge.supports_tracked_system_control();
        let (note, request_seq) = self.with_control_ack(|ack| {
            ack.set_tracked_protocol(tracked);
            let note = ack.begin_privacy_mode(mode);
            (note, ack.pending_privacy_request_seq())
        });
        let seq = tracked.then_some(request_seq).flatten();
        match self.bridge.set_privacy_mode_request(mode, seq) {
            Ok(()) => {
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => {
                self.with_control_ack(|ack| {
                    ack.withdraw_pending_privacy_request(seq);
                });
                self.show_error_banner(err, cx);
            }
        }
    }

    /// 开关锁定被控端本地物理键鼠。
    pub(crate) fn toggle_lock_remote_input(&mut self, cx: &mut Context<Self>) {
        let control_ack = self.control_ack_snapshot();
        if control_ack.pending_remote_input_lock.is_some() {
            return;
        }
        let decision = self.feature_capability(SessionFeature::LockRemoteInput);
        if !decision.enabled {
            self.show_error_banner(
                decision.disabled_reason.unwrap_or_else(|| {
                    crate::i18n::t("session.actions.lock_input_unsupported").to_owned()
                }),
                cx,
            );
            return;
        }
        // 回执超时后进入待对账态或恢复未完成态：禁止继续盲发锁定，自动收敛为显式解锁（false）安全恢复。
        let next = next_input_lock_toggle_target(
            control_ack.remote_input_locked,
            control_ack.input_lock_reconcile_required(),
            control_ack.input_lock_recovery_pending,
        );
        let tracked = self.bridge.supports_tracked_system_control();
        let (note, request_seq) = self.with_control_ack(|ack| {
            ack.set_tracked_protocol(tracked);
            let note = ack.begin_lock_remote_input(next);
            (note, ack.pending_input_lock_request_seq())
        });
        let seq = tracked.then_some(request_seq).flatten();
        match self.bridge.set_lock_remote_input_request(next, seq) {
            Ok(()) => {
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => {
                self.with_control_ack(|ack| {
                    ack.withdraw_pending_input_lock_request(seq);
                });
                self.show_error_banner(err, cx);
            }
        }
    }

    /// 切换桌面鼠标模式（自动 / 远端光标 / 本地光标）。
    pub(crate) fn set_desktop_pointer_mode(
        &mut self,
        mode: CursorMode,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.preferred_desktop_cursor_mode = mode;
        let note = match mode {
            CursorMode::Smart => crate::i18n::t("session.actions.cursor_mode_smart"),
            CursorMode::RemoteRendered => crate::i18n::t("session.actions.cursor_mode_remote"),
            CursorMode::DesktopLocal | CursorMode::GameRelativeLocked => {
                crate::i18n::t("session.actions.cursor_mode_local")
            }
        };
        let mut next = self.snapshot.profile.clone();
        next.cursor_mode = mode;
        self.apply_profile_with_note(next, note, cx);
        if let Some(window) = window {
            self.sync_os_input_hooks(window);
        }
    }

    /// 切换游戏相对锁鼠（`Ctrl+Alt+Enter`）：开启进入相对锁鼠，解锁时同步复位 `game_mode_active` 并恢复先前桌面光标策略。
    pub(crate) fn toggle_game_pointer_lock(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let unlocking = self.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked;
        let next_mode = if unlocking {
            self.preferred_desktop_cursor_mode
        } else {
            self.preferred_desktop_cursor_mode = self.snapshot.profile.cursor_mode;
            CursorMode::GameRelativeLocked
        };
        let mut next = self.snapshot.profile.clone();
        next.cursor_mode = next_mode;
        let note = if next_mode == CursorMode::GameRelativeLocked {
            crate::i18n::tf(
                "session.actions.game_pointer_locked",
                &[(
                    "shortcut",
                    format_local_shortcut(LocalShortcutAction::ToggleCursorMode),
                )],
            )
        } else {
            crate::i18n::t("session.actions.game_pointer_unlocked").to_owned()
        };
        self.apply_profile_with_note(next, note, cx);
        if !unlocking && self.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked {
            self.input_temporarily_released = false;
        }
        if unlocking && self.snapshot.profile.cursor_mode != CursorMode::GameRelativeLocked {
            self.game_mode_active = false;
        }
        if let Some(window) = window {
            self.sync_os_input_hooks(window);
        }
    }

    /// 切换桌面「锁定键鼠到远控窗口」（`Ctrl+Alt+K` / `⌃⌥K`）：
    /// 锁定时按 OS 能力门控（非 Windows 诚实提示不支持且不伪造锁定态）；解锁时若处于游戏相对锁鼠一并退出，
    /// 并置位 `input_temporarily_released` 暂停键盘钩子放行 `Alt+Tab` / `Win` 回本地主机。
    pub(crate) fn toggle_window_input_lock(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let result = resolve_window_input_lock_toggle(
            self.window_input_lock,
            self.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked,
            self.input_temporarily_released,
        );
        let shortcut = format_local_shortcut(LocalShortcutAction::ToggleWindowInputLock);
        if result.next_window_input_lock {
            if !self.bridge.supports_window_cursor_confinement() {
                self.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::t("session.actions.window_input_lock_win_only"),
                    cx,
                );
                return;
            }
            self.window_input_lock = true;
            self.input_temporarily_released = false;
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
            self.show_banner_with_tone(
                BannerTone::Info,
                crate::i18n::tf(
                    "session.actions.window_input_locked",
                    &[("shortcut", shortcut)],
                ),
                cx,
            );
            return;
        }
        self.window_input_lock = false;
        self.input_temporarily_released = result.next_input_temporarily_released;
        if result.exit_game_relative_lock {
            let mut next = self.snapshot.profile.clone();
            next.cursor_mode = self.preferred_desktop_cursor_mode;
            self.apply_profile_with_note(
                next,
                crate::i18n::t("session.actions.game_pointer_unlocked").to_owned(),
                cx,
            );
            if self.snapshot.profile.cursor_mode != CursorMode::GameRelativeLocked {
                self.game_mode_active = false;
            }
        }
        self.release_input_guard(cx);
        if let Some(window) = window {
            self.sync_os_input_hooks(window);
        }
        self.show_banner_with_tone(
            BannerTone::Info,
            crate::i18n::tf(
                "session.actions.window_input_unlocked",
                &[("shortcut", shortcut)],
            ),
            cx,
        );
    }

    /// 切换「全屏时自动锁定键鼠」全局偏好并持久化；已在全屏中启用时同步记录原锁定态并立即上锁。
    pub(crate) fn toggle_auto_lock_input_in_fullscreen(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !self.bridge.supports_window_cursor_confinement() {
            self.show_banner_with_tone(
                BannerTone::Info,
                crate::i18n::t("session.actions.window_input_lock_win_only"),
                cx,
            );
            return;
        }
        let next = !self.auto_lock_input_in_fullscreen;
        self.auto_lock_input_in_fullscreen = next;
        self.bridge.set_auto_lock_input_in_fullscreen(next);
        if next && self.fullscreen_hud.is_active() {
            if self.pre_fullscreen_window_input_lock.is_none() {
                self.pre_fullscreen_window_input_lock = Some(self.window_input_lock);
            }
            self.window_input_lock = true;
            self.input_temporarily_released = false;
            if let Some(window) = window {
                self.sync_os_input_hooks(window);
            }
        }
        self.show_banner_with_tone(
            BannerTone::Info,
            if next {
                crate::i18n::t("session.actions.auto_lock_fullscreen_enabled")
            } else {
                crate::i18n::t("session.actions.auto_lock_fullscreen_disabled")
            },
            cx,
        );
    }

}

