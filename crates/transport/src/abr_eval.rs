//! `AbrController` 的拥塞等级分类、`IdleHold` 空闲冻结、QUIC BBRv3 唤醒预热、
//! 指数震荡退避与阶梯帧率评估内部实现模块。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::TransportPathKind;

use crate::{
    abr::{AbrAdjustmentReason, AbrController, BitrateEvalCtx, CongestionLevel, CongestionSignals},
    abr_config::{
        LAN_MIN_INSTANT_SEVERE_QUEUE_DELAY_MS, LAN_MIN_MILD_QUEUE_DELAY_MS,
        LAN_MIN_SEVERE_QUEUE_DELAY_MS, RELAY_EMERGENCY_MIN_FPS, step_down_fps, step_up_fps,
    },
};

const MILD_CONFIRM_TICKS: u8 = 2;
const OSCILLATION_WINDOW: Duration = Duration::from_secs(15);
const MAX_OSCILLATION_STREAK: u8 = 3;
const OSCILLATION_RESET_HEALTHY_TICKS: u8 = 24;
const MAX_BACKOFF_COOLDOWN_TICKS: u8 = 24;
/// 连续静止达到该拍数（约 1s）后视为 QUIC BBRv3 拥塞窗口发生空闲衰减，触发安全上限收敛与唤醒预热。
const BBR_IDLE_DECAY_TICKS: u8 = 4;
/// 从静止恢复运动后平滑预热 QUIC BBRv3 的窗口拍数。
const BBR_WARMUP_WINDOW_TICKS: u8 = 3;

impl AbrController {
    /// 结合平滑与瞬时突发丢包、路径自适应排队延迟梯度及真实拥塞丢帧/流重置判定当前拥塞等级。
    pub(crate) fn classify_congestion(&self, signals: &CongestionSignals) -> CongestionLevel {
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

        let any_drop_or_reset = signals.delta_dropped >= 1 || signals.delta_stream_resets >= 1;
        let raw_clean = signals.instant_loss_pct < self.config.mild_loss_pct
            && signals.instant_queue_delay_ms < mild_qd
            && !any_drop_or_reset;

        if signals.instant_loss_pct >= self.config.instant_severe_loss_pct
            || signals.instant_queue_delay_ms >= instant_severe_qd
            || signals.delta_dropped >= 3
            || signals.delta_stream_resets >= 2
            || (!raw_clean
                && (self.smoothed_loss_pct >= self.config.severe_loss_pct
                    || signals.smoothed_queue_delay_ms >= severe_qd))
        {
            CongestionLevel::Severe
        } else if self.smoothed_loss_pct >= self.config.mild_loss_pct
            || signals.smoothed_queue_delay_ms >= mild_qd
            || any_drop_or_reset
        {
            CongestionLevel::Mild
        } else {
            CongestionLevel::Healthy
        }
    }

    /// 记录拥塞退避并计算指数冷却拍数，避免在同一带宽上限附近反复撞墙。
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

