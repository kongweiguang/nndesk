//! Plane 2 视频发送侧 GoP 参考链断裂拦截、150ms 节流合并 + 500ms 空队列催促 IDR 状态机
//! 与受控单帧时效写入守卫。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_domain::TransportPathKind;

use crate::{
    abr_config::AbrConfig,
    stats::duration_to_ceil_millis_u32,
};

/// 发送侧断链触发 `on_idr_needed` 回调的最小节流合并窗口（150ms），防止突发连丢时毫秒级风暴刷爆编码器。
pub const IDR_CALLBACK_THROTTLE: Duration = Duration::from_millis(150);

/// `skip_deltas_until_idr` 持续等待关键帧超时自动催促间隔（500ms），防止单次请求被重建/忙状态吞没后死锁。
pub const IDR_STALL_REMINDER_INTERVAL: Duration = Duration::from_millis(500);

/// 无耦合 IDR 请求回调签名（保持 `nndesk-transport` 与 `nndesk-media` 严格零横向依赖）。
pub type IdrNeededCallback = Arc<dyn Fn() + Send + Sync>;

/// Relay / Connecting 路径队列目标滞留时长（80ms）：按耦合单槽速率换算在途字节预算，
/// 替代旧固定 192~384 KiB 字节水位，避免慢速中继出现数秒级 bufferbloat。
pub const RELAY_QUEUE_TARGET: Duration = Duration::from_millis(80);
const RELAY_DELTA_DEADLINE_MIN: Duration = Duration::from_millis(120);
const RELAY_DELTA_DEADLINE_MAX: Duration = Duration::from_millis(250);

/// 计算 Relay / Connecting 增量 P 帧最晚投递预算：`clamp(2 * queue_target, 120ms, 250ms)` = 160ms。
pub fn relay_delta_deadline() -> Duration {
    RELAY_QUEUE_TARGET
        .saturating_mul(2)
        .clamp(RELAY_DELTA_DEADLINE_MIN, RELAY_DELTA_DEADLINE_MAX)
}

/// 按链路字节速率计算出的视频发送耦合策略快照：
/// `slot_bps` 同时用于 GoP 流排空估算与增量预算等待，`budget_bytes` 为 80ms 队列目标对应的在途字节上限。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoLinkPacing {
    pub slot_bps: u64,
    pub budget_bytes: u64,
}

/// 计算 Relay / Connecting 统一速率耦合策略（字节/秒），不设 64 KiB/s 无条件速率地板。
///
/// 设计原因：旧实现按固定 RTT 档位返回固定字节预算与 64 KiB/s 排空地板，在 350~500 kbps 慢速中继上
/// 会把真实速率高估数倍导致预算等待失效、P 帧滞留 1~2.5 秒。这里统一按 `min(目标码率, cwnd/srtt)`
/// 计算聚合链路速率，再按活跃屏幕数一次均分得到单槽速率，并据此派生 80ms 字节预算。
pub fn compute_relay_link_pacing(
    path: TransportPathKind,
    rtt: Duration,
    cwnd_bytes: Option<u64>,
    active_display_slots: usize,
    configured_target_kbps: u32,
) -> VideoLinkPacing {
    let rtt_ms = duration_to_ceil_millis_u32(rtt);
    let default_config = AbrConfig::default();
    let target_kbps = if configured_target_kbps > 0 {
        configured_target_kbps
    } else {
        default_config
            .effective_path_bitrate_cap(path, rtt_ms)
            .max(1)
    };
    let target_bps = u64::from(target_kbps).saturating_mul(1_000) / 8;
    let cwnd_bps = cwnd_bytes
        .filter(|cwnd| *cwnd > 0 && !rtt.is_zero())
        .map(|cwnd| {
            let srtt_secs = rtt.as_secs_f64().max(0.000_5);
            ((cwnd as f64) / srtt_secs).max(1.0) as u64
        });
    let link_bps = match (target_bps > 0, cwnd_bps) {
        (true, Some(cwnd_bps)) => target_bps.min(cwnd_bps),
        (true, None) => target_bps,
        (false, Some(cwnd_bps)) => cwnd_bps,
        (false, None) => {
            let (floor_kbps, _) = default_config.effective_path_bitrate_bounds(path, rtt_ms);
            u64::from(floor_kbps.max(1)).saturating_mul(1_000) / 8
        }
    };
    let slots = u64::try_from(active_display_slots.max(1)).unwrap_or(u64::MAX);
    let slot_bps = (link_bps / slots).max(1);
    // ceil(slot_bps * 80ms) = ceil(slot_bps * 80 / 1000)
    let budget_bytes = slot_bps.saturating_mul(80).saturating_add(999) / 1_000;
    VideoLinkPacing {
        slot_bps,
        budget_bytes: budget_bytes.max(1),
    }
}

