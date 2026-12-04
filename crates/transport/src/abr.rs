//! AIMD / GCC-Lite 自适应码率（ABR）与拥塞反馈控制器。
//!
//! 基于 Iroh QUIC 连接实时统计（路径类型、RTT、丢包率、抖动）与视频队列丢帧反馈，
//! 采用非对称快降慢升滤波 + 拥塞冷却期，确保丢包突增/RTT 飙升/Relay 回落时首拍迅速止血，
//! 链路恢复后平滑回升绝不产生锯齿震荡。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::{StreamProfile, TransportPathKind};

/// Relay / Connecting 极端高延迟（>= 500ms）下的紧急保活码率下限（kbps），
/// 允许在慢速海外中继上突破常规 `min_bitrate_kbps`（如 2 Mbps）排空数秒级缓冲膨胀并避免饿死 QNT 打洞信令。
const RELAY_EMERGENCY_MIN_BITRATE_KBPS: u32 = 350;
/// Relay 极端高延迟下的紧急保活帧率下限（fps）。
const RELAY_EMERGENCY_MIN_FPS: u16 = 15;
/// 局域网直连（基线 RTT 通常 0~2ms）抗 Wi-Fi 信标微抖动保护门限，避免偶发 20~45ms 抖动触发降码率糊屏。
const LAN_MIN_MILD_QUEUE_DELAY_MS: f32 = 50.0;
const LAN_MIN_SEVERE_QUEUE_DELAY_MS: f32 = 100.0;
const LAN_MIN_INSTANT_SEVERE_QUEUE_DELAY_MS: f32 = 160.0;
/// 轻度拥塞连续确认拍数：单拍偶发毛刺仅暂缓拉升，连续 2 拍确认后再平缓下调，杜绝局域网一会糊一会清。
const MILD_CONFIRM_TICKS: u8 = 2;
/// 反复撞墙震荡判定窗口（15 秒）：若在相近码率附近再次触发拥塞则指数拉长稳态保持期。
const OSCILLATION_WINDOW: Duration = Duration::from_secs(15);
const MAX_OSCILLATION_STREAK: u8 = 3;
const OSCILLATION_RESET_HEALTHY_TICKS: u8 = 24;
const MAX_BACKOFF_COOLDOWN_TICKS: u8 = 24;

/// ABR 控制器调优参数，严格约束码率、帧率区间、非对称滤波系数与滞回节奏。
#[derive(Clone, Debug, PartialEq)]
pub struct AbrConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    pub min_fps: u16,
    pub max_fps: u16,
    pub lan_cap_bitrate_kbps: u32,
    pub wan_cap_bitrate_kbps: u32,
    pub relay_cap_bitrate_kbps: u32,
    pub mild_queue_delay_ms: f32,
    pub severe_queue_delay_ms: f32,
    pub instant_severe_queue_delay_ms: f32,
    pub mild_loss_pct: f32,
    pub severe_loss_pct: f32,
    pub instant_severe_loss_pct: f32,
    pub extreme_loss_pct: f32,
    pub jitter_hold_threshold_ms: f32,
    pub additive_increase_ratio: f32,
    pub mild_decrease_factor: f32,
    pub severe_decrease_factor: f32,
    pub extreme_decrease_factor: f32,
    pub max_step_change_ratio: f32,
    pub ema_alpha: f32,
    pub fast_degrade_alpha: f32,
    pub min_update_interval: Duration,
    pub fps_recovery_ticks: u8,
    pub recovery_hold_ticks: u8,
}

