//! 远程桌面会话窗口的画质、游戏模式、音频、麦克风、窗口与安全控制命令及 8 秒 Ack 超时巡检。
//!
//! 显示器与分辨率命令拆离在 `session/actions_display.rs`；全部能力敏感操作严格经由
//! `HostPlatformCapabilities` 门控并在挂起期间屏蔽重复点击，杜绝状态反转。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{Context, Window};
use nndesk_domain::{CursorMode, PrivacyScreenMode, StreamProfile};

use crate::session::{
    RemoteSessionView,
    capabilities::{BannerTone, SYSTEM_CONTROL_ACK_TIMEOUT, SessionFeature},
    control_center_quality::BitrateChoice,
};

impl RemoteSessionView {
    /// 启动一次 8 秒后触发的挂起 Ack 超时巡检，确保静态画面无帧刷新时超时告警仍可按期弹出。
    pub(crate) fn schedule_pending_ack_timeout_check(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(SYSTEM_CONTROL_ACK_TIMEOUT + Duration::from_millis(50))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.expire_stale_pending_acks(cx);
            });
        })
        .detach();
    }

    /// 扫描并清理所有超过 8 秒未收到被控端 Ack 的挂起请求，弹出清晰中文超时告警。
    pub(crate) fn expire_stale_pending_acks(&mut self, cx: &mut Context<Self>) {
        if !self.control_ack.has_any_pending() {
            return;
        }
        let expired = self.control_ack.expire_stale_pending(Instant::now());
        if expired.is_empty() {
            return;
        }
        if self.control_ack.pending_virtual_display.is_none() {
            self.pending_virtual_display_preset = None;
        }
        for outcome in expired {
            self.show_banner_with_tone(outcome.tone, outcome.message, cx);
        }
    }

    /// 热更新串流画质、编码器、声音或外设策略并反馈真实结果；切换光标模式时重置相对锁鼠锚点。
    pub(crate) fn apply_profile(&mut self, profile: StreamProfile, cx: &mut Context<Self>) {
        self.apply_profile_with_note(profile, "串流配置已热切换生效", cx);
    }

    /// 热更新串流配置并在成功后展示指定提示文案（用于编码器自动联动或音频快捷开关）。
    pub(crate) fn apply_profile_with_note(
        &mut self,
        profile: StreamProfile,
        success_note: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let cursor_changed = self.snapshot.profile.cursor_mode != profile.cursor_mode;
        match self.bridge.update_profile(profile.clone()) {
            Ok(()) => {
                self.snapshot.profile = profile;
                if cursor_changed {
                    self.input_bridge.reset_relative_anchor();
                    self.sync_local_cursor_visibility();
                }
                self.show_banner_note(success_note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 显式切换码率档位并更新 `bitrate_choice`；仅在桥接成功提交后落库状态，失败自动回滚不失真。
    pub(crate) fn select_bitrate_choice(&mut self, choice: BitrateChoice, cx: &mut Context<Self>) {
        let mut next = self.snapshot.profile.clone();
        choice.apply_to_profile(&mut next);
        let note = match choice {
            BitrateChoice::Auto => "码率档位：自动 (防冻)".to_owned(),
            BitrateChoice::Preset(kbps) => format!("码率档位：{} Mbps", kbps / 1_000),
            BitrateChoice::Custom(kbps) => format!("自定义码率：{} Mbps", kbps / 1_000),
        };
        let cursor_changed = self.snapshot.profile.cursor_mode != next.cursor_mode;
        match self.bridge.update_profile(next.clone()) {
            Ok(()) => {
                self.bitrate_choice = choice;
                self.snapshot.profile = next;
                if cursor_changed {
                    self.input_bridge.reset_relative_anchor();
                    self.sync_local_cursor_visibility();
                }
                self.show_banner_note(note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 按给定 Mbps 步进调整自定义码率并立即热更新串流配置。
    pub(crate) fn step_custom_bitrate(&mut self, delta_mbps: i32, cx: &mut Context<Self>) {
        let next_choice = self.bitrate_choice.step_custom(delta_mbps);
        self.select_bitrate_choice(next_choice, cx);
    }

    /// 一键切换远程游戏模式（`StreamProfile::high_refresh_game()` / 恢复先前或 `balanced()`）。
    pub(crate) fn toggle_game_mode(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if !self.game_mode_active {
            let prev = (self.snapshot.profile.clone(), self.bitrate_choice);
            let game = StreamProfile::high_refresh_game();
            match self.bridge.update_profile(game.clone()) {
                Ok(()) => {
                    self.pre_game_profile = Some(prev);
                    self.game_mode_active = true;
                    self.bitrate_choice = BitrateChoice::Custom(game.max_bitrate_kbps);
                    self.snapshot.profile = game;
                    self.input_bridge.reset_relative_anchor();
                    self.sync_local_cursor_visibility();
                    if let Some(window) = window {
                        self.sync_os_input_hooks(window);
                    }
                    self.show_banner_note("已启用远程游戏模式（144 帧 · 相对锁鼠）", cx);
                }
                Err(err) => self.show_error_banner(err, cx),
            }
        } else {
            let (restored_profile, restored_bitrate) = self
                .pre_game_profile
                .take()
                .unwrap_or_else(|| (StreamProfile::balanced(), BitrateChoice::Auto));
            match self.bridge.update_profile(restored_profile.clone()) {
                Ok(()) => {
                    self.game_mode_active = false;
                    self.bitrate_choice = restored_bitrate;
                    self.snapshot.profile = restored_profile;
                    self.input_bridge.reset_relative_anchor();
                    self.sync_local_cursor_visibility();
                    if let Some(window) = window {
                        self.sync_os_input_hooks(window);
                    }
                    self.show_banner_note("已退出远程游戏模式，恢复常规串流配置", cx);
                }
                Err(err) => self.show_error_banner(err, cx),
            }
        }
    }

    /// 切换本次远控会话的硬件编解码开关，挂起期间防连点反转。
    pub(crate) fn toggle_hardware_codec(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.control_ack.pending_hardware_codec.is_some() {
            return;
        }
        match self.bridge.set_hardware_codec(enabled) {
            Ok(()) => {
                let note = self.control_ack.begin_hardware_codec(enabled);
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 快捷切换远端声音接收开关（同步顶栏扬声器按钮与控制中心声音菜单）。
    pub(crate) fn toggle_remote_audio(&mut self, cx: &mut Context<Self>) {
        let next = !self.snapshot.profile.audio_enabled;
        self.set_remote_audio_enabled(next, cx);
    }

    /// 显式设置远端声音接收开关。
    pub(crate) fn set_remote_audio_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let decision = self.feature_capability(SessionFeature::SystemAudio);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端未就绪系统音频采集".to_owned()),
                cx,
            );
            return;
        }
        let mut next = self.snapshot.profile.clone();
        next.audio_enabled = enabled;
        let note = if enabled {
            "已开启远端声音"
        } else {
            "已静音远端声音"
        };
        self.apply_profile_with_note(next, note, cx);
    }

    /// 实时调节控制端播放远端系统声音的音量（`0.0..=1.0`），并记录最近一次非零音量供静音恢复。
    pub(crate) fn set_audio_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        let clamped = volume.clamp(0.0, 1.0);
        match self.bridge.set_audio_volume(clamped) {
            Ok(()) => {
                self.audio_volume = clamped;
                if clamped > 0.0 {
                    self.last_nonzero_volume = clamped;
                }
                cx.notify();
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 响应声音子菜单内扬声器快捷按钮点击：
    /// - 当远端声音已开启但音量为 `0%` 时，直接恢复最近一次非零音量（无有效记录回退至 `0.5`），避免误关远端声音开关；
    /// - 当远端声音已关闭且音量为 `0%` 时，先恢复远端声音再将音量恢复至非零档位；
    /// - 其余状态沿用 `toggle_remote_audio` 切换远端声音开关。
    pub(crate) fn toggle_audio_mute_quick(&mut self, cx: &mut Context<Self>) {
        let audio_enabled = self.snapshot.profile.audio_enabled;
        let vol_pct = (self.audio_volume * 100.0).round().clamp(0.0, 100.0) as u8;
        let restored_volume = if self.last_nonzero_volume > 0.0 {
            self.last_nonzero_volume.clamp(0.01, 1.0)
        } else {
            0.5
        };

        if audio_enabled && vol_pct == 0 {
            self.set_audio_volume(restored_volume, cx);
        } else if !audio_enabled && vol_pct == 0 {
            self.set_remote_audio_enabled(true, cx);
            if self.snapshot.profile.audio_enabled {
                self.set_audio_volume(restored_volume, cx);
            }
        } else {
            if audio_enabled && self.audio_volume > 0.0 {
                self.last_nonzero_volume = self.audio_volume;
            }
            self.toggle_remote_audio(cx);
        }
    }

    /// 切换本地麦克风向远端透传：受能力门控、挂起期间忽略重复点击防状态反转，等待真实 Ack 提交。
    pub(crate) fn toggle_mic_passthrough(&mut self, cx: &mut Context<Self>) {
        if self.control_ack.pending_mic_passthrough.is_some() {
            return;
        }
        let decision = self.feature_capability(SessionFeature::MicPassthrough);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端未就绪虚拟麦克风，暂不支持麦克风透传".to_owned()),
                cx,
            );
            return;
        }
        let next = !self.control_ack.mic_passthrough_enabled;
        match self.bridge.set_mic_passthrough(next) {
            Ok(()) => {
                let note = self.control_ack.begin_mic_passthrough(next);
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换窗口置顶状态，仅在平台桥接返回成功时提交状态。
    pub(crate) fn toggle_always_on_top(&mut self, cx: &mut Context<Self>) {
        let next = !self.always_on_top;
        match self.bridge.set_always_on_top(next) {
            Ok(()) => {
                self.always_on_top = next;
                self.show_banner_note(
                    if next {
                        "已开启窗口置顶"
                    } else {
                        "已取消窗口置顶"
                    },
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换小窗悬浮模式（`Ctrl+Alt+U` / `⌃⌥U`）：进入前记录用户原有 `always_on_top` 偏好，
    /// 退出小窗时完整恢复先前置顶状态，避免退出小窗后无故丢失用户主动开启的窗口置顶。
    pub(crate) fn toggle_mini_window_mode(&mut self, cx: &mut Context<Self>) {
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
                self.show_banner_note(
                    if next {
                        "已切换至小窗模式"
                    } else {
                        "已退出小窗模式"
                    },
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 调节远程会话窗口不透明度（`0.4..=1.0`）。
    pub(crate) fn set_window_opacity(&mut self, opacity: f32, cx: &mut Context<Self>) {
        let clamped = opacity.clamp(0.4, 1.0);
        match self.bridge.set_window_opacity(clamped) {
            Ok(()) => {
                self.window_opacity = clamped;
                let pct = (clamped * 100.0).round() as u8;
                self.show_banner_note(format!("窗口不透明度：{pct}%"), cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 同步「远控结束后被控端自动锁屏」开关至桥接层并提示用户。
    pub(crate) fn set_lock_on_disconnect(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.lock_on_disconnect = enabled;
        self.bridge.set_lock_on_disconnect(enabled);
        self.show_banner_note(
            if enabled {
                "已开启断开后自动锁屏"
            } else {
                "已关闭断开后自动锁屏"
            },
            cx,
        );
    }

    /// 同步「远控结束后恢复被控端声音设置」策略至被控端。
    pub(crate) fn set_restore_host_audio(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match self.bridge.set_restore_host_audio(enabled) {
            Ok(()) => {
                self.control_ack.restore_host_audio = enabled;
                self.show_banner_note(
                    if enabled {
                        "远控结束后将自动恢复被控端声音设置"
                    } else {
                        "远控结束后将保留被控端当前声音设置"
                    },
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 开关被控端外放静音：先核验能力并在挂起期间屏蔽连点，等待真实 `SystemControlAck` 才提交。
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

    /// 精细切换被控端防窥模式（不开启 / 隐私屏保 / 关闭显示屏），挂起期间防连点反转。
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

    /// 快捷开关被控端防窥隐私屏保（顶栏盾牌卡片使用）：开启走 `BlackoutCurtain`，关闭走 `Off`。
    pub(crate) fn toggle_privacy_screen(&mut self, cx: &mut Context<Self>) {
        let next_mode = if self.control_ack.privacy_screen_enabled {
            PrivacyScreenMode::Off
        } else {
            PrivacyScreenMode::BlackoutCurtain
        };
        self.set_privacy_mode(next_mode, cx);
    }

    /// 开关锁定被控端本地物理键鼠：先核验能力并在挂起期间屏蔽连点，等待真实 `SystemControlAck` 才提交。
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

    /// 切换桌面本地光标与游戏相对锁鼠模式，并立即同步 OS 指针锁定钩子。
    pub(crate) fn set_cursor_mode(
        &mut self,
        mode: CursorMode,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.snapshot.profile.clone();
        next.cursor_mode = mode;
        let note = match mode {
            CursorMode::DesktopLocal => "已切换至桌面模式（本地光标）",
            CursorMode::GameRelativeLocked => "已切换至游戏相对锁鼠模式",
        };
        self.apply_profile_with_note(next, note, cx);
        if let Some(window) = window {
            self.sync_os_input_hooks(window);
        }
    }
}