pub(crate) const BACKPRESSURE_POLL_STEP: Duration = Duration::from_millis(5);

/// 单帧增量 P 帧准入裁决：允许写入、按字节超额等待，或超预算/超时丢弃并触发 GoP 恢复。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeltaAdmission {
    Admit,
    Wait(Duration),
    Drop,
}

/// 按“D == 0 优先 Drop”、常规帧 `U + F <= B` 与超大单帧 `U == 0 && F * 1e9 <= Rb * D_ns` 执行精确 Relay 准入。
///
/// 设计原因（对应冻结架构第 3 节第 6 项）：
/// - 必须先判 `remaining_deadline == 0 => Drop`，修复过期小帧在 `U + F <= B` 分支被误放行的缺陷；
/// - 常规帧 `F <= B` 仍使用保守常规速率 `R_0` 计算等待并受 `D` 封顶（调用方等待后须重采样）；
/// - 超大单帧 `F > B` 仅在 `U == 0` 且校验后的突发交付速率 `R_b` 足以在 `D` 内排空时放行，
///   全过程使用 `u128` 宽整数运算防止大字节数或长截止时间溢出，准入后调用方须将完整 `F` 计入 `U`。
pub fn evaluate_delta_admission_with_rb(
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    budget_bytes: u64,
    r0_bps: u64,
    rb_bps: u64,
    remaining_deadline: Duration,
) -> DeltaAdmission {
    if remaining_deadline.is_zero() {
        return DeltaAdmission::Drop;
    }
    let r0 = r0_bps.max(1);
    let rb = rb_bps.max(1);
    if frame_bytes <= budget_bytes {
        let total = estimated_unsent_bytes.saturating_add(frame_bytes);
        if total <= budget_bytes {
            return DeltaAdmission::Admit;
        }
        let excess_bytes = total.saturating_sub(budget_bytes);
        let wait_nanos = (excess_bytes as u128)
            .saturating_mul(1_000_000_000)
            .div_ceil(r0 as u128)
            .max(1);
        let wait =
            Duration::from_nanos(wait_nanos.min(u64::MAX as u128) as u64).min(remaining_deadline);
        return if wait.is_zero() {
            DeltaAdmission::Drop
        } else {
            DeltaAdmission::Wait(wait)
        };
    }
    let frame_nanos = (frame_bytes as u128).saturating_mul(1_000_000_000);
    let available_nanos = remaining_deadline.as_nanos().saturating_mul(rb as u128);
    if estimated_unsent_bytes == 0 && frame_nanos <= available_nanos {
        DeltaAdmission::Admit
    } else {
        DeltaAdmission::Drop
    }
}

/// 兼容单速率调用入口：缺省 `R_b = R_0`，直接委托 `evaluate_delta_admission_with_rb`。
pub fn evaluate_delta_admission(
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    budget_bytes: u64,
    slot_bps: u64,
    remaining_deadline: Duration,
) -> DeltaAdmission {
    evaluate_delta_admission_with_rb(
        estimated_unsent_bytes,
        frame_bytes,
        budget_bytes,
        slot_bps,
        slot_bps,
        remaining_deadline,
    )
}