impl Default for AbrConfig {
    /// 返回适配 1080p/4K 实时远控的默认 ABR 配置（快降止血、慢升防震荡）。
    fn default() -> Self {
        Self {
            min_bitrate_kbps: 1_500,
            max_bitrate_kbps: 150_000,
            initial_bitrate_kbps: 12_000,
            min_fps: 30,
            max_fps: 120,
            lan_cap_bitrate_kbps: 150_000,
            wan_cap_bitrate_kbps: 50_000,
            relay_cap_bitrate_kbps: 4_000,
            mild_queue_delay_ms: 35.0,
            severe_queue_delay_ms: 80.0,
            instant_severe_queue_delay_ms: 120.0,
            mild_loss_pct: 2.0,
            severe_loss_pct: 5.0,
            instant_severe_loss_pct: 8.0,
            extreme_loss_pct: 10.0,
            jitter_hold_threshold_ms: 25.0,
            additive_increase_ratio: 0.08,
            mild_decrease_factor: 0.90,
            severe_decrease_factor: 0.70,
            extreme_decrease_factor: 0.55,
            max_step_change_ratio: 0.30,
            ema_alpha: 0.30,
            fast_degrade_alpha: 0.65,
            min_update_interval: Duration::from_millis(250),
            fps_recovery_ticks: 4,
            recovery_hold_ticks: 3,
        }
    }
}

impl AbrConfig {
    /// 根据领域层 `StreamProfile` 生成受其上下限严格钳位的 ABR 配置。
    pub fn from_profile(profile: &StreamProfile) -> Self {
        let mut config = Self::default();
        let min_kbps = profile.min_bitrate_kbps.max(256);
        let max_kbps = profile.max_bitrate_kbps.max(min_kbps);
        config.min_bitrate_kbps = min_kbps;
        config.max_bitrate_kbps = max_kbps;
        config.initial_bitrate_kbps = ((min_kbps + max_kbps) / 2).clamp(min_kbps, max_kbps);
        config.max_fps = profile.target_fps.clamp(15, 240);
        config.min_fps = config.max_fps.clamp(15, 30);
        config
    }

    /// 计算给定传输路径下允许的基础码率上限，避免 Relay 链路盲目探测导致队列膨胀。
    pub fn path_bitrate_cap(&self, path: TransportPathKind) -> u32 {
        let raw_cap = match path {
            TransportPathKind::DirectLan => self.lan_cap_bitrate_kbps,
            TransportPathKind::DirectWan => self.wan_cap_bitrate_kbps,
            TransportPathKind::Relay => self.relay_cap_bitrate_kbps,
            TransportPathKind::Connecting => self.relay_cap_bitrate_kbps.min(2_500),
        };
        raw_cap.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps)
    }

    /// 结合传输路径与绝对 RTT 计算有效码率上限：解决 Relay 稳态高 RTT 时 `queue_delay == 0` 盲目拉高码率，
    /// 以及海外慢速中继 RTT >= 500ms/1000ms 时被 `min_bitrate_kbps = 2000` 锁死引发数秒缓冲膨胀的问题。
    pub fn effective_path_bitrate_cap(&self, path: TransportPathKind, rtt_ms: u32) -> u32 {
        let base = self.path_bitrate_cap(path);
        let emergency_floor = self
            .min_bitrate_kbps
            .min(RELAY_EMERGENCY_MIN_BITRATE_KBPS)
            .min(self.max_bitrate_kbps);
        match path {
            TransportPathKind::Relay => {
                if rtt_ms >= 1_000 {
                    base.min(500).clamp(emergency_floor, self.max_bitrate_kbps)
                } else if rtt_ms >= 500 {
                    base.min(1_000)
                        .clamp(emergency_floor, self.max_bitrate_kbps)
                } else if rtt_ms >= 250 {
                    base.min(2_000)
                        .clamp(self.min_bitrate_kbps, self.max_bitrate_kbps)
                } else if rtt_ms >= 150 {
                    base.min(3_000)
                        .clamp(self.min_bitrate_kbps, self.max_bitrate_kbps)
                } else {
                    base.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps)
                }
            }
            TransportPathKind::Connecting => {
                if rtt_ms >= 1_000 {
                    base.min(500).clamp(emergency_floor, self.max_bitrate_kbps)
                } else if rtt_ms >= 500 {
                    base.min(1_000)
                        .clamp(emergency_floor, self.max_bitrate_kbps)
                } else if rtt_ms >= 250 {
                    base.min(2_000)
                        .clamp(self.min_bitrate_kbps, self.max_bitrate_kbps)
                } else {
                    base.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps)
                }
            }
            TransportPathKind::DirectWan => {
                let rtt_adjusted = if rtt_ms >= 250 { base.min(8_000) } else { base };
                rtt_adjusted.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps)
            }
            TransportPathKind::DirectLan => {
                base.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps)
            }
        }
    }
}

