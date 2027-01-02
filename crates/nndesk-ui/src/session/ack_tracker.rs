//! 远端系统控制 Ack 驱动状态机：零假成功提交、防止连点状态反转与 8 秒超时自动清理。
//!
//! 保持纯内存状态机（无 GPUI 或异步运行时依赖），便于在 `tests/` 确定性验证所有分支与超时恢复。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::PrivacyScreenMode;

#[path = "ack_tracker_apply.rs"]
mod apply;
#[path = "ack_tracker_tracked.rs"]
mod tracked;

#[cfg(test)]
use nndesk_application::DisplayDescriptor;
#[cfg(test)]
#[path = "../../tests/session/virtual_attach.rs"]
mod tests;

/// 系统控制回执最长等待超时（8 秒）：若被控端未在期限内返回 Ack，则清理挂起态并提示重试。
pub const SYSTEM_CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) fn waiting_for_virtual_topology_message() -> &'static str {
    crate::i18n::t("session.ack.waiting_for_virtual_topology")
}

/// 轻状态反馈条语义色级别：区分普通等待、成功确认与失败告警。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BannerTone {
    #[default]
    Info,
    Success,
    Error,
}

/// 系统控制指令收到真实 `SystemControlAck` 或超时清理后的状态推进结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AckOutcome {
    pub tone: BannerTone,
    pub message: String,
    pub virtual_display_accepted: bool,
    pub displays_restored: bool,
}

impl AckOutcome {
    /// 构造常规无显示拓扑变化的回执反馈。
    pub(super) fn simple(tone: BannerTone, message: impl Into<String>) -> Self {
        Self {
            tone,
            message: message.into(),
            virtual_display_accepted: false,
            displays_restored: false,
        }
    }
}

/// 挂起中的单次系统控制操作，记录目标态与发出时间用于防止连点反转与 8 秒超时清理。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingControlOp<T: Copy = bool> {
    pub target: T,
    pub sent_at: Instant,
    /// 本次请求的单调序号；旧版协议回执不带序号时仅作为本地串行依据。
    pub request_seq: u64,
    /// 发送时对端是否支持带序号回执；为真时拒绝用无序号旧 ACK 提交该请求。
    pub tracked: bool,
    /// 旧版对端上一请求已超时后发出的新请求：任何迟到无序号 ACK 都不可信。
    pub legacy_uncertain_retry: bool,
}

/// 带序号系统控制回执的已校验载荷，供 UI 状态机与桥接层解耦并避免多参数散落。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackedSystemControlAck {
    pub action: nndesk_application::SystemControlKind,
    pub request_seq: u64,
    pub accepted: bool,
    pub effective_privacy_mode: PrivacyScreenMode,
    pub input_locked: bool,
    pub recovery_pending: bool,
    pub detail: Option<String>,
}

/// 挂载复用虚拟屏操作的发送时间，回执和拓扑只共同完成一次请求，不能各自续期。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingVirtualAttach {
    pub(super) slot: u8,
    pub(super) existing: Vec<(u16, String)>,
    pub(super) accepted: bool,
}

/// 远端安全、音频、显示与编解码开关的 Ack 驱动状态机：
/// 发送后仅登记带时间戳的 `pending_*`，只有收到被控端 `accepted == true` 的真实回执才提交新状态；
/// 若超过 8 秒未收到回执，自动清理挂起态并返回告警，彻底消除永久卡在「等待确认」。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemControlAckTracker {
    pub privacy_screen_enabled: bool,
    pub privacy_mode: PrivacyScreenMode,
    pub pending_privacy_screen: Option<PendingControlOp<PrivacyScreenMode>>,
    /// 对端已声明 `FEAT_SYSTEM_CONTROL_TRACKED_ACK`，请求与回执按序号严格关联。
    pub tracked_protocol: bool,
    /// 旧版对端防窥回执超时未到：实际模式未知，新操作未对账前不得盲信迟到 ACK。
    pub legacy_privacy_uncertain: bool,
    /// 任意协议防窥请求超时后进入待对账态（允许显式 Off，阻断新的开启盲发）。
    pub privacy_outcome_unknown: bool,
    /// 超时请求的序号，供迟到带序号权威回执精确对账清除未知态。
    pub privacy_reconcile_seq: Option<u64>,
    /// 被控端在最近一次防窥回执中声明仍有未完成的恢复责任。
    pub privacy_recovery_pending: bool,
    pub remote_input_locked: bool,
    pub pending_remote_input_lock: Option<PendingControlOp<bool>>,
    /// 旧版对端锁键鼠回执超时未到：实际锁定状态未知，需对账或重连。
    pub legacy_input_lock_uncertain: bool,
    /// 任意协议键鼠锁定请求超时后进入待对账态（允许显式解锁 false，阻断新的锁定盲发）。
    pub input_lock_outcome_unknown: bool,
    /// 超时键鼠锁定请求序号，供迟到权威回执对账清除未知态。
    pub input_lock_reconcile_seq: Option<u64>,
    /// 被控端在最近一次锁键鼠回执中声明仍有未释放的物理输入锁。
    pub input_lock_recovery_pending: bool,
    pub host_muted: bool,
    pub pending_host_mute: Option<PendingControlOp<bool>>,
    pub mic_passthrough_enabled: bool,
    pub pending_mic_passthrough: Option<PendingControlOp<bool>>,
    pub voice_intercom_enabled: bool,
    pub pending_voice_intercom: Option<PendingControlOp<bool>>,
    pub restore_host_audio: bool,
    pub hardware_codec_enabled: bool,
    pub pending_hardware_codec: Option<PendingControlOp<bool>>,
    pub pending_virtual_display: Option<Instant>,
    pub(super) pending_attach: Option<PendingVirtualAttach>,
    pub pending_restore_displays: Option<Instant>,
    pub pending_display_mode: Option<Instant>,
    pub pending_display_scale: Option<Instant>,
    /// 本地请求序号计数器，跨重连也保持单调，便于识别非常古老的迟到回执。
    pub next_request_seq: u64,
}