/// 预算等待期间重新采样到的同源速率耦合策略与路径代次变化信号。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GopPacingSample {
    pub slot_bps: u64,
    pub budget_bytes: u64,
    pub route_changed: bool,
    /// 仅 Relay / Connecting 启用严格帧包含准入与超大单帧截止时间例外；Direct 保持既有宽松语义。
    pub strict_relay_pacing: bool,
}

/// 单步预算准入裁决：生产发送等待循环与确定性测试共用同一状态转换。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GopBudgetStep {
    /// 允许写入当前帧。
    Ready,
    /// 保持等待并按给定上限休眠后重评估。
    Wait(Duration),
    /// 丢弃当前帧并触发干净 GoP 恢复（或路径换代重置）。
    Drop,
}

/// 携带独立校验突发速率 `rb_bps` 的单步预算准入裁决。
pub fn evaluate_gop_budget_step_with_rb(
    sample: &GopPacingSample,
    rb_bps: u64,
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    remaining_deadline: Duration,
) -> GopBudgetStep {
    if sample.route_changed {
        return GopBudgetStep::Drop;
    }
    if sample.strict_relay_pacing {
        return match evaluate_delta_admission_with_rb(
            estimated_unsent_bytes,
            frame_bytes,
            sample.budget_bytes,
            sample.slot_bps,
            rb_bps,
            remaining_deadline,
        ) {
            DeltaAdmission::Admit => GopBudgetStep::Ready,
            DeltaAdmission::Wait(wait) => GopBudgetStep::Wait(wait),
            DeltaAdmission::Drop => GopBudgetStep::Drop,
        };
    }
    if estimated_unsent_bytes <= sample.budget_bytes {
        GopBudgetStep::Ready
    } else if remaining_deadline.is_zero() {
        GopBudgetStep::Drop
    } else {
        GopBudgetStep::Wait(remaining_deadline.min(BACKPRESSURE_POLL_STEP))
    }
}

/// 按当前注入的链路策略裁决单帧增量预算准入：
/// - Relay / Connecting 执行 `unsent + frame_bytes <= budget_bytes` 的严格帧包含准入与超大单帧例外；
/// - DirectLan / DirectWan 保持原有仅检查 `unsent <= max_bytes` 的宽松语义，绝不让单帧大小或剩余截止误触发 IDR 恢复。
pub fn evaluate_gop_budget_step(
    sample: &GopPacingSample,
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    remaining_deadline: Duration,
) -> GopBudgetStep {
    evaluate_gop_budget_step_with_rb(
        sample,
        sample.slot_bps,
        estimated_unsent_bytes,
        frame_bytes,
        remaining_deadline,
    )
}

const LAN_MIN_DRAIN_BPS: u64 = 4 * 1024 * 1024;
const LAN_MAX_DRAIN_BPS: u64 = 256 * 1024 * 1024;
const WAN_MIN_DRAIN_BPS: u64 = 512 * 1024;
const WAN_MAX_DRAIN_BPS: u64 = 32 * 1024 * 1024;
const DIRECT_MIN_DRAIN_BPS: u64 = 64 * 1024;
pub(crate) const DIRECT_MIN_IN_FLIGHT_BYTES: u64 = 16 * 1024;