/// 根据画质档位、初始连接路径与实时 RTT 计算宿主首帧编码初始码率（kbps）。
///
/// 在 Relay / Connecting 路径下主动收敛初始码率至 `2_500–3_000 kbps` 区间（高 RTT 进一步收窄至 `2_000 kbps`）
/// 并严格受 `profile` 上下限钳位，防止跨网首帧 IDR 过大撑爆中继缓冲区。
pub fn initial_bitrate_for_path(
    profile: &StreamProfile,
    path: TransportPathKind,
    rtt_ms: u32,
) -> u32 {
    let config = AbrConfig::from_profile(profile);
    let cap = config.effective_path_bitrate_cap(path, rtt_ms);
    let preferred = match path {
        TransportPathKind::Relay => {
            if rtt_ms >= 150 {
                2_500
            } else {
                3_000
            }
        }
        TransportPathKind::Connecting => 2_500,
        TransportPathKind::DirectLan | TransportPathKind::DirectWan => config.initial_bitrate_kbps,
    };
    let floor = if matches!(
        path,
        TransportPathKind::Relay | TransportPathKind::Connecting
    ) && rtt_ms >= 500
    {
        config
            .min_bitrate_kbps
            .min(RELAY_EMERGENCY_MIN_BITRATE_KBPS)
            .min(config.max_bitrate_kbps)
    } else {
        config.min_bitrate_kbps
    };
    preferred.min(cap).clamp(floor, config.max_bitrate_kbps)
}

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
    Steady,
}

