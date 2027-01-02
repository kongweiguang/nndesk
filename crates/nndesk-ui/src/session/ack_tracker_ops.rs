//! 系统控制回执跟踪器虚拟屏挂载、显示模式与超时回收（自 `ack_tracker.rs` 拆离）。
//!
//! @author kongweiguang

use std::time::Instant;

use nndesk_application::DisplayDescriptor;
use nndesk_domain::PrivacyScreenMode;

use super::ack_tracker::{
    AckOutcome, BannerTone, PendingVirtualAttach, SYSTEM_CONTROL_ACK_TIMEOUT,
    SystemControlAckTracker, waiting_for_virtual_topology_message,
};

impl SystemControlAckTracker {
    pub fn begin_virtual_display(&mut self) {
        self.pending_virtual_display = Some(Instant::now());
    }

    /// 在指定时间戳登记虚拟显示器请求。
    pub fn begin_virtual_display_at(&mut self, now: Instant) {
        self.pending_virtual_display = Some(now);
    }

    /// DXGI 会重排编号，保留发出前的设备名和编号，兼顾无头主屏及缺少唯一名称的宿主。
    pub(super) fn begin_virtual_attach_at(
        &mut self,
        slot: u8,
        displays: &[DisplayDescriptor],
        now: Instant,
    ) {
        self.begin_virtual_display_at(now);
        self.pending_attach = Some(PendingVirtualAttach {
            slot,
            existing: displays
                .iter()
                .filter(|display| display.is_virtual)
                .map(|display| (display.id, display.name.trim().to_owned()))
                .collect(),
            accepted: false,
        });
    }

