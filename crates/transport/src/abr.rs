//! AIMD / GCC-Lite 自适应码率（ABR）与拥塞反馈控制器。
//!
//! 核心机制：
//! - 新增 `IdleHold` 空闲冻结态：当采样窗口无常规运动帧（`window_sent == 0` 或仅发 1~2fps 静态保活脉冲帧）时，
//!   严禁执行 `AdditiveRecovery` 将码率盲目推满至 45~120 Mbps；连续静置后平缓收敛至热启动安全水位，
//!   并在恢复运动的首批窗口平滑起步预热 QUIC BBRv3 拥塞窗口；
//! - 支持微秒级浮点 RTT 梯度追踪，消除 `<1ms` 局域网整数截断造成的排队延迟失真；
//! - 单次视频流丢弃/重置（`delta_dropped >= 1` 或 `delta_stream_resets >= 1`）立即置 `should_request_idr = true`。
//!
//! @author kongweiguang

use std::time::Instant;

use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::{StreamProfile, TransportPathKind};

pub use crate::abr_config::{AbrConfig, initial_bitrate_for_path};
use crate::abr_config::{RELAY_EMERGENCY_MIN_BITRATE_KBPS, path_tier};

/// 采样到的实时链路拥塞等级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CongestionLevel {
    Healthy,
    Mild,
    Severe,
}

/// 单次 ABR 决策的主要原因，便于遥测日志与性能面板归因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbrAdjustmentReason {
    Initial,
    Throttled,
    PathChanged,
    SevereCongestion,
    MildCongestion,
    QueueBackpressure,
    AdditiveRecovery,
    /// 桌面静止或仅发送 1~2fps 静态保活脉冲帧时冻结加性探测，防止静置期间盲目推满码率。
    IdleHold,
    Steady,
}

/// 喂给 ABR 控制器的单次实时网络与队列观测样本。
#[derive(Clone, Debug, PartialEq)]
pub struct AbrSample {
    pub stats: PeerConnectionStats,
    pub dropped_video_frames: u64,
    pub sampled_at: Instant,
}

/// 喂给 ABR 控制器的高精度微秒浮点 RTT 与媒体发送活跃度上下文。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AbrLinkActivity {
    pub rtt_ms_f32: Option<f32>,
    pub window_sent_packets: Option<u64>,
    pub regular_video_frames_sent: u64,
    pub keepalive_frames_sent: u64,
    pub delta_stream_resets: u64,
}

impl AbrLinkActivity {
    /// 构造常规活跃运动窗口的采样上下文。
    pub const fn active_motion(
        rtt_ms_f32: f32,
        window_sent_packets: u64,
        regular_video_frames_sent: u64,
    ) -> Self {
        Self {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_sent_packets: Some(window_sent_packets),
            regular_video_frames_sent,
            keepalive_frames_sent: 0,
            delta_stream_resets: 0,
        }
    }

    /// 构造完全静默或仅含 1~2fps 静态保活脉冲帧的空闲窗口上下文。
    pub const fn idle_or_keepalive(
        rtt_ms_f32: f32,
        window_sent_packets: u64,
        keepalive_frames_sent: u64,
    ) -> Self {
        Self {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_sent_packets: Some(window_sent_packets),
            regular_video_frames_sent: 0,
            keepalive_frames_sent,
            delta_stream_resets: 0,
        }
    }
}

/// ABR 控制器输出的平滑码率与帧率建议。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AbrDecision {
    pub recommended_bitrate_kbps: u32,
    pub recommended_fps: u16,
    pub congestion_level: CongestionLevel,
    pub should_request_idr: bool,
    pub reason: AbrAdjustmentReason,
}

pub(crate) struct CongestionSignals {
    pub(crate) smoothed_queue_delay_ms: f32,
    pub(crate) instant_queue_delay_ms: f32,
    pub(crate) instant_loss_pct: f32,
    pub(crate) delta_dropped: u64,
    pub(crate) delta_stream_resets: u64,
    pub(crate) is_idle_window: bool,
}

pub(crate) struct BitrateEvalCtx<'a> {
    pub(crate) congestion: CongestionLevel,
    pub(crate) signals: &'a CongestionSignals,
    pub(crate) path_changed: bool,
    pub(crate) path_upgraded: bool,
    pub(crate) sampled_at: Instant,
    pub(crate) cap_kbps: f32,
    pub(crate) effective_rtt_u32: u32,
}

