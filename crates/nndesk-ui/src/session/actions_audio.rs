//! 会话音频增益、静音恢复与设备选择动作（自 `session/actions_controls.rs` 拆离）。
//!
//! @author kongweiguang


use gpui_kit::{Context, Window};

use crate::session::{
    RemoteSessionView,
    capabilities::{BannerTone, SessionFeature},
    capture_policy::should_auto_unmute_on_volume_change,
};


impl RemoteSessionView {
    pub(crate) fn set_audio_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        let clamped = volume.clamp(0.0, 1.0);
        match self.bridge.set_audio_volume(clamped) {
            Ok(()) => {
                self.audio_volume = clamped;
                if clamped > 0.0 {
                    self.last_nonzero_volume = clamped;
                }
                let audio_supported = self.feature_capability(SessionFeature::SystemAudio).enabled;
                if should_auto_unmute_on_volume_change(
                    self.snapshot.profile.audio_enabled,
                    clamped,
                    audio_supported,
                ) {
                    let mut next = self.snapshot.profile.clone();
                    next.audio_enabled = true;
                    if self.bridge.update_profile(next.clone()).is_ok() {
                        self.snapshot.profile = next;
                    }
                }
                cx.notify();
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 在音量滑块松手（`SliderEvent::Release`）或快捷静音恢复时更新增益并异步落盘。
    pub(crate) fn commit_audio_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        let clamped = volume.clamp(0.0, 1.0);
        match self.bridge.commit_audio_volume(clamped) {
            Ok(()) => {
                self.audio_volume = clamped;
                if clamped > 0.0 {
                    self.last_nonzero_volume = clamped;
                }
                let audio_supported = self.feature_capability(SessionFeature::SystemAudio).enabled;
                if should_auto_unmute_on_volume_change(
                    self.snapshot.profile.audio_enabled,
                    clamped,
                    audio_supported,
                ) {
                    let mut next = self.snapshot.profile.clone();
                    next.audio_enabled = true;
                    if self.bridge.update_profile(next.clone()).is_ok() {
                        self.snapshot.profile = next;
                    }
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
            self.commit_audio_volume(restored, cx);
            if let Some(window) = window {
                self.volume_slider.update(cx, |s, cx| {
                    s.set_value((restored * 100.0).round(), window, cx);
                });
            }
        } else if !audio_enabled && vol_pct == 0 {
            self.set_remote_audio_enabled(true, cx);
            if self.snapshot.profile.audio_enabled {
                self.commit_audio_volume(restored, cx);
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
                self.show_banner_note(
                    crate::i18n::tf(
                        "session.actions.output_device_switched",
                        &[("label", label)],
                    ),
                    cx,
                );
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
                self.show_banner_note(
                    crate::i18n::tf("session.actions.input_device_switched", &[("label", label)]),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换本地麦克风向远端虚拟麦克风透传（与语音对讲互斥，任一通道等待回执期间禁止连点反转；已开启时始终允许关闭）。
    pub(crate) fn toggle_mic_passthrough(&mut self, cx: &mut Context<Self>) {
        let control_ack = self.control_ack_snapshot();
        if control_ack.pending_mic_passthrough.is_some()
            || control_ack.pending_voice_intercom.is_some()
        {
            return;
        }
        let next = !control_ack.mic_passthrough_enabled;
        if next {
            let decision = self.feature_capability(SessionFeature::MicPassthrough);
            if !decision.enabled {
                self.show_error_banner(
                    decision.disabled_reason.unwrap_or_else(|| {
                        crate::i18n::t("session.actions.mic_missing_driver").to_owned()
                    }),
                    cx,
                );
                return;
            }
        }
        match self.bridge.set_mic_passthrough(next) {
            Ok(()) => {
                let note = self.with_control_ack(|ack| ack.begin_mic_passthrough(next));
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换通过被控端扬声器实时对话的语音对讲模式（与虚拟麦克风互斥，绝不静默误切；已开启时始终允许关闭）。
    pub(crate) fn toggle_voice_intercom(&mut self, cx: &mut Context<Self>) {
        let control_ack = self.control_ack_snapshot();
        if control_ack.pending_voice_intercom.is_some()
            || control_ack.pending_mic_passthrough.is_some()
        {
            return;
        }
        let next = !control_ack.voice_intercom_enabled;
        if next {
            let decision = self.feature_capability(SessionFeature::VoiceIntercom);
            if !decision.enabled {
                self.show_error_banner(
                    decision.disabled_reason.unwrap_or_else(|| {
                        crate::i18n::t("session.actions.intercom_no_speaker").to_owned()
                    }),
                    cx,
                );
                return;
            }
        }
        match self.bridge.set_voice_intercom(next) {
            Ok(()) => {
                let note = self.with_control_ack(|ack| ack.begin_voice_intercom(next));
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }
}