    /// 重复点击与回执到达时共享同一等待阶段，避免已确认后仍提示用户等待回执。
    pub(super) fn virtual_display_wait_message(&self) -> Option<&'static str> {
        if self.pending_restore_displays.is_some() {
            Some(crate::i18n::t("session.ack.wait_restore_displays"))
        } else if self.pending_attach.as_ref().is_some_and(|op| op.accepted) {
            Some(waiting_for_virtual_topology_message())
        } else {
            self.pending_virtual_display
                .map(|_| crate::i18n::t("session.ack.wait_virtual_display"))
        }
    }

    /// 操作结束或会话失效时一并释放计时和槽位，防止下一次操作继承旧拓扑基线。
    pub(super) fn clear_virtual_display(&mut self) {
        self.pending_virtual_display = None;
        self.pending_attach = None;
    }

    /// 两个恢复入口共用取消逻辑，防止在途挂载在恢复期间误认新拓扑。
    pub fn begin_restore_displays(&mut self) {
        self.begin_restore_displays_at(Instant::now());
    }

    /// 恢复请求取代挂载，重复登记不能覆盖首次发送时间，否则连点会无限延长期限。
    pub fn begin_restore_displays_at(&mut self, now: Instant) {
        if self.pending_restore_displays.is_some() {
            return;
        }
        self.clear_virtual_display();
        self.pending_restore_displays = Some(now);
    }

    /// 登记远端分辨率切换请求进入等待回执状态。
    pub fn begin_display_mode(&mut self) {
        self.pending_display_mode = Some(Instant::now());
    }

    /// 在指定时间戳登记远端分辨率切换请求。
    pub fn begin_display_mode_at(&mut self, now: Instant) {
        self.pending_display_mode = Some(now);
    }

    /// 登记远端缩放比例切换请求进入等待回执状态。
    pub fn begin_display_scale(&mut self) {
        self.pending_display_scale = Some(Instant::now());
    }

    /// 在指定时间戳登记远端缩放比例切换请求。
    pub fn begin_display_scale_at(&mut self, now: Instant) {
        self.pending_display_scale = Some(now);
    }

    /// 挂载收到回执后仍用原计时等待拓扑，静态画面也必须继续巡检。
    pub const fn has_any_pending(&self) -> bool {
        self.pending_privacy_screen.is_some()
            || self.pending_remote_input_lock.is_some()
            || self.pending_host_mute.is_some()
            || self.pending_mic_passthrough.is_some()
            || self.pending_voice_intercom.is_some()
            || self.pending_hardware_codec.is_some()
            || self.pending_virtual_display.is_some()
            || self.pending_restore_displays.is_some()
            || self.pending_display_mode.is_some()
            || self.pending_display_scale.is_some()
    }

    /// 只按各自的发送时间回收请求，旧定时器和无关操作超时都不能提前释放新槽位。
    pub fn expire_stale_pending(&mut self, now: Instant) -> Vec<AckOutcome> {
        let mut outcomes = Vec::new();
        let is_expired =
            |sent_at: Instant| now.saturating_duration_since(sent_at) >= SYSTEM_CONTROL_ACK_TIMEOUT;

        if let Some(op) = self.pending_privacy_screen
            && is_expired(op.sent_at)
        {
            self.pending_privacy_screen = None;
            self.privacy_outcome_unknown = true;
            self.privacy_reconcile_seq = op.tracked.then_some(op.request_seq);
            if op.tracked {
                outcomes.push(AckOutcome::simple(
                    BannerTone::Error,
                    crate::i18n::t("session.ack.timeout_privacy_tracked"),
                ));
            } else {
                self.legacy_privacy_uncertain = true;
                outcomes.push(AckOutcome::simple(
                    BannerTone::Error,
                    crate::i18n::t("session.ack.timeout_privacy_legacy"),
                ));
            }
        }
        if let Some(op) = self.pending_remote_input_lock
            && is_expired(op.sent_at)
        {
            self.pending_remote_input_lock = None;
            self.input_lock_outcome_unknown = true;
            self.input_lock_reconcile_seq = op.tracked.then_some(op.request_seq);
            if op.tracked {
                outcomes.push(AckOutcome::simple(
                    BannerTone::Error,
                    crate::i18n::t("session.ack.timeout_input_lock_tracked"),
                ));
            } else {
                self.legacy_input_lock_uncertain = true;
                outcomes.push(AckOutcome::simple(
                    BannerTone::Error,
                    crate::i18n::t("session.ack.timeout_input_lock_legacy"),
                ));
            }
        }
        if let Some(op) = self.pending_host_mute
            && is_expired(op.sent_at)
        {
            self.pending_host_mute = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                crate::i18n::t("session.ack.timeout_host_mute"),
            ));
        }
        if let Some(op) = self.pending_mic_passthrough
            && is_expired(op.sent_at)
        {
            self.pending_mic_passthrough = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                crate::i18n::t("session.ack.timeout_mic"),
            ));
        }
        if let Some(op) = self.pending_voice_intercom
            && is_expired(op.sent_at)
        {
            self.pending_voice_intercom = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                crate::i18n::t("session.ack.timeout_intercom"),
            ));
        }
        if let Some(op) = self.pending_hardware_codec
            && is_expired(op.sent_at)
        {
            self.pending_hardware_codec = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                crate::i18n::t("session.ack.timeout_hw_codec"),
            ));
        }
        if let Some(sent_at) = self.pending_virtual_display
            && is_expired(sent_at)
        {
            let message = match &self.pending_attach {
                Some(attach) if attach.accepted => {
                    crate::i18n::t("session.ack.timeout_virtual_topology")
                }
                Some(_) => crate::i18n::t("session.ack.timeout_virtual_attach"),
                None => crate::i18n::t("session.ack.timeout_virtual_op"),
            };
            self.clear_virtual_display();
            outcomes.push(AckOutcome::simple(BannerTone::Error, message));
        }
        if let Some(sent_at) = self.pending_restore_displays
            && is_expired(sent_at)
        {
            self.pending_restore_displays = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                crate::i18n::t("session.ack.timeout_restore_displays"),
            ));
        }
        if let Some(sent_at) = self.pending_display_mode
            && is_expired(sent_at)
        {
            self.pending_display_mode = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                crate::i18n::t("session.ack.timeout_display_mode"),
            ));
        }
        if let Some(sent_at) = self.pending_display_scale
            && is_expired(sent_at)
        {
            self.pending_display_scale = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                crate::i18n::t("session.ack.timeout_display_scale"),
            ));
        }

        outcomes
    }

    /// 断线或换代时连同已收到回执、仍在等拓扑的槽位一起释放，避免跨会话误绑。
    pub fn reset_pending(&mut self) {
        self.pending_privacy_screen = None;
        self.pending_remote_input_lock = None;
        self.pending_host_mute = None;
        self.pending_mic_passthrough = None;
        self.pending_voice_intercom = None;
        self.pending_hardware_codec = None;
        self.clear_virtual_display();
        self.pending_restore_displays = None;
        self.pending_display_mode = None;
        self.pending_display_scale = None;
    }

    /// 以单一入口提交已确认的防窥模式，集中维护 `privacy_screen_enabled == (mode != Off)` 不变量。
    pub(crate) fn commit_privacy_mode(&mut self, mode: PrivacyScreenMode) {
        self.privacy_mode = mode;
        self.privacy_screen_enabled = mode != PrivacyScreenMode::Off;
    }

    /// 返回快捷防窥开关下一次应请求的目标模式；显式恢复关闭由独立入口保证不被抑制。
    pub const fn next_privacy_toggle_target(&self) -> PrivacyScreenMode {
        if self.privacy_screen_enabled {
            PrivacyScreenMode::Off
        } else {
            PrivacyScreenMode::BlackoutCurtain
        }
    }

    /// 判定当前模式下是否应放行一次防窥请求：显式 `Off` 永远允许发送作为恢复路径，
    /// 仅抑制与当前已确认态重复的非 `Off` 请求。
    pub fn should_send_privacy_mode(&self, target: PrivacyScreenMode) -> bool {
        target == PrivacyScreenMode::Off || self.privacy_mode != target
    }

    /// 在重连或新会话代次建立时重置全部主机作用域的已提交开关态并清空挂起队列，
    /// 彻底杜绝旧会话的防窥/静音/锁键鼠/麦克风/硬解状态残留到新会话。
    pub fn reset_for_new_session(&mut self) {
        self.commit_privacy_mode(PrivacyScreenMode::Off);
        self.legacy_privacy_uncertain = false;
        self.privacy_outcome_unknown = false;
        self.privacy_reconcile_seq = None;
        self.privacy_recovery_pending = false;
        self.host_muted = false;
        self.remote_input_locked = false;
        self.legacy_input_lock_uncertain = false;
        self.input_lock_outcome_unknown = false;
        self.input_lock_reconcile_seq = None;
        self.input_lock_recovery_pending = false;
        self.mic_passthrough_enabled = false;
        self.voice_intercom_enabled = false;
        self.hardware_codec_enabled = true;
        self.restore_host_audio = true;
        self.reset_pending();
    }
}