/// 喂给 ABR 控制器的单次实时网络与队列观测样本。
#[derive(Clone, Debug, PartialEq)]
pub struct AbrSample {
    pub stats: PeerConnectionStats,
    pub dropped_video_frames: u64,
    pub sampled_at: Instant,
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

struct CongestionSignals {
    smoothed_queue_delay_ms: f32,
    instant_queue_delay_ms: f32,
    instant_loss_pct: f32,
    delta_dropped: u64,
}

/// 基于延迟梯度（GCC-Lite）、抖动感知、抗微毛刺确认与指数震荡退避的自适应码率控制器。
#[derive(Clone, Debug)]
pub struct AbrController {
    config: AbrConfig,
    current_bitrate_kbps: f32,
    current_fps: u16,
    last_path: TransportPathKind,
    baseline_rtt_ms: Option<f32>,
    smoothed_rtt_ms: Option<f32>,
    last_raw_rtt_ms: Option<f32>,
    smoothed_jitter_ms: f32,
    smoothed_loss_pct: f32,
    last_dropped_frames: u64,
    prev_congestion: CongestionLevel,
    mild_streak: u8,
    healthy_streak: u8,
    cooldown_ticks: u8,
    oscillation_streak: u8,
    last_congestion_at: Option<Instant>,
    last_congestion_bitrate_kbps: Option<f32>,
    last_update_at: Option<Instant>,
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
    ///
    /// 当链路当前健康且用户主动上调了画质/帧率上限（例如从高清 8M 切到原画 50M / 144 帧）时，
    /// 直接将当前码率/帧率跃迁至新档位的安全初始值（受当前路径上限钳制），避免用户点击后等待数秒慢爬。
    pub fn reconfigure_from_profile(&mut self, profile: &StreamProfile) {
        let new_config = AbrConfig::from_profile(profile);
        let max_increased = new_config.max_bitrate_kbps > self.config.max_bitrate_kbps;
        let fps_increased = new_config.max_fps > self.config.max_fps;
        let last_rtt_ms = self.last_raw_rtt_ms.unwrap_or(0.0).max(0.0) as u32;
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

    /// 返回当前内部追踪的基线最小 RTT（毫秒）。
    pub fn baseline_rtt_ms(&self) -> Option<f32> {
        self.baseline_rtt_ms
    }

    /// 返回当前平滑估算的 RTT 抖动（毫秒），供诊断高抖动抑制逻辑。
    pub fn smoothed_jitter_ms(&self) -> f32 {
        self.smoothed_jitter_ms
    }

    /// 返回当前平滑后的丢包率百分比。
    pub fn smoothed_loss_pct(&self) -> f32 {
        self.smoothed_loss_pct
    }

    /// 输入一条新的链路采样，执行 GCC-Lite 排队延迟/抖动评估与非对称 AIMD 平滑调速。
    pub fn observe(&mut self, sample: &AbrSample) -> AbrDecision {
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
                congestion_level: self.classify_congestion(&CongestionSignals {
                    smoothed_queue_delay_ms: 0.0,
                    instant_queue_delay_ms: 0.0,
                    instant_loss_pct: 0.0,
                    delta_dropped: 0,
                }),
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
            // 路径切换时重置 RTT/抖动基线与震荡记忆，避免旧路径固有传播时延或历史震荡污染新路径。
            self.baseline_rtt_ms = None;
            self.smoothed_rtt_ms = None;
            self.last_raw_rtt_ms = None;
            self.smoothed_jitter_ms = 0.0;
            self.mild_streak = 0;
            self.healthy_streak = 0;
            self.cooldown_ticks = 0;
            if path_upgraded {
                self.oscillation_streak = 0;
                self.last_congestion_at = None;
                self.last_congestion_bitrate_kbps = None;
            }
        }
        self.last_path = sample.stats.path_kind;

        let (smoothed_queue_delay_ms, instant_queue_delay_ms) =
            self.update_rtt_jitter_and_loss(&sample.stats);
        let signals = CongestionSignals {
            smoothed_queue_delay_ms,
            instant_queue_delay_ms,
            instant_loss_pct: sample.stats.packet_loss_pct.clamp(0.0, 100.0),
            delta_dropped,
        };
        let congestion = self.classify_congestion(&signals);
        let cap_kbps = self
            .config
            .effective_path_bitrate_cap(sample.stats.path_kind, sample.stats.rtt_ms)
            as f32;
        let relay_emergency = matches!(
            sample.stats.path_kind,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) && sample.stats.rtt_ms >= 500;
        let floor_kbps = if relay_emergency {
            self.config
                .min_bitrate_kbps
                .min(RELAY_EMERGENCY_MIN_BITRATE_KBPS)
                .min(self.config.max_bitrate_kbps) as f32
        } else {
            self.config.min_bitrate_kbps as f32
        };

        let (raw_target, reason, should_request_idr) = self.compute_target_bitrate(
            congestion,
            &signals,
            path_changed,
            path_upgraded,
            sample.sampled_at,
            cap_kbps,
        );

        let is_extreme = relay_emergency
            || signals.instant_loss_pct >= self.config.extreme_loss_pct
            || self.smoothed_loss_pct >= self.config.extreme_loss_pct;
        let bounded_target = if path_upgraded && congestion == CongestionLevel::Healthy {
            // 从 Connecting/Relay 升级到直连 LAN/WAN 时直接跃迁至目标清晰码率，避免在 2.5 Mbps 糊屏慢爬数秒。
            raw_target.clamp(floor_kbps, cap_kbps)
        } else {
            self.apply_smoothing_and_slew_limit(
                raw_target.clamp(floor_kbps, cap_kbps),
                congestion,
                path_changed,
                is_extreme,
            )
        };
        self.current_bitrate_kbps = bounded_target.clamp(floor_kbps, cap_kbps);
        self.prev_congestion = congestion;

        self.update_target_fps(
            congestion,
            sample.stats.path_kind,
            sample.stats.rtt_ms,
            path_upgraded,
        );

        AbrDecision {
            recommended_bitrate_kbps: self.current_bitrate_kbps(),
            recommended_fps: self.current_fps,
            congestion_level: congestion,
            should_request_idr,
            reason,
        }
    }