/// 基于延迟梯度（GCC-Lite）、空闲冻结（`IdleHold`）、BBRv3 唤醒预热与指数震荡退避的自适应码率控制器。
#[derive(Clone, Debug)]
pub struct AbrController {
    pub(crate) config: AbrConfig,
    pub(crate) current_bitrate_kbps: f32,
    pub(crate) current_fps: u16,
    pub(crate) last_path: TransportPathKind,
    pub(crate) baseline_rtt_ms: Option<f32>,
    pub(crate) smoothed_rtt_ms: Option<f32>,
    pub(crate) last_raw_rtt_ms: Option<f32>,
    pub(crate) smoothed_jitter_ms: f32,
    pub(crate) smoothed_loss_pct: f32,
    pub(crate) last_dropped_frames: u64,
    pub(crate) prev_congestion: CongestionLevel,
    pub(crate) mild_streak: u8,
    pub(crate) healthy_streak: u8,
    pub(crate) cooldown_ticks: u8,
    pub(crate) oscillation_streak: u8,
    pub(crate) in_idle_hold: bool,
    pub(crate) idle_hold_ticks: u8,
    pub(crate) bbr_warmup_ticks: u8,
    pub(crate) last_congestion_at: Option<Instant>,
    pub(crate) last_congestion_bitrate_kbps: Option<f32>,
    pub(crate) last_update_at: Option<Instant>,
}

impl AbrController {
    /// 使用指定调优参数创建 ABR 控制器，并钳位初始码率与帧率。
    pub fn new(config: AbrConfig) -> Self {
        let initial_bitrate = config
            .initial_bitrate_kbps
            .clamp(config.min_bitrate_kbps, config.max_bitrate_kbps);
        let initial_fps = config.max_fps.max(config.min_fps);
        Self {
            config,
            current_bitrate_kbps: initial_bitrate as f32,
            current_fps: initial_fps,
            last_path: TransportPathKind::Connecting,
            baseline_rtt_ms: None,
            smoothed_rtt_ms: None,
            last_raw_rtt_ms: None,
            smoothed_jitter_ms: 0.0,
            smoothed_loss_pct: 0.0,
            last_dropped_frames: 0,
            prev_congestion: CongestionLevel::Healthy,
            mild_streak: 0,
            healthy_streak: 0,
            cooldown_ticks: 0,
            oscillation_streak: 0,
            in_idle_hold: false,
            idle_hold_ticks: 0,
            bbr_warmup_ticks: 0,
            last_congestion_at: None,
            last_congestion_bitrate_kbps: None,
            last_update_at: None,
        }
    }

    /// 基于领域 `StreamProfile` 快速构造 ABR 控制器。
    pub fn from_profile(profile: &StreamProfile) -> Self {
        Self::new(AbrConfig::from_profile(profile))
    }

    /// 热更新目标 `StreamProfile` 上下限（如控制中心切换画质档位或帧率），不断开连接即刻生效。
    pub fn reconfigure_from_profile(&mut self, profile: &StreamProfile) {
        let new_config = AbrConfig::from_profile(profile);
        let max_increased = new_config.max_bitrate_kbps > self.config.max_bitrate_kbps;
        let fps_increased = new_config.max_fps > self.config.max_fps;
        let last_rtt_ms = self.last_raw_rtt_ms.unwrap_or(0.0).ceil().max(0.0) as u32;
        let path_cap = new_config.effective_path_bitrate_cap(self.last_path, last_rtt_ms) as f32;

        if self.prev_congestion == CongestionLevel::Healthy && max_increased {
            let boost = (new_config.initial_bitrate_kbps as f32).min(path_cap);
            self.current_bitrate_kbps = self.current_bitrate_kbps.max(boost);
        }
        self.current_bitrate_kbps = self.current_bitrate_kbps.clamp(
            new_config.min_bitrate_kbps as f32,
            new_config.max_bitrate_kbps as f32,
        );

        if self.prev_congestion == CongestionLevel::Healthy
            && fps_increased
            && matches!(
                self.last_path,
                TransportPathKind::DirectLan | TransportPathKind::DirectWan
            )
        {
            self.current_fps = self.current_fps.max(new_config.max_fps);
        }
        self.current_fps = self
            .current_fps
            .clamp(new_config.min_fps, new_config.max_fps);
        self.config = new_config;
    }