/// 根据当前活跃路径类型、微秒精度 RTT、QUIC `cwnd` 与并发活跃屏幕数计算单条视频 GoP 流的有效排空速率（字节/秒）。
///
/// 设计原因与约束：
/// - DirectLan / DirectWan 保留既有 `cwnd / srtt` 与档位上下限调优；
/// - Relay / Connecting 统一委托速率耦合策略，按 `min(目标上限, cwnd/srtt) / 屏幕数` 计算，
///   彻底消除 `lost_bytes` 减法倒退、旧档位固定 64 KiB/s 地板高估与多屏重复均分问题。
pub fn estimate_gop_drain_rate_bps(
    path: TransportPathKind,
    rtt: Duration,
    cwnd_bytes: Option<u64>,
    active_display_slots: usize,
) -> u64 {
    if matches!(
        path,
        TransportPathKind::Relay | TransportPathKind::Connecting
    ) {
        return compute_relay_link_pacing(path, rtt, cwnd_bytes, active_display_slots, 0).slot_bps;
    }
    let (floor_bps, ceiling_bps) = match path {
        TransportPathKind::DirectLan => (LAN_MIN_DRAIN_BPS, LAN_MAX_DRAIN_BPS),
        TransportPathKind::DirectWan => (WAN_MIN_DRAIN_BPS, WAN_MAX_DRAIN_BPS),
        TransportPathKind::Relay | TransportPathKind::Connecting => unreachable!(),
    };

    let raw_link_bps = match cwnd_bytes {
        Some(cwnd) if cwnd > 0 && !rtt.is_zero() => {
            let srtt_secs = rtt.as_secs_f64().max(0.000_5);
            let bdp_bps = (cwnd as f64) / srtt_secs;
            if bdp_bps >= ceiling_bps as f64 {
                ceiling_bps
            } else {
                (bdp_bps as u64).clamp(floor_bps, ceiling_bps)
            }
        }
        _ => floor_bps.saturating_mul(2).min(ceiling_bps),
    };

    let divisor = u64::try_from(active_display_slots.max(1)).unwrap_or(1);
    (raw_link_bps / divisor).max(DIRECT_MIN_DRAIN_BPS)
}

/// 发送端 GoP 参考链断裂拦截与 `150ms 节流 + 500ms 催促` 纯确定性状态机。
#[derive(Clone, Debug, Default)]
pub struct SenderIdrDemandState {
    skip_deltas_until_idr: bool,
    skip_since: Option<Instant>,
    last_callback_at: Option<Instant>,
    pending_throttled_fire: bool,
    /// 首帧完整 IDR 排空保护期间抑制恢复回调，仅保留至多一个待触发恢复需求。
    recovery_suppressed: bool,
}

impl SenderIdrDemandState {
    /// 创建初始健康（不跳过 P 帧）的发送端 IDR 需求追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前是否因上一条 GoP 断裂而正在拦截丢弃孤立 P 帧、等待全新 IDR。
    pub fn is_skipping_deltas(&self) -> bool {
        self.skip_deltas_until_idr
    }

    /// 统一开关首帧完整 IDR 排空保护期间的恢复回调抑制：
    /// 保护期间 `on_gop_broken` 只合并至多一个待触发恢复需求且不回调，
    /// 同时 `poll_scheduled_callback` 与 `next_wakeup_delay` 都不再产生 0ms 紧循环。
    pub fn set_recovery_suppressed(&mut self, suppressed: bool) {
        self.recovery_suppressed = suppressed;
    }

    /// 返回当前是否处于首帧完整 IDR 排空保护的回调抑制期。
    pub fn is_recovery_suppressed(&self) -> bool {
        self.recovery_suppressed
    }