    /// 按非对称 AIMD、`IdleHold` 静帧冻结、BBRv3 唤醒预热与单次流丢弃即刻 IDR 规则计算目标码率。
    pub(crate) fn compute_target_bitrate(
        &mut self,
        ctx: BitrateEvalCtx<'_>,
    ) -> (f32, AbrAdjustmentReason, bool) {
        let BitrateEvalCtx {
            congestion,
            signals,
            path_changed,
            path_upgraded,
            sampled_at,
            cap_kbps,
            effective_rtt_u32,
        } = ctx;
        let gop_broken = signals.delta_dropped >= 1 || signals.delta_stream_resets >= 1;

        match congestion {
            CongestionLevel::Severe => {
                self.in_idle_hold = false;
                self.idle_hold_ticks = 0;
                self.bbr_warmup_ticks = 0;
                self.healthy_streak = 0;
                self.mild_streak = 0;
                self.record_congestion_backoff(sampled_at, self.config.recovery_hold_ticks);
                let reason = if signals.delta_dropped >= 3 || signals.delta_stream_resets >= 2 {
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
                let should_request_idr =
                    self.prev_congestion != CongestionLevel::Severe || gop_broken;
                (target, reason, should_request_idr)
            }
            CongestionLevel::Mild => {
                self.in_idle_hold = false;
                self.idle_hold_ticks = 0;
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
                    && !gop_broken;
                if ema_recovery_tail {
                    self.mild_streak = 0;
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        AbrAdjustmentReason::Steady,
                        false,
                    );
                }
                self.mild_streak = self.mild_streak.saturating_add(1);
                let reason = if gop_broken {
                    AbrAdjustmentReason::QueueBackpressure
                } else {
                    AbrAdjustmentReason::MildCongestion
                };
                if self.mild_streak < MILD_CONFIRM_TICKS && signals.delta_stream_resets == 0 {
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        if gop_broken {
                            AbrAdjustmentReason::QueueBackpressure
                        } else {
                            AbrAdjustmentReason::Steady
                        },
                        gop_broken,
                    );
                }
                self.record_congestion_backoff(sampled_at, self.config.recovery_hold_ticks.min(2));
                let target = self.current_bitrate_kbps * self.config.mild_decrease_factor;
                (target, reason, gop_broken)
            }
            CongestionLevel::Healthy => {
                self.mild_streak = 0;
                if path_changed {
                    self.in_idle_hold = false;
                    self.idle_hold_ticks = 0;
                    self.healthy_streak = 1;
                    let target = if path_upgraded {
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

                if signals.is_idle_window {
                    self.in_idle_hold = true;
                    self.idle_hold_ticks = self.idle_hold_ticks.saturating_add(1);
                    let hold_target = if self.idle_hold_ticks >= BBR_IDLE_DECAY_TICKS {
                        self.bbr_warmup_ticks = BBR_WARMUP_WINDOW_TICKS;
                        let safe_cap = self
                            .config
                            .idle_wakeup_safe_cap(self.last_path, effective_rtt_u32);
                        self.current_bitrate_kbps.min(safe_cap).min(cap_kbps)
                    } else {
                        self.current_bitrate_kbps.min(cap_kbps)
                    };
                    return (hold_target, AbrAdjustmentReason::IdleHold, false);
                }

                if self.in_idle_hold {
                    self.in_idle_hold = false;
                    if self.idle_hold_ticks >= 2 {
                        self.bbr_warmup_ticks = self.bbr_warmup_ticks.max(BBR_WARMUP_WINDOW_TICKS);
                    }
                    self.idle_hold_ticks = 0;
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
                    self.bbr_warmup_ticks = self.bbr_warmup_ticks.saturating_sub(1);
                    return (cap_kbps, AbrAdjustmentReason::Steady, false);
                }

                let ratio = if self.bbr_warmup_ticks > 0 {
                    self.bbr_warmup_ticks -= 1;
                    (self.config.additive_increase_ratio * 0.5).max(0.02)
                } else {
                    self.config.additive_increase_ratio
                };
                let min_step = if self.bbr_warmup_ticks > 0 {
                    250.0
                } else {
                    500.0
                };
                let additive_step = (self.current_bitrate_kbps * ratio).max(min_step);
                let target = (self.current_bitrate_kbps + additive_step).min(cap_kbps);
                (target, AbrAdjustmentReason::AdditiveRecovery, false)
            }
        }
    }

    /// 对目标码率施加单步最大变化比例限制：极端丢包允许快降止血，BBRv3 唤醒预热期限制突升斜率。
    pub(crate) fn apply_smoothing_and_slew_limit(
        &self,
        target: f32,
        congestion: CongestionLevel,
        path_changed: bool,
        is_extreme: bool,
        in_bbr_warmup: bool,
    ) -> f32 {
        let current = self.current_bitrate_kbps;
        if current <= 0.0 {
            return target;
        }
        let max_ratio = if is_extreme {
            self.config.max_step_change_ratio.max(0.45)
        } else if matches!(congestion, CongestionLevel::Severe) || path_changed {
            self.config.max_step_change_ratio.max(0.35)
        } else if in_bbr_warmup && target > current {
            self.config.max_step_change_ratio.min(0.15)
        } else {
            self.config.max_step_change_ratio
        };
        let min_delta = if in_bbr_warmup && target > current {
            250.0
        } else {
            500.0
        };
        let max_delta = (current * max_ratio).max(min_delta);
        if target > current {
            (current + max_delta).min(target)
        } else {
            (current - max_delta).max(target)
        }
    }

    /// 带滞回门禁地调整目标帧率，并按路径类型与绝对 RTT 严格钳位 `path_max_fps`。
    pub(crate) fn update_target_fps(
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
                    && self.bbr_warmup_ticks == 0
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