impl Default for SystemControlAckTracker {
    /// 构造默认会话控制态：安全开关初始关闭，远控结束后默认恢复被控端声音、默认开启硬件编解码。
    fn default() -> Self {
        Self {
            privacy_screen_enabled: false,
            privacy_mode: PrivacyScreenMode::Off,
            pending_privacy_screen: None,
            tracked_protocol: false,
            legacy_privacy_uncertain: false,
            privacy_outcome_unknown: false,
            privacy_reconcile_seq: None,
            privacy_recovery_pending: false,
            remote_input_locked: false,
            pending_remote_input_lock: None,
            legacy_input_lock_uncertain: false,
            input_lock_outcome_unknown: false,
            input_lock_reconcile_seq: None,
            input_lock_recovery_pending: false,
            host_muted: false,
            pending_host_mute: None,
            mic_passthrough_enabled: false,
            pending_mic_passthrough: None,
            voice_intercom_enabled: false,
            pending_voice_intercom: None,
            restore_host_audio: true,
            hardware_codec_enabled: true,
            pending_hardware_codec: None,
            pending_virtual_display: None,
            pending_attach: None,
            pending_restore_displays: None,
            pending_display_mode: None,
            pending_display_scale: None,
            next_request_seq: 0,
        }
    }
}

impl SystemControlAckTracker {
    /// 登记隐私防窥黑屏开关目标态（默认映射到 `BlackoutCurtain` / `Off`），保持布尔入口兼容。
    pub fn begin_privacy_screen(&mut self, target: bool) -> &'static str {
        let mode = if target {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.begin_privacy_mode_at(mode, Instant::now())
    }