    /// 记录一次 GoP 参考链断裂事件（P 帧或关键帧超时 Reset、建流超时、或待发队列溢出/过期丢帧）：
    /// 立即置 `skip_deltas_until_idr = true`；保护抑制期间仅保留一个待触发需求并返回 `false`；
    /// 非抑制期间若距上次回调已满 `150ms` 则返回 `true` 立即执行回调，否则合并至节流尾沿。
    pub fn on_gop_broken(&mut self, now: Instant) -> bool {
        self.skip_deltas_until_idr = true;
        if self.skip_since.is_none() {
            self.skip_since = Some(now);
        }
        if self.recovery_suppressed {
            self.pending_throttled_fire = true;
            return false;
        }
        let throttle_ready = self
            .last_callback_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= IDR_CALLBACK_THROTTLE);
        if throttle_ready {
            self.last_callback_at = Some(now);
            self.pending_throttled_fire = false;
            true
        } else {
            self.pending_throttled_fire = true;
            false
        }
    }

    /// 路径代次切换时彻底重置旧 epoch 的恢复计时与回调节流：
    /// 立即重新要求新链路发送干净 IDR，并把待触发回调置为可立即执行，
    /// 避免旧 epoch 的 `last_callback_at` 节流窗口或首帧排空抑制吞掉新链路的恢复请求。
    pub fn reset_for_route_epoch(&mut self, now: Instant) {
        self.skip_deltas_until_idr = true;
        self.skip_since = Some(now);
        self.last_callback_at = None;
        self.pending_throttled_fire = true;
        self.recovery_suppressed = false;
    }

    /// 当出队一帧新的 IDR 关键帧准备发送时调用：暂时解除 P 帧拦截，
    /// 但若该关键帧随后写出失败/超时 Reset，发送循环会再次调用 `on_gop_broken` 重新锁死拦截。
    pub fn on_keyframe_dequeued(&mut self) {
        self.skip_deltas_until_idr = false;
        self.pending_throttled_fire = false;
    }

    /// 当 IDR 关键帧真正完整写入 QUIC GoP 流后调用：彻底清除断链等待计时器。
    pub fn on_keyframe_sent(&mut self) {
        self.skip_deltas_until_idr = false;
        self.skip_since = None;
        self.pending_throttled_fire = false;
    }

    /// 轮询检查是否到达 `150ms` 节流合并尾沿或 `500ms` 持续未收到关键帧催促时刻。
    /// 首帧排空保护抑制期间返回 `false` 且不改写计时器，保护解除后统一重评估并触发待触发需求。
    pub fn poll_scheduled_callback(&mut self, now: Instant) -> bool {
        if !self.skip_deltas_until_idr || self.recovery_suppressed {
            return false;
        }
        if self.pending_throttled_fire
            && self
                .last_callback_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= IDR_CALLBACK_THROTTLE)
        {
            self.pending_throttled_fire = false;
            self.last_callback_at = Some(now);
            return true;
        }
        let anchor = self.last_callback_at.or(self.skip_since);
        if anchor
            .is_some_and(|prev| now.saturating_duration_since(prev) >= IDR_STALL_REMINDER_INTERVAL)
        {
            self.last_callback_at = Some(now);
            return true;
        }
        false
    }

    /// 计算在队列空闲时下一次需要唤醒执行节流尾沿或 `500ms` 催促的等待时长。
    /// 首帧排空保护抑制期间返回 `None`，避免发送循环在 0ms 延迟上空转。
    pub fn next_wakeup_delay(&self, now: Instant) -> Option<Duration> {
        if !self.skip_deltas_until_idr || self.recovery_suppressed {
            return None;
        }
        if self.pending_throttled_fire {
            let elapsed = self
                .last_callback_at
                .map_or(Duration::ZERO, |prev| now.saturating_duration_since(prev));
            return Some(IDR_CALLBACK_THROTTLE.saturating_sub(elapsed));
        }
        let anchor = self.last_callback_at.or(self.skip_since)?;
        let elapsed = now.saturating_duration_since(anchor);
        Some(IDR_STALL_REMINDER_INTERVAL.saturating_sub(elapsed))
    }
}

pub use crate::video_idr_write::{
    in_flight_budget_for_link,
    DisplayEpochIdrCoalescer, EncoderAdmissionDecision, EncoderBackpressureAdapter,
    VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write,
    is_read_exact_stream_reset,
};
pub(crate) use crate::video_idr_write::{ResolvedVideoPacing, resolve_video_pacing, sync_and_fire_idr_if_needed, wait_optional_delay};
