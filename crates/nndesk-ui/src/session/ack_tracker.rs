//! 远端系统控制 Ack 驱动状态机：零假成功提交、防止连点状态反转与 8 秒超时自动清理。
//!
//! 保持纯内存状态机（无 GPUI 或异步运行时依赖），便于在 `tests/` 确定性验证所有分支与超时恢复。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::{RemotePowerAction, SystemControlKind};
use nndesk_domain::PrivacyScreenMode;

use crate::bridge::SystemControlAck;

/// 系统控制回执最长等待超时（8 秒）：若被控端未在期限内返回 Ack，则清理挂起态并提示重试。
pub const SYSTEM_CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(8);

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
    fn simple(tone: BannerTone, message: impl Into<String>) -> Self {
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
}

/// 远端安全、音频、显示与编解码开关的 Ack 驱动状态机：
/// 发送后仅登记带时间戳的 `pending_*`，只有收到被控端 `accepted == true` 的真实回执才提交新状态；
/// 若超过 8 秒未收到回执，自动清理挂起态并返回告警，彻底消除永久卡在「等待确认」。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemControlAckTracker {
    pub privacy_screen_enabled: bool,
    pub privacy_mode: PrivacyScreenMode,
    pub pending_privacy_screen: Option<PendingControlOp<PrivacyScreenMode>>,
    pub remote_input_locked: bool,
    pub pending_remote_input_lock: Option<PendingControlOp<bool>>,
    pub host_muted: bool,
    pub pending_host_mute: Option<PendingControlOp<bool>>,
    pub mic_passthrough_enabled: bool,
    pub pending_mic_passthrough: Option<PendingControlOp<bool>>,
    pub restore_host_audio: bool,
    pub hardware_codec_enabled: bool,
    pub pending_hardware_codec: Option<PendingControlOp<bool>>,
    pub pending_virtual_display: Option<Instant>,
    pub pending_restore_displays: Option<Instant>,
    pub pending_display_mode: Option<Instant>,
    pub pending_display_scale: Option<Instant>,
}

impl Default for SystemControlAckTracker {
    /// 构造默认会话控制态：安全开关初始关闭，远控结束后默认恢复被控端声音、默认开启硬件编解码。
    fn default() -> Self {
        Self {
            privacy_screen_enabled: false,
            privacy_mode: PrivacyScreenMode::Off,
            pending_privacy_screen: None,
            remote_input_locked: false,
            pending_remote_input_lock: None,
            host_muted: false,
            pending_host_mute: None,
            mic_passthrough_enabled: false,
            pending_mic_passthrough: None,
            restore_host_audio: true,
            hardware_codec_enabled: true,
            pending_hardware_codec: None,
            pending_virtual_display: None,
            pending_restore_displays: None,
            pending_display_mode: None,
            pending_display_scale: None,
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
        self.pending_privacy_screen = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        match target {
            PrivacyScreenMode::Off => "正在请求关闭被控端防窥模式…",
            PrivacyScreenMode::BlackoutCurtain => "正在请求开启被控端隐私屏保…",
            PrivacyScreenMode::MonitorPowerOff => "正在请求关闭被控端物理显示屏…",
        }
    }

    /// 登记锁定远端键鼠目标态（不提前翻转 `remote_input_locked`），返回等待提示文案。
    pub fn begin_lock_remote_input(&mut self, target: bool) -> &'static str {
        self.begin_lock_remote_input_at(target, Instant::now())
    }