    /// 登记精细防窥模式目标态（不提前翻转已确认态），返回等待提示文案。
    pub fn begin_privacy_mode(&mut self, target: PrivacyScreenMode) -> &'static str {
        self.begin_privacy_mode_at(target, Instant::now())
    }

    /// 在指定时间戳登记防窥模式目标态，便于单元测试确定性校验 8 秒超时。
    pub fn begin_privacy_mode_at(
        &mut self,
        target: PrivacyScreenMode,
        now: Instant,
    ) -> &'static str {
        let request_seq = self.allocate_request_seq();
        let tracked = self.tracked_protocol;
        let legacy_uncertain_retry = !tracked && self.legacy_privacy_uncertain;
        self.pending_privacy_screen = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq,
            tracked,
            legacy_uncertain_retry,
        });
        match target {
            PrivacyScreenMode::Off => crate::i18n::t("session.ack.request_privacy_off"),
            PrivacyScreenMode::BlackoutCurtain => {
                crate::i18n::t("session.ack.request_privacy_curtain")
            }
            PrivacyScreenMode::MonitorPowerOff => {
                crate::i18n::t("session.ack.request_privacy_poweroff")
            }
        }
    }

    /// 登记锁定远端键鼠目标态（不提前翻转 `remote_input_locked`），返回等待提示文案。
    pub fn begin_lock_remote_input(&mut self, target: bool) -> &'static str {
        self.begin_lock_remote_input_at(target, Instant::now())
    }

    /// 在指定时间戳登记锁定远端键鼠目标态。
    pub fn begin_lock_remote_input_at(&mut self, target: bool, now: Instant) -> &'static str {
        let request_seq = self.allocate_request_seq();
        let tracked = self.tracked_protocol;
        let legacy_uncertain_retry = !tracked && self.legacy_input_lock_uncertain;
        self.pending_remote_input_lock = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq,
            tracked,
            legacy_uncertain_retry,
        });
        if target {
            crate::i18n::t("session.ack.request_lock_input")
        } else {
            crate::i18n::t("session.ack.request_unlock_input")
        }
    }

    /// 登记被控端外放静音目标态（不提前翻转 `host_muted`），返回等待提示文案。
    pub fn begin_host_mute(&mut self, target: bool) -> &'static str {
        self.begin_host_mute_at(target, Instant::now())
    }

    /// 在指定时间戳登记被控端外放静音目标态。
    pub fn begin_host_mute_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_host_mute = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq: 0,
            tracked: false,
            legacy_uncertain_retry: false,
        });
        if target {
            crate::i18n::t("session.ack.request_host_mute")
        } else {
            crate::i18n::t("session.ack.request_host_unmute")
        }
    }

    /// 登记虚拟麦克风透传目标态（不提前翻转 `mic_passthrough_enabled`），开启时清理冲突的语音对讲挂起项。
    pub fn begin_mic_passthrough(&mut self, target: bool) -> &'static str {
        self.begin_mic_passthrough_at(target, Instant::now())
    }

    /// 在指定时间戳登记虚拟麦克风透传目标态。
    pub fn begin_mic_passthrough_at(&mut self, target: bool, now: Instant) -> &'static str {
        if target {
            self.pending_voice_intercom = None;
        }
        self.pending_mic_passthrough = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq: 0,
            tracked: false,
            legacy_uncertain_retry: false,
        });
        if target {
            crate::i18n::t("session.ack.request_mic_on")
        } else {
            crate::i18n::t("session.ack.request_mic_off")
        }
    }

    /// 登记扬声器语音对讲目标态（不提前翻转 `voice_intercom_enabled`），开启时清理冲突的虚拟麦克风挂起项。
    pub fn begin_voice_intercom(&mut self, target: bool) -> &'static str {
        self.begin_voice_intercom_at(target, Instant::now())
    }

    /// 在指定时间戳登记扬声器语音对讲目标态。
    pub fn begin_voice_intercom_at(&mut self, target: bool, now: Instant) -> &'static str {
        if target {
            self.pending_mic_passthrough = None;
        }
        self.pending_voice_intercom = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq: 0,
            tracked: false,
            legacy_uncertain_retry: false,
        });
        if target {
            crate::i18n::t("session.ack.request_intercom_on")
        } else {
            crate::i18n::t("session.ack.request_intercom_off")
        }
    }

    /// 登记本次会话硬件编解码偏好切换目标态，返回等待提示文案。
    pub fn begin_hardware_codec(&mut self, target: bool) -> &'static str {
        self.begin_hardware_codec_at(target, Instant::now())
    }

    /// 在指定时间戳登记硬件编解码偏好目标态。
    pub fn begin_hardware_codec_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_hardware_codec = Some(PendingControlOp {
            target,
            sent_at: now,
            request_seq: 0,
            tracked: false,
            legacy_uncertain_retry: false,
        });
        if target {
            crate::i18n::t("session.ack.request_hw_codec_on")
        } else {
            crate::i18n::t("session.ack.request_hw_codec_off")
        }
    }

    /// 分配全局单调请求序号，供新协议带序号请求与回执关联，防止旧 ACK 跨请求误提交。
    fn allocate_request_seq(&mut self) -> u64 {
        self.next_request_seq = self.next_request_seq.saturating_add(1);
        self.next_request_seq
    }

    /// 同步对端是否支持带序号系统控制回执；切回旧端时保留旧版串行与超时不确定语义。
    pub fn set_tracked_protocol(&mut self, tracked: bool) {
        self.tracked_protocol = tracked;
    }

    /// 本地发送失败时按原请求序号原子撤销防窥 pending；序号不匹配（已有新请求/回执）时绝不误清。
    pub fn withdraw_pending_privacy_request(&mut self, request_seq: Option<u64>) -> bool {
        let matches = self
            .pending_privacy_screen
            .as_ref()
            .is_some_and(|op| match request_seq {
                Some(seq) => op.tracked && op.request_seq == seq,
                None => !op.tracked,
            });
        if matches {
            self.pending_privacy_screen = None;
        }
        matches
    }

    /// 本地发送失败时按原请求序号原子撤销物理输入锁 pending。
    pub fn withdraw_pending_input_lock_request(&mut self, request_seq: Option<u64>) -> bool {
        let matches = self
            .pending_remote_input_lock
            .as_ref()
            .is_some_and(|op| match request_seq {
                Some(seq) => op.tracked && op.request_seq == seq,
                None => !op.tracked,
            });
        if matches {
            self.pending_remote_input_lock = None;
        }
        matches
    }

    /// 返回当前挂起的防窥请求序号，供桥接层发送带序号请求消息。
    pub fn pending_privacy_request_seq(&self) -> Option<u64> {
        self.pending_privacy_screen.map(|op| op.request_seq)
    }

    /// 返回当前挂起的锁键鼠请求序号，供桥接层发送带序号请求消息。
    pub fn pending_input_lock_request_seq(&self) -> Option<u64> {
        self.pending_remote_input_lock.map(|op| op.request_seq)
    }

    /// 防窥状态是否因超时而未知；此时仅允许显式 Off 恢复，阻断新的开启盲发。
    pub const fn privacy_reconcile_required(&self) -> bool {
        self.legacy_privacy_uncertain || self.privacy_outcome_unknown
    }

    /// 键鼠锁定状态是否因超时而未知；此时仅允许显式解锁 false，阻断新的锁定盲发。
    pub const fn input_lock_reconcile_required(&self) -> bool {
        self.legacy_input_lock_uncertain || self.input_lock_outcome_unknown
    }

}

