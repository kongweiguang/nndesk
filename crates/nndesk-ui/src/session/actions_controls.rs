//! 远程桌面会话窗口的画质、自定义码率滑块、安全中转、音频/麦克风设备热切、鼠标模式与安全控制命令。
//!
//! 全部能力敏感操作严格经由 `HostPlatformCapabilities` 门控并在挂起期间屏蔽重复点击，杜绝状态反转。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{Context, Window};
use nndesk_domain::{ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};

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

    /// 热更新串流配置并在成功后展示指定提示文案。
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

    /// 显式切换码率档位并更新 `bitrate_choice`；仅在桥接成功提交后落库状态。
    pub(crate) fn select_bitrate_choice(&mut self, choice: BitrateChoice, cx: &mut Context<Self>) {
        let mut next = self.snapshot.profile.clone();
        choice.apply_to_profile(&mut next);
        let note = match choice {
            BitrateChoice::Auto => "码率档位：自动自适应".to_owned(),
            BitrateChoice::Preset(kbps) => format!("码率档位：{} Mbps", kbps / 1_000),
            BitrateChoice::Custom(kbps) => format!("自定义码率已生效：{} Mbps", kbps / 1_000),
        };
        let cursor_changed = self.snapshot.profile.cursor_mode != next.cursor_mode;
        match self.bridge.update_profile(next.clone()) {
            Ok(()) => {
                self.bitrate_choice = choice;
                if let BitrateChoice::Custom(kbps) = choice {
                    self.custom_bitrate_enabled = true;
                    self.custom_bitrate_preview_mbps = choice.display_mbps();
                    let _ = kbps;
                }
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

    /// 切换「启用自定义码率」开关：开启时按当前滑块预览值下发，关闭时平滑回到「自动」档位。
    pub(crate) fn toggle_custom_bitrate_mode(
        &mut self,
        enabled: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.custom_bitrate_enabled = enabled;
        if enabled {
            let mbps = self.custom_bitrate_preview_mbps.clamp(
                BitrateChoice::MIN_CUSTOM_MBPS,
                BitrateChoice::MAX_CUSTOM_MBPS,
            );
            if let Some(window) = window {
                self.custom_bitrate_slider.update(cx, |s, cx| {
                    s.set_value(mbps as f32, window, cx);
                });
            }
            self.select_bitrate_choice(BitrateChoice::Custom(mbps * 1_000), cx);
        } else {
            self.select_bitrate_choice(BitrateChoice::Auto, cx);
        }
    }

    /// 切换本次远控会话的「使用安全中转连接」开关。
    pub(crate) fn toggle_force_relay(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match self.bridge.set_force_relay(enabled) {
            Ok(()) => {
                self.force_relay_enabled = enabled;
                self.snapshot.force_relay = enabled;
                self.show_banner_note(
                    if enabled {
                        "已开启安全中转连接（仅本次远控生效）"
                    } else {
                        "已恢复直连优先模式"
                    },
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 一键切换远程游戏模式（`StreamProfile::high_refresh_game()` / 恢复先前配置）。
    pub(crate) fn toggle_game_mode(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if !self.game_mode_active {
            let prev = (self.snapshot.profile.clone(), self.bitrate_choice);
            let mut game = StreamProfile::high_refresh_game();
            if !self.control_ack.hardware_codec_enabled {
                game.preferred_codec = VideoCodecKind::H264;
                game.chroma = ChromaSubsampling::Yuv420;
                game.color_depth = ColorDepth::Bit8;
            }
            match self.bridge.update_profile(game.clone()) {
                Ok(()) => {
                    self.pre_game_profile = Some(prev);
                    self.game_mode_active = true;
                    self.bitrate_choice = BitrateChoice::Custom(game.max_bitrate_kbps);
                    self.custom_bitrate_enabled = true;
                    self.custom_bitrate_preview_mbps = game.max_bitrate_kbps / 1_000;
                    self.snapshot.profile = game;
                    self.input_bridge.reset_relative_anchor();
                    self.sync_local_cursor_visibility();
                    if let Some(window) = window {
                        self.sync_os_input_hooks(window);
                    }
                    self.show_banner_note("已启用远程游戏模式（144 帧 · 锁定游戏鼠标）", cx);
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
                    self.custom_bitrate_enabled =
                        matches!(restored_bitrate, BitrateChoice::Custom(_));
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

    /// 切换本次远控会话的硬件编解码开关。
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

    /// 快捷切换远端声音接收开关。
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
        self.apply_profile_with_note(
            next,
            if enabled {
                "已开启播放被控端声音"
            } else {
                "已静音本地播放"
            },
            cx,
        );
    }

    /// 实时调节控制端播放远端系统声音的音量（`0.0..=1.0`）。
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

    /// 响应声音子菜单内扬声器快捷按钮点击，并在恢复音量时同步 `SliderState`。
    pub(crate) fn toggle_audio_mute_quick(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let audio_enabled = self.snapshot.profile.audio_enabled;
        let vol_pct = (self.audio_volume * 100.0).round().clamp(0.0, 100.0) as u8;
        let restored = if self.last_nonzero_volume > 0.0 {
            self.last_nonzero_volume.clamp(0.01, 1.0)
        } else {
            0.5
        };

        if audio_enabled && vol_pct == 0 {
            self.set_audio_volume(restored, cx);
            if let Some(window) = window {
                self.volume_slider.update(cx, |s, cx| {
                    s.set_value((restored * 100.0).round(), window, cx);
                });
            }
        } else if !audio_enabled && vol_pct == 0 {
            self.set_remote_audio_enabled(true, cx);
            if self.snapshot.profile.audio_enabled {
                self.set_audio_volume(restored, cx);
                if let Some(window) = window {
                    self.volume_slider.update(cx, |s, cx| {
                        s.set_value((restored * 100.0).round(), window, cx);
                    });
                }
            }
        } else {
            if audio_enabled && self.audio_volume > 0.0 {
                self.last_nonzero_volume = self.audio_volume;
            }
            self.toggle_remote_audio(cx);
        }
    }

    /// 热切换本地音频播放输出声卡设备。
    pub(crate) fn select_audio_output_device(
        &mut self,
        device_id: Option<String>,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.select_audio_output_device(device_id.clone()) {
            Ok(()) => {
                self.selected_output_device = device_id;
                self.show_banner_note(format!("播放输出设备已切换为：{label}"), cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 热切换本地麦克风采集输入设备。
    pub(crate) fn select_audio_input_device(
        &mut self,
        device_id: Option<String>,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.select_audio_input_device(device_id.clone()) {
            Ok(()) => {
                self.selected_input_device = device_id;
                self.show_banner_note(format!("麦克风输入设备已切换为：{label}"), cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换本地麦克风向远端透传。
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

    /// 切换窗口置顶状态。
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

    /// 切换小窗悬浮模式（`Ctrl+Alt+U` / `⌃⌥U`）。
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

    /// 调节远程会话窗口不透明度（`0.4..=1.0`，支持 `100% / 80% / 60% / 40%`）。
    pub(crate) fn set_window_opacity(&mut self, opacity: f32, cx: &mut Context<Self>) {
        let clamped = opacity.clamp(0.4, 1.0);
        match self.bridge.set_window_opacity(clamped) {
            Ok(()) => {
                self.window_opacity = clamped;
                let pct = (clamped * 100.0).round() as u8;
                self.show_banner_note(format!("小窗不透明度：{pct}%"), cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }
}