    /// 返回当前生效的平滑推荐码率（kbps）。
    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps.round() as u32
    }

    /// 返回当前生效的推荐帧率（fps）。
    pub fn current_fps(&self) -> u16 {
        self.current_fps
    }

    /// 返回当前是否处于静态桌面空闲冻结态（`IdleHold`）。
    pub fn is_in_idle_hold(&self) -> bool {
        self.in_idle_hold
    }

    /// 返回当前内部追踪的基线最小 RTT（毫秒）。
    pub fn baseline_rtt_ms(&self) -> Option<f32> {
        self.baseline_rtt_ms
    }

    /// 返回当前平滑估算的 RTT 抖动（毫秒）。
    pub fn smoothed_jitter_ms(&self) -> f32 {
        self.smoothed_jitter_ms
    }

    /// 返回当前平滑后的丢包率百分比。
    pub fn smoothed_loss_pct(&self) -> f32 {
        self.smoothed_loss_pct
    }

    /// 输入一条基础链路采样（默认假定窗口内存在活跃常规帧，向后兼容既有调用方）。
    pub fn observe(&mut self, sample: &AbrSample) -> AbrDecision {
        self.observe_internal(sample, None)
    }

    /// 输入携带微秒浮点 RTT、窗口发包与保活帧区分信息的完整采样，支持精确 `IdleHold` 与 BBRv3 唤醒预热。
    pub fn observe_with_activity(
        &mut self,
        sample: &AbrSample,
        activity: AbrLinkActivity,
    ) -> AbrDecision {
        self.observe_internal(sample, Some(activity))
    }

    fn observe_internal(
        &mut self,
        sample: &AbrSample,
        activity: Option<AbrLinkActivity>,
    ) -> AbrDecision {
        let path_changed =
            self.last_update_at.is_some() && sample.stats.path_kind != self.last_path;

        if let Some(last_at) = self.last_update_at
            && !path_changed
            && sample.sampled_at.saturating_duration_since(last_at)
                < self.config.min_update_interval
        {
            return AbrDecision {
                recommended_bitrate_kbps: self.current_bitrate_kbps(),
                recommended_fps: self.current_fps,
                congestion_level: self.prev_congestion,
                should_request_idr: false,
                reason: AbrAdjustmentReason::Throttled,
            };
        }

        let delta_dropped = sample
            .dropped_video_frames
            .saturating_sub(self.last_dropped_frames);
        self.last_dropped_frames = sample.dropped_video_frames;
        self.last_update_at = Some(sample.sampled_at);

        let prev_path = self.last_path;
        let path_upgraded =
            path_changed && path_tier(sample.stats.path_kind) > path_tier(prev_path);
        if path_changed {
            self.baseline_rtt_ms = None;
            self.smoothed_rtt_ms = None;
            self.last_raw_rtt_ms = None;
            self.smoothed_jitter_ms = 0.0;
            self.mild_streak = 0;
            self.healthy_streak = 0;
            self.cooldown_ticks = 0;
            self.bbr_warmup_ticks = 0;
            if path_upgraded {
                self.oscillation_streak = 0;
                self.last_congestion_at = None;
                self.last_congestion_bitrate_kbps = None;
            }
        }
        self.last_path = sample.stats.path_kind;

        let rtt_override = activity.and_then(|act| act.rtt_ms_f32);
        let (smoothed_queue_delay_ms, instant_queue_delay_ms) =
            self.update_rtt_jitter_and_loss(&sample.stats, rtt_override);

        let is_idle_window = activity.is_some_and(|act| {
            act.window_sent_packets == Some(0) || act.regular_video_frames_sent == 0
        });
        let delta_stream_resets = activity.map_or(0, |act| act.delta_stream_resets);

        let signals = CongestionSignals {
            smoothed_queue_delay_ms,
            instant_queue_delay_ms,
            instant_loss_pct: sample.stats.packet_loss_pct.clamp(0.0, 100.0),
            delta_dropped,
            delta_stream_resets,
            is_idle_window,
        };
        let congestion = self.classify_congestion(&signals);
        let effective_rtt_u32 = rtt_override
            .map(|ms| {
                if ms <= 0.0 {
                    0
                } else {
                    ms.ceil().max(1.0) as u32
                }
            })
            .unwrap_or(sample.stats.rtt_ms);
        let cap_kbps = self
            .config
            .effective_path_bitrate_cap(sample.stats.path_kind, effective_rtt_u32)
            as f32;
        let relay_emergency = matches!(
            sample.stats.path_kind,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) && effective_rtt_u32 >= 500;
        let floor_kbps = if relay_emergency {
            self.config
                .min_bitrate_kbps
                .min(RELAY_EMERGENCY_MIN_BITRATE_KBPS)
                .min(self.config.max_bitrate_kbps) as f32
        } else {
            self.config.min_bitrate_kbps as f32
        };

        let was_in_warmup = self.bbr_warmup_ticks > 0 && !is_idle_window;
        let (raw_target, reason, should_request_idr) =
            self.compute_target_bitrate(BitrateEvalCtx {
                congestion,
                signals: &signals,
                path_changed,
                path_upgraded,
                sampled_at: sample.sampled_at,
                cap_kbps,
                effective_rtt_u32,
            });

        let is_extreme = relay_emergency
            || signals.instant_loss_pct >= self.config.extreme_loss_pct
            || self.smoothed_loss_pct >= self.config.extreme_loss_pct;
        let bounded_target = if path_upgraded && congestion == CongestionLevel::Healthy {
            raw_target.clamp(floor_kbps, cap_kbps)
        } else {
            self.apply_smoothing_and_slew_limit(
                raw_target.clamp(floor_kbps, cap_kbps),
                congestion,
                path_changed,
                is_extreme,
                was_in_warmup,
            )
        };
        self.current_bitrate_kbps = bounded_target.clamp(floor_kbps, cap_kbps);
        self.prev_congestion = congestion;

        if reason != AbrAdjustmentReason::IdleHold {
            self.update_target_fps(
                congestion,
                sample.stats.path_kind,
                effective_rtt_u32,
                path_upgraded,
            );
        }

        AbrDecision {
            recommended_bitrate_kbps: self.current_bitrate_kbps(),
            recommended_fps: self.current_fps,
            congestion_level: congestion,
            should_request_idr,
            reason,
        }
    }

    fn update_rtt_jitter_and_loss(
        &mut self,
        stats: &PeerConnectionStats,
        rtt_override_ms: Option<f32>,
    ) -> (f32, f32) {
        let slow_alpha = self.config.ema_alpha.clamp(0.05, 0.95);
        let fast_alpha = self.config.fast_degrade_alpha.clamp(slow_alpha, 0.95);

        let raw_loss = stats.packet_loss_pct.clamp(0.0, 100.0);
        let loss_alpha = if raw_loss > self.smoothed_loss_pct {
            fast_alpha
        } else {
            slow_alpha
        };
        self.smoothed_loss_pct = if self.smoothed_rtt_ms.is_none() {
            raw_loss
        } else {
            self.smoothed_loss_pct * (1.0 - loss_alpha) + raw_loss * loss_alpha
        };

        let rtt = rtt_override_ms.unwrap_or(stats.rtt_ms as f32).max(0.0);
        if let Some(prev_raw) = self.last_raw_rtt_ms {
            let delta_rtt = (rtt - prev_raw).abs();
            let jitter_alpha = if delta_rtt > self.smoothed_jitter_ms {
                fast_alpha
            } else {
                slow_alpha
            };
            self.smoothed_jitter_ms =
                self.smoothed_jitter_ms * (1.0 - jitter_alpha) + delta_rtt * jitter_alpha;
        }
        self.last_raw_rtt_ms = Some(rtt);

        let smoothed_rtt = match self.smoothed_rtt_ms {
            Some(prev) => {
                let rtt_alpha = if rtt > prev { fast_alpha } else { slow_alpha };
                prev * (1.0 - rtt_alpha) + rtt * rtt_alpha
            }
            None => rtt,
        };
        self.smoothed_rtt_ms = Some(smoothed_rtt);

        let baseline = match self.baseline_rtt_ms {
            Some(prev) if rtt > 0.0 => {
                if rtt < prev {
                    rtt
                } else {
                    prev * 0.995 + rtt * 0.005
                }
            }
            Some(prev) => prev,
            None => rtt,
        };
        self.baseline_rtt_ms = Some(baseline);

        let smoothed_queue_delay = (smoothed_rtt - baseline).max(0.0);
        let instant_queue_delay = (rtt - baseline).max(0.0);
        (smoothed_queue_delay, instant_queue_delay)
    }
}