    /// 在指定时间戳登记锁定远端键鼠目标态。
    pub fn begin_lock_remote_input_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_remote_input_lock = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        if target {
            "正在请求锁定远端键鼠…"
        } else {
            "正在请求解锁远端键鼠…"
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
        });
        if target {
            "正在请求静音被控端外放…"
        } else {
            "正在请求取消被控端静音…"
        }
    }

    /// 登记本地麦克风透传目标态（不提前翻转 `mic_passthrough_enabled`），返回等待提示文案。
    pub fn begin_mic_passthrough(&mut self, target: bool) -> &'static str {
        self.begin_mic_passthrough_at(target, Instant::now())
    }

    /// 在指定时间戳登记本地麦克风透传目标态。
    pub fn begin_mic_passthrough_at(&mut self, target: bool, now: Instant) -> &'static str {
        self.pending_mic_passthrough = Some(PendingControlOp {
            target,
            sent_at: now,
        });
        if target {
            "正在请求开启麦克风透传…"
        } else {
            "正在请求关闭麦克风透传…"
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
        });
        if target {
            "正在请求启用硬件编解码…"
        } else {
            "正在请求切换为软件编解码…"
        }
    }

    /// 登记虚拟显示器请求进入等待回执状态。
    pub fn begin_virtual_display(&mut self) {
        self.pending_virtual_display = Some(Instant::now());
    }

    /// 在指定时间戳登记虚拟显示器请求。
    pub fn begin_virtual_display_at(&mut self, now: Instant) {
        self.pending_virtual_display = Some(now);
    }

    /// 登记恢复物理显示器拓扑请求进入等待回执状态。
    pub fn begin_restore_displays(&mut self) {
        self.pending_restore_displays = Some(Instant::now());
    }

    /// 在指定时间戳登记恢复物理显示器请求。
    pub fn begin_restore_displays_at(&mut self, now: Instant) {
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

    /// 返回当前是否存在任意尚未收到回执的挂起系统控制操作。
    pub const fn has_any_pending(&self) -> bool {
        self.pending_privacy_screen.is_some()
            || self.pending_remote_input_lock.is_some()
            || self.pending_host_mute.is_some()
            || self.pending_mic_passthrough.is_some()
            || self.pending_hardware_codec.is_some()
            || self.pending_virtual_display.is_some()
            || self.pending_restore_displays.is_some()
            || self.pending_display_mode.is_some()
            || self.pending_display_scale.is_some()
    }

    /// 清理所有超过 8 秒仍未收到被控端 Ack 的挂起请求，返回可读中文超时告警列表。
    pub fn expire_stale_pending(&mut self, now: Instant) -> Vec<AckOutcome> {
        let mut outcomes = Vec::new();
        let is_expired =
            |sent_at: Instant| now.saturating_duration_since(sent_at) >= SYSTEM_CONTROL_ACK_TIMEOUT;

        if let Some(op) = self.pending_privacy_screen
            && is_expired(op.sent_at)
        {
            self.pending_privacy_screen = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "被控端防窥模式确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_remote_input_lock
            && is_expired(op.sent_at)
        {
            self.pending_remote_input_lock = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "锁定远端键鼠确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_host_mute
            && is_expired(op.sent_at)
        {
            self.pending_host_mute = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "被控端静音确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_mic_passthrough
            && is_expired(op.sent_at)
        {
            self.pending_mic_passthrough = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "麦克风透传确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(op) = self.pending_hardware_codec
            && is_expired(op.sent_at)
        {
            self.pending_hardware_codec = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "硬件编解码切换确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(sent_at) = self.pending_virtual_display
            && is_expired(sent_at)
        {
            self.pending_virtual_display = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "启用超级屏虚拟显示器超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(sent_at) = self.pending_restore_displays
            && is_expired(sent_at)
        {
            self.pending_restore_displays = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "恢复物理显示器确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(sent_at) = self.pending_display_mode
            && is_expired(sent_at)
        {
            self.pending_display_mode = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "切换远端分辨率确认超时（超过 8 秒未响应），请重试",
            ));
        }
        if let Some(sent_at) = self.pending_display_scale
            && is_expired(sent_at)
        {
            self.pending_display_scale = None;
            outcomes.push(AckOutcome::simple(
                BannerTone::Error,
                "修改远端缩放比例确认超时（超过 8 秒未响应），请重试",
            ));
        }

        outcomes
    }

    /// 消费一条来自被控端的 `ControlMessage::SystemControlAck` 回执，按 `accepted` 真值提交或丢弃挂起态。
    pub fn apply_ack(&mut self, ack: &SystemControlAck) -> AckOutcome {
        let custom_detail = ack
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match ack.action {
            SystemControlKind::PrivacyScreen => {
                let target = self.pending_privacy_screen.take().map(|op| op.target);
                if ack.accepted {
                    let fallback = if self.privacy_screen_enabled {
                        PrivacyScreenMode::Off
                    } else {
                        PrivacyScreenMode::BlackoutCurtain
                    };
                    let committed = target.unwrap_or(fallback);
                    self.privacy_mode = committed;
                    self.privacy_screen_enabled = committed != PrivacyScreenMode::Off;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        match committed {
                            PrivacyScreenMode::Off => "被控端防窥模式已关闭",
                            PrivacyScreenMode::BlackoutCurtain => "被控端隐私屏保已开启",
                            PrivacyScreenMode::MonitorPowerOff => "已关闭被控端物理显示屏",
                        }
                        .to_owned()
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("被控端防窥模式操作失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换防窥模式".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::LockRemoteInput => {
                let target = self.pending_remote_input_lock.take().map(|op| op.target);
                if ack.accepted {
                    let committed = target.unwrap_or(!self.remote_input_locked);
                    self.remote_input_locked = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "已锁定远端键鼠".to_owned()
                        } else {
                            "已解锁远端键鼠".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("锁定远端键鼠失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换键鼠锁定".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::MuteHostAudio => {
                let target = self.pending_host_mute.take().map(|op| op.target);
                if ack.accepted {
                    let committed = target.unwrap_or(!self.host_muted);
                    self.host_muted = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "已静音被控端外放".to_owned()
                        } else {
                            "已取消被控端静音".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("被控端静音切换失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换静音状态".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::MicPassthrough => {
                let target = self.pending_mic_passthrough.take().map(|op| op.target);
                if ack.accepted {
                    let committed = target.unwrap_or(!self.mic_passthrough_enabled);
                    self.mic_passthrough_enabled = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "麦克风透传已开启".to_owned()
                        } else {
                            "麦克风透传已关闭".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("麦克风透传切换失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝麦克风透传".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::HardwareCodec => {
                let target = self.pending_hardware_codec.take().map(|op| op.target);
                if ack.accepted {
                    let committed = target.unwrap_or(!self.hardware_codec_enabled);
                    self.hardware_codec_enabled = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "本次会话已启用硬件编解码".to_owned()
                        } else {
                            "本次会话已切换为软件编解码".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("切换硬件编解码失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持切换硬件编解码".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::VirtualDisplay => {
                self.pending_virtual_display = None;
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail.unwrap_or("超级屏虚拟显示器已启用").to_owned(),
                        virtual_display_accepted: true,
                        displays_restored: false,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| format!("启用超级屏失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝创建虚拟显示器".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::RestoreDisplays => {
                self.pending_restore_displays = None;
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail.unwrap_or("已恢复物理显示器拓扑").to_owned(),
                        virtual_display_accepted: false,
                        displays_restored: true,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| format!("恢复物理显示器失败：{d}"))
                        .unwrap_or_else(|| "被控端未能恢复物理显示器拓扑".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::DisplayMode => {
                self.pending_display_mode = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("远端显示器分辨率已切换"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("切换远端分辨率失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝切换目标分辨率".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::DisplayScale => {
                self.pending_display_scale = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("远端显示器缩放比例已生效"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("修改远端缩放失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝修改缩放比例".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::LaunchApp => {
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("已在远端启动应用"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("远端启动应用失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝启动指定应用".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::PowerAction(power) => {
                let action_label = match power {
                    RemotePowerAction::LockScreen => "远端锁屏",
                    RemotePowerAction::SignOut => "注销远端会话",
                    RemotePowerAction::Restart => "重启远端设备",
                    RemotePowerAction::Shutdown => "关闭远端设备",
                    RemotePowerAction::SendCtrlAltDel => "发送 Ctrl+Alt+Del",
                };
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("被控端已执行：{action_label}")),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("{action_label}失败：{d}"))
                        .unwrap_or_else(|| format!("被控端拒绝执行：{action_label}"));
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
        }
    }

    /// 在断线或会话代次切换时清空所有未确认挂起状态，避免旧会话状态串扰。
    pub fn reset_pending(&mut self) {
        self.pending_privacy_screen = None;
        self.pending_remote_input_lock = None;
        self.pending_host_mute = None;
        self.pending_mic_passthrough = None;
        self.pending_hardware_codec = None;
        self.pending_virtual_display = None;
        self.pending_restore_displays = None;
        self.pending_display_mode = None;
        self.pending_display_scale = None;
    }

    /// 在重连或新会话代次建立时重置全部主机作用域的已提交开关态并清空挂起队列，
    /// 彻底杜绝旧会话的防窥/静音/锁键鼠/麦克风/硬解状态残留到新会话。
    pub fn reset_for_new_session(&mut self) {
        self.privacy_screen_enabled = false;
        self.privacy_mode = PrivacyScreenMode::Off;
        self.host_muted = false;
        self.remote_input_locked = false;
        self.mic_passthrough_enabled = false;
        self.hardware_codec_enabled = true;
        self.restore_host_audio = true;
        self.reset_pending();
    }
}