    /// 采用非对称 EMA 更新 RTT、相邻采样抖动与丢包率：恶化时快响应，恢复时慢收敛。
    fn update_rtt_jitter_and_loss(&mut self, stats: &PeerConnectionStats) -> (f32, f32) {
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

        let rtt = stats.rtt_ms as f32;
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

    /// 结合平滑与瞬时突发丢包、路径自适应排队延迟梯度及真实拥塞丢帧数判定当前拥塞等级。
    ///
    /// 在 `DirectLan` 下自动放宽排队延迟门槛（50ms/100ms/160ms），避免 0~2ms 低基线局域网因 Wi-Fi 信标或网卡聚合
    /// 偶发 25~45ms RTT 毛刺而误判拥塞并拉糊画质。
    fn classify_congestion(&self, signals: &CongestionSignals) -> CongestionLevel {
        let is_lan = self.last_path == TransportPathKind::DirectLan;
        let mild_qd = if is_lan {
            self.config
                .mild_queue_delay_ms
                .max(LAN_MIN_MILD_QUEUE_DELAY_MS)
        } else {
            self.config.mild_queue_delay_ms
        };
        let severe_qd = if is_lan {
            self.config
                .severe_queue_delay_ms
                .max(LAN_MIN_SEVERE_QUEUE_DELAY_MS)
        } else {
            self.config.severe_queue_delay_ms
        };
        let instant_severe_qd = if is_lan {
            self.config
                .instant_severe_queue_delay_ms
                .max(LAN_MIN_INSTANT_SEVERE_QUEUE_DELAY_MS)
        } else {
            self.config.instant_severe_queue_delay_ms
        };

        let raw_clean = signals.instant_loss_pct < self.config.mild_loss_pct
            && signals.instant_queue_delay_ms < mild_qd
            && signals.delta_dropped == 0;

        if signals.instant_loss_pct >= self.config.instant_severe_loss_pct
            || signals.instant_queue_delay_ms >= instant_severe_qd
            || signals.delta_dropped >= 3
            || (!raw_clean
                && (self.smoothed_loss_pct >= self.config.severe_loss_pct
                    || signals.smoothed_queue_delay_ms >= severe_qd))
        {
            CongestionLevel::Severe
        } else if self.smoothed_loss_pct >= self.config.mild_loss_pct
            || signals.smoothed_queue_delay_ms >= mild_qd
            || signals.delta_dropped >= 1
        {
            CongestionLevel::Mild
        } else {
            CongestionLevel::Healthy
        }
    }

    /// 记录一次拥塞降速事件并计算指数退避后的稳态冷却拍数，避免在同一带宽上限反复撞墙震荡。
    ///
    /// 仅在“从健康态新进入拥塞（`was_healthy`）”时累计 `oscillation_streak`，同一轮持续拥塞内的连续采样
    /// 只刷新当前档位冷却而不重复叠加指数退避，确保单次拥塞结束后按预期平滑恢复。
    fn record_congestion_backoff(&mut self, sampled_at: Instant, base_ticks: u8) {
        let entering_new_episode = self.prev_congestion == CongestionLevel::Healthy;
        if entering_new_episode {
            let repeated_near_ceiling = self.last_congestion_at.is_some_and(|prev_at| {
                sampled_at.saturating_duration_since(prev_at) <= OSCILLATION_WINDOW
            }) && self
                .last_congestion_bitrate_kbps
                .is_some_and(|prev_kbps| self.current_bitrate_kbps <= prev_kbps * 1.35);

            if repeated_near_ceiling {
                self.oscillation_streak = self
                    .oscillation_streak
                    .saturating_add(1)
                    .min(MAX_OSCILLATION_STREAK);
            } else {
                self.oscillation_streak = 0;
            }
            self.last_congestion_bitrate_kbps = Some(self.current_bitrate_kbps);
        }
        self.last_congestion_at = Some(sampled_at);

        let multiplier = 1u16 << u16::from(self.oscillation_streak);
        let scaled = u16::from(base_ticks.max(1))
            .saturating_mul(multiplier)
            .min(u16::from(MAX_BACKOFF_COOLDOWN_TICKS)) as u8;
        self.cooldown_ticks = self.cooldown_ticks.max(scaled);
    }

    /// 按非对称 AIMD、轻度拥塞二次确认、路径升级即时跃迁与指数冷却门禁计算本次目标码率。
    fn compute_target_bitrate(
        &mut self,
        congestion: CongestionLevel,
        signals: &CongestionSignals,
        path_changed: bool,
        path_upgraded: bool,
        sampled_at: Instant,
        cap_kbps: f32,
    ) -> (f32, AbrAdjustmentReason, bool) {
        match congestion {
            CongestionLevel::Severe => {
                self.healthy_streak = 0;
                self.mild_streak = 0;
                self.record_congestion_backoff(sampled_at, self.config.recovery_hold_ticks);
                let reason = if signals.delta_dropped >= 3 {
                    AbrAdjustmentReason::QueueBackpressure
                } else {
                    AbrAdjustmentReason::SevereCongestion
                };
                let is_extreme = signals.instant_loss_pct >= self.config.extreme_loss_pct
                    || self.smoothed_loss_pct >= self.config.extreme_loss_pct;
                let factor = if is_extreme {
                    self.config.extreme_decrease_factor
                } else {
                    self.config.severe_decrease_factor
                };
                let target = self.current_bitrate_kbps * factor;
                // 仅在首次进入严重拥塞或发生真实连续丢帧断链时建议 IDR，避免持续拥塞期间每 250ms 狂发大 I 帧雪上加霜。
                let should_request_idr =
                    self.prev_congestion != CongestionLevel::Severe || signals.delta_dropped >= 3;
                (target, reason, should_request_idr)
            }
            CongestionLevel::Mild => {
                self.healthy_streak = 0;
                let mild_qd = if self.last_path == TransportPathKind::DirectLan {
                    self.config
                        .mild_queue_delay_ms
                        .max(LAN_MIN_MILD_QUEUE_DELAY_MS)
                } else {
                    self.config.mild_queue_delay_ms
                };
                let ema_recovery_tail = signals.instant_loss_pct < self.config.mild_loss_pct
                    && signals.instant_queue_delay_ms < mild_qd
                    && signals.delta_dropped == 0;
                if ema_recovery_tail {
                    // 瞬时采样已经恢复干净、仅剩历史 EMA 衰减尾迹：稳住当前码率不再追加砍刀。
                    self.mild_streak = 0;
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        AbrAdjustmentReason::Steady,
                        false,
                    );
                }
                self.mild_streak = self.mild_streak.saturating_add(1);
                let reason = if signals.delta_dropped >= 1 {
                    AbrAdjustmentReason::QueueBackpressure
                } else {
                    AbrAdjustmentReason::MildCongestion
                };
                // 单拍轻度抖动/单帧偶发毛刺先稳住码率不拉升也不急降，连续 2 拍确认后再平缓下调。
                if self.mild_streak < MILD_CONFIRM_TICKS {
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        AbrAdjustmentReason::Steady,
                        false,
                    );
                }
                self.record_congestion_backoff(sampled_at, self.config.recovery_hold_ticks.min(2));
                let target = self.current_bitrate_kbps * self.config.mild_decrease_factor;
                (target, reason, false)
            }
            CongestionLevel::Healthy => {
                self.mild_streak = 0;
                if path_changed {
                    self.healthy_streak = 1;
                    let target = if path_upgraded {
                        // 即使建链初期处于 Connecting/Relay 时宿主将 `initial_bitrate_kbps` 压低至 2.5 Mbps，
                        // 升级至直连 LAN/WAN 时仍必须按档位上下限中点立即跃迁至清晰码率，彻底杜绝局域网慢爬糊屏。
                        let profile_midpoint = self
                            .config
                            .min_bitrate_kbps
                            .saturating_add(self.config.max_bitrate_kbps)
                            / 2;
                        let healthy_baseline = self
                            .config
                            .initial_bitrate_kbps
                            .max(profile_midpoint)
                            .clamp(self.config.min_bitrate_kbps, self.config.max_bitrate_kbps)
                            as f32;
                        let boost_target = match self.last_path {
                            TransportPathKind::DirectLan => healthy_baseline.min(cap_kbps),
                            TransportPathKind::DirectWan => healthy_baseline
                                .min(16_000.0)
                                .max(self.config.min_bitrate_kbps as f32)
                                .min(cap_kbps),
                            _ => self.current_bitrate_kbps.min(cap_kbps),
                        };
                        self.current_bitrate_kbps.max(boost_target).min(cap_kbps)
                    } else {
                        self.current_bitrate_kbps.min(cap_kbps)
                    };
                    return (target, AbrAdjustmentReason::PathChanged, true);
                }
                if self.cooldown_ticks > 0 {
                    self.cooldown_ticks -= 1;
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        AbrAdjustmentReason::Steady,
                        false,
                    );
                }
                if self.smoothed_jitter_ms >= self.config.jitter_hold_threshold_ms {
                    // 高抖动期间暂缓拉升码率，防止在链路波动中引发锯齿震荡。
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        AbrAdjustmentReason::Steady,
                        false,
                    );
                }
                self.healthy_streak = self.healthy_streak.saturating_add(1);
                if self.healthy_streak >= OSCILLATION_RESET_HEALTHY_TICKS {
                    self.oscillation_streak = 0;
                }
                if self.current_bitrate_kbps >= cap_kbps - 1.0 {
                    return (cap_kbps, AbrAdjustmentReason::Steady, false);
                }
                let additive_step =
                    (self.current_bitrate_kbps * self.config.additive_increase_ratio).max(500.0);
                let target = (self.current_bitrate_kbps + additive_step).min(cap_kbps);
                (target, AbrAdjustmentReason::AdditiveRecovery, false)
            }
        }
    }

    /// 对目标码率施加单步最大变化比例限制：极端丢包允许更快止血，健康回升严格限速。
    fn apply_smoothing_and_slew_limit(
        &self,
        target: f32,
        congestion: CongestionLevel,
        path_changed: bool,
        is_extreme: bool,
    ) -> f32 {
        let current = self.current_bitrate_kbps;
        if current <= 0.0 {
            return target;
        }
        let max_ratio = if is_extreme {
            self.config.max_step_change_ratio.max(0.45)
        } else if matches!(congestion, CongestionLevel::Severe) || path_changed {
            self.config.max_step_change_ratio.max(0.35)
        } else {
            self.config.max_step_change_ratio
        };
        let max_delta = (current * max_ratio).max(500.0);
        if target > current {
            (current + max_delta).min(target)
        } else {
            (current - max_delta).max(target)
        }
    }

    /// 带滞回门禁地调整目标帧率，并按路径类型与绝对 RTT 严格钳位 `path_max_fps`（极端慢中继允许降至 15–20 fps 保活）。
    ///
    /// 当从 Connecting/Relay 升级到直连 LAN/WAN 时，立即恢复基础流畅帧率（LAN 至少 60fps，WAN 至少 30fps），
    /// 避免离开中继后被锁在 15/30fps 缓慢爬升。
    fn update_target_fps(
        &mut self,
        congestion: CongestionLevel,
        path: TransportPathKind,
        rtt_ms: u32,
        path_upgraded: bool,
    ) {
        let effective_min_fps = if matches!(
            path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) && rtt_ms >= 500
        {
            self.config.min_fps.min(RELAY_EMERGENCY_MIN_FPS)
        } else {
            self.config.min_fps
        };

        let path_max_fps = match path {
            TransportPathKind::Relay | TransportPathKind::Connecting => {
                if rtt_ms >= 1_000 {
                    self.config.max_fps.min(15)
                } else if rtt_ms >= 500 {
                    self.config.max_fps.min(20)
                } else if rtt_ms >= 250 || self.config.relay_cap_bitrate_kbps < 8_000 {
                    // 常规中继（<= 4–6 Mbps）优先锁定 30fps：同等带宽下把单帧码率预算翻倍，
                    // 彻底避免 60fps 过度稀释单帧比特导致滚屏与文字频繁发糊及锯齿震荡。
                    self.config.max_fps.min(30)
                } else if rtt_ms >= 150 {
                    self.config.max_fps.min(45)
                } else {
                    self.config.max_fps.min(60)
                }
            }
            TransportPathKind::DirectLan | TransportPathKind::DirectWan => self.config.max_fps,
        }
        .max(effective_min_fps);

        match congestion {
            CongestionLevel::Severe => {
                self.current_fps = step_down_fps(self.current_fps, effective_min_fps);
            }
            CongestionLevel::Mild => {
                if self.mild_streak >= MILD_CONFIRM_TICKS && self.current_fps > 60 {
                    self.current_fps = step_down_fps(self.current_fps, effective_min_fps);
                }
            }
            CongestionLevel::Healthy => {
                if path_upgraded {
                    let boost_fps = match path {
                        TransportPathKind::DirectLan => path_max_fps.min(60),
                        TransportPathKind::DirectWan => path_max_fps.min(30),
                        _ => self.current_fps,
                    };
                    self.current_fps = self.current_fps.max(boost_fps);
                } else if self.current_fps < path_max_fps
                    && self.cooldown_ticks == 0
                    && self.smoothed_jitter_ms < self.config.jitter_hold_threshold_ms
                    && self.healthy_streak >= self.config.fps_recovery_ticks
                {
                    self.current_fps = step_up_fps(self.current_fps, path_max_fps);
                    self.healthy_streak = 0;
                }
            }
        }
        self.current_fps = self.current_fps.clamp(effective_min_fps, path_max_fps);
    }
}

/// 映射传输路径带宽等级，用于区分路径升级（如 Connecting/Relay -> DirectLan）与路径降级。
fn path_tier(path: TransportPathKind) -> u8 {
    match path {
        TransportPathKind::Connecting => 0,
        TransportPathKind::Relay => 1,
        TransportPathKind::DirectWan => 2,
        TransportPathKind::DirectLan => 3,
    }
}

/// 将帧率按标准刷新档位平滑下调一级，避免细碎帧率导致编码器频繁重建 GOP。
fn step_down_fps(current: u16, min_fps: u16) -> u16 {
    let next = if current > 120 {
        120
    } else if current > 90 {
        90
    } else if current > 60 {
        60
    } else if current > 45 {
        45
    } else {
        30
    };
    next.max(min_fps)
}

/// 将帧率按标准刷新档位平滑上调一级，确保恢复过程肉眼无突兀跳变。
fn step_up_fps(current: u16, max_fps: u16) -> u16 {
    let next = if current < 45 {
        45
    } else if current < 60 {
        60
    } else if current < 90 {
        90
    } else if current < 120 {
        120
    } else {
        max_fps
    };
    next.min(max_fps)
}
