//! 远程桌面会话窗口的安全策略控制（防窥、静音、断开锁屏、锁键鼠）与鼠标光标三态/游戏锁鼠切换。
//!
//! 拆离自 `session/actions_controls.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use nndesk_domain::{CursorMode, PrivacyScreenMode};

use crate::session::{
    RemoteSessionView,
    capabilities::{BannerTone, SessionFeature},
};

impl RemoteSessionView {
    /// 同步「远程结束后，被控端自动锁屏」开关。
    pub(crate) fn set_lock_on_disconnect(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.lock_on_disconnect = enabled;
        self.bridge.set_lock_on_disconnect(enabled);
        self.show_banner_note(
            if enabled {
                "已开启远程结束后自动锁屏"
            } else {
                "已关闭远程结束后自动锁屏"
            },
            cx,
        );
    }

    /// 同步「远程结束后，恢复被控端声音设置」策略至被控端。
    pub(crate) fn set_restore_host_audio(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match self.bridge.set_restore_host_audio(enabled) {
            Ok(()) => {
                self.control_ack.restore_host_audio = enabled;
                self.show_banner_note(
                    if enabled {
                        "远程结束后将自动恢复被控端声音设置"
                    } else {
                        "远程结束后将保留被控端当前声音设置"
                    },
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 开关被控端外放静音。
    pub(crate) fn toggle_host_muted(&mut self, cx: &mut Context<Self>) {
        if self.control_ack.pending_host_mute.is_some() {
            return;
        }
        let decision = self.feature_capability(SessionFeature::HostMute);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端不支持远程静音".to_owned()),
                cx,
            );
            return;
        }
        let next = !self.control_ack.host_muted;
        match self.bridge.set_host_muted(next) {
            Ok(()) => {
                let note = self.control_ack.begin_host_mute(next);
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 精细切换被控端防窥模式（不开启 / 隐私屏保 / 关闭显示屏）。
    pub(crate) fn set_privacy_mode(&mut self, mode: PrivacyScreenMode, cx: &mut Context<Self>) {
        if self.control_ack.pending_privacy_screen.is_some() {
            return;
        }
        let decision = self.feature_capability(SessionFeature::PrivacyScreen);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端不支持隐私防窥黑屏".to_owned()),
                cx,
            );
            return;
        }
        if self.control_ack.privacy_mode == mode {
            return;
        }
        match self.bridge.set_privacy_mode(mode) {
            Ok(()) => {
                let note = self.control_ack.begin_privacy_mode(mode);
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 快捷开关被控端防窥隐私屏保（顶栏盾牌卡片使用）。
    pub(crate) fn toggle_privacy_screen(&mut self, cx: &mut Context<Self>) {
        let next_mode = if self.control_ack.privacy_screen_enabled {
            PrivacyScreenMode::Off
        } else {
            PrivacyScreenMode::BlackoutCurtain
        };
        self.set_privacy_mode(next_mode, cx);
    }

    /// 开关锁定被控端本地物理键鼠。
    pub(crate) fn toggle_lock_remote_input(&mut self, cx: &mut Context<Self>) {
        if self.control_ack.pending_remote_input_lock.is_some() {
            return;
        }
        let decision = self.feature_capability(SessionFeature::LockRemoteInput);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端不支持锁定本地键鼠".to_owned()),
                cx,
            );
            return;
        }
        let next = !self.control_ack.remote_input_locked;
        match self.bridge.set_lock_remote_input(next) {
            Ok(()) => {
                let note = self.control_ack.begin_lock_remote_input(next);
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换桌面鼠标模式（智能鼠标 / 使用被控端鼠标 / 使用主控端鼠标）。
    pub(crate) fn set_desktop_pointer_mode(
        &mut self,
        mode: CursorMode,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.preferred_desktop_cursor_mode = mode;
        let note = match mode {
            CursorMode::Smart => "鼠标模式：智能鼠标",
            CursorMode::RemoteRendered => "鼠标模式：使用被控端鼠标",
            CursorMode::DesktopLocal | CursorMode::GameRelativeLocked => "鼠标模式：使用主控端鼠标",
        };
        let mut next = self.snapshot.profile.clone();
        next.cursor_mode = mode;
        self.apply_profile_with_note(next, note, cx);
        if let Some(window) = window {
            self.sync_os_input_hooks(window);
        }
    }

    /// 切换锁定游戏鼠标（`Ctrl+Alt+Enter`）：开启进入相对锁鼠，关闭恢复先前选择的桌面光标策略。
    pub(crate) fn toggle_game_pointer_lock(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let next_mode = if self.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked {
            self.preferred_desktop_cursor_mode
        } else {
            self.preferred_desktop_cursor_mode = self.snapshot.profile.cursor_mode;
            CursorMode::GameRelativeLocked
        };
        let mut next = self.snapshot.profile.clone();
        next.cursor_mode = next_mode;
        let note = if next_mode == CursorMode::GameRelativeLocked {
            "已锁定游戏鼠标（按 Ctrl+Alt+Enter 解锁）"
        } else {
            "已解锁游戏鼠标，恢复桌面光标"
        };
        self.apply_profile_with_note(next, note, cx);
        if let Some(window) = window {
            self.sync_os_input_hooks(window);
        }
    }
}
