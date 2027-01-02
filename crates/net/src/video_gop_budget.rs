//! Plane 2 单流排空泊车（park_active_gop）、发送预算等待与首帧 IDR 排空确认辅助。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use iroh::endpoint::VarInt;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    video_display_hub::DisplaySlotBackpressureHandle,
    video_gop_stream::{
        ActiveGopStream, DrainingGopAdjudication, DrainingGopSlot, GopStreamEstimator,
    },
    video_idr_demand::{
        BACKPRESSURE_POLL_STEP, GopBudgetStep, GopPacingSample, VideoWriteOutcome,
        evaluate_gop_budget_step_with_rb,
    },
    video_queue::VideoFrameBacklog,
};

/// 将帧边界完整的 `active_gop` 迁入单槽 `draining_gop`（绝不直接 `reset` 误杀在途 IDR）。
/// 返回 `true` 表示迁入瞬间该完整流已排空并被 `finish()`，可供首帧 IDR 交付对账。
pub(crate) fn park_intact_active_gop(
    active_gop: &mut Option<ActiveGopStream>,
    draining_gop: &mut DrainingGopSlot,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    now: Instant,
    drain_rate_bps: u64,
    reset_code: VarInt,
) -> bool {
    let Some(intact) = active_gop.take() else {
        return false;
    };
    let (verdict, completed_complete_keyframe) =
        draining_gop.park_intact(intact, now, drain_rate_bps, reset_code);
    if let Some(DrainingGopAdjudication::ResetImmediate) = verdict {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record_in_flight_reset();
    }
    completed_complete_keyframe
}

/// 将完好的 `active_gop` 迁入 `draining_gop` 保活；若迁入瞬间首帧完整 IDR 流刚好排空，则同步确认首帧交付。
pub(crate) fn park_active_gop(
    active_gop: &mut Option<ActiveGopStream>,
    draining_gop: &mut DrainingGopSlot,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    now: Instant,
    drain_rate_bps: u64,
    reset_code: VarInt,
) {
    let completed_first_keyframe = park_intact_active_gop(
        active_gop,
        draining_gop,
        backlog,
        now,
        drain_rate_bps,
        reset_code,
    );
    if completed_first_keyframe {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_first_idr_stream_drained();
    }
}

/// 按未偿还字节借债与有效排空速率（缺省回退至目标码率下限）计算借债排空滞留时长。
fn compute_debt_drain_lag(
    debt_bytes: u64,
    drain_rate_bps: u64,
    target_kbps: Option<u32>,
) -> Duration {
    if debt_bytes == 0 {
        return Duration::ZERO;
    }
    let effective_bps = if drain_rate_bps > 0 {
        drain_rate_bps
    } else {
        let rate_kbps = target_kbps
            .unwrap_or(nndesk_proto::domain::stream::MIN_ENCODER_BITRATE_KBPS)
            .max(nndesk_proto::domain::stream::MIN_ENCODER_BITRATE_KBPS);
        u64::from(rate_kbps).saturating_mul(1_000) / 8
    };
    if effective_bps == 0 {
        return Duration::ZERO;
    }
    let drain_ns = (u128::from(debt_bytes) * 1_000_000_000u128)
        .div_ceil(u128::from(effective_bps))
        .min(u128::from(u64::MAX)) as u64;
    Duration::from_nanos(drain_ns)
}

/// 读取当前待发队列队首最旧滞留时长与序列化借债排空时长并上报至屏幕槽位背压句柄，
/// 返回 `debt_drain_lag` 供空队列睡眠分支合并防死锁自动解除定时器。
pub(crate) fn report_backlog_lag(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    bp_handle: Option<&Arc<DisplaySlotBackpressureHandle>>,
    now: Instant,
    drain_rate_bps: u64,
) -> Duration {
    let (pending_lag, debt_bytes, target_kbps) = {
        let guard = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            guard.oldest_pending_lag(now),
            guard.outstanding_debt_bytes(),
            guard.target_bitrate_kbps(),
        )
    };
    let debt_drain_lag = compute_debt_drain_lag(debt_bytes, drain_rate_bps, target_kbps);
    if let Some(bp) = bp_handle {
        bp.report_lag(pending_lag.max(debt_drain_lag));
    }
    debt_drain_lag
}

/// 记录写前阶段因预算耗尽或队列抢占而丢弃帧的统计指标（区分是否已有更新 IDR 接替）。
pub(crate) fn mark_prewrite_drop_in_backlog(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    was_keyframe: bool,
) -> bool {
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_newer_kf = if was_keyframe {
        guard.has_pending_keyframe()
    } else {
        guard.should_preempt_awaiting_ack()
    };
    if has_newer_kf {
        guard.record_superseded_by_keyframe();
    } else {
        guard.record_dropped_expired();
    }
    has_newer_kf
}

/// 记录流内写半截发生 `RESET_STREAM` 的统计指标（区分是否已有更新 IDR 接替）。
pub(crate) fn mark_mid_write_reset_in_backlog(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    in_flight_was_keyframe: bool,
) -> bool {
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_newer_kf = if in_flight_was_keyframe {
        guard.has_pending_keyframe()
    } else {
        guard.should_preempt_awaiting_ack()
    };
    if has_newer_kf {
        guard.record_superseded_by_keyframe();
    } else {
        guard.record_in_flight_reset();
    }
    has_newer_kf
}

/// 写前预算等待结果：同时携带最新重采样的 `slot_bps`，确保后续落盘记录与疏散保活不使用旧速率。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GopBudgetWaitResult {
    pub outcome: VideoWriteOutcome,
    pub slot_bps: u64,
}

/// 写前等待单条 GoP 流排空窗口所需的上下文。
pub struct GopBudgetWaitCtx<'a> {
    pub estimator: &'a mut GopStreamEstimator,
    pub frame_bytes: u64,
    pub enqueued_at: Instant,
    pub budget: Duration,
    pub backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub bp_handle: Option<&'a DisplaySlotBackpressureHandle>,
    pub preempt_notify: &'a Arc<Notify>,
    pub shutdown: &'a CancellationToken,
    pub sample_pacing: &'a mut (dyn FnMut() -> GopPacingSample + Send),
}

/// 共享的写前准入等待核心：可选注入接收端交付反馈采样器用于借债对账与冷启动未确认 IDR 有界等待。
async fn wait_for_gop_send_budget_impl(
    ctx: GopBudgetWaitCtx<'_>,
    sample_rb_bps: &mut (dyn FnMut(&GopPacingSample) -> u64 + Send),
    mut sample_feedback: Option<&mut (dyn FnMut() -> (bool, Option<u64>) + Send)>,
) -> GopBudgetWaitResult {
    loop {
        let now = Instant::now();
        let pacing = (ctx.sample_pacing)();
        let slot_bps = pacing.slot_bps;
        let rb_bps = sample_rb_bps(&pacing);
        let (fb_enabled, confirmed_seq) = sample_feedback
            .as_deref_mut()
            .map_or((false, None), |sampler| sampler());
        let effective_drain_bps = if fb_enabled {
            slot_bps.max(rb_bps)
        } else {
            slot_bps
        };
        ctx.estimator
            .reconcile_confirmed_seq(confirmed_seq, now, effective_drain_bps);
        let remaining = ctx
            .budget
            .saturating_sub(now.saturating_duration_since(ctx.enqueued_at));
        let unsent = ctx
            .estimator
            .estimated_unsent_bytes(now, effective_drain_bps);
        ctx.backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_outstanding_debt_bytes(unsent);
        let mut step =
            evaluate_gop_budget_step_with_rb(&pacing, rb_bps, unsent, ctx.frame_bytes, remaining);
        // 冷启动未确认大 IDR 期间若 P 帧撞入模拟 U > 0，且当前 R_b 足以在剩余截止时间内排空该帧，
        // 改为有界等待回执核销而非立刻 Drop→park→IDR 雪崩；不放宽慢速受限链路保护。
        if matches!(step, GopBudgetStep::Drop)
            && pacing.strict_relay_pacing
            && fb_enabled
            && ctx.estimator.has_unconfirmed_frames()
            && unsent > 0
            && !remaining.is_zero()
            && ctx.frame_bytes > pacing.budget_bytes
            && u128::from(ctx.frame_bytes).saturating_mul(1_000_000_000)
                <= u128::from(rb_bps.max(1)).saturating_mul(remaining.as_nanos())
        {
            step = GopBudgetStep::Wait(remaining.min(BACKPRESSURE_POLL_STEP));
        }
        match step {
            GopBudgetStep::Ready => {
                return GopBudgetWaitResult {
                    outcome: VideoWriteOutcome::Sent,
                    slot_bps,
                };
            }
            GopBudgetStep::Drop => {
                return GopBudgetWaitResult {
                    outcome: VideoWriteOutcome::Reset,
                    slot_bps,
                };
            }
            GopBudgetStep::Wait(wait) => {
                if let Some(bp) = ctx.bp_handle {
                    let (queue_lag, target_kbps) = {
                        let guard = ctx
                            .backlog
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        (guard.oldest_pending_lag(now), guard.target_bitrate_kbps())
                    };
                    let current_frame_lag = now.saturating_duration_since(ctx.enqueued_at);
                    let debt_drain_lag =
                        compute_debt_drain_lag(unsent, effective_drain_bps, target_kbps);
                    bp.report_lag(queue_lag.max(current_frame_lag).max(debt_drain_lag));
                }
                if remaining.is_zero() {
                    return GopBudgetWaitResult {
                        outcome: VideoWriteOutcome::Reset,
                        slot_bps,
                    };
                }
                let preempted = ctx.preempt_notify.notified();
                tokio::pin!(preempted);
                preempted.as_mut().enable();
                let should_preempt = ctx
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_in_flight(false);
                if should_preempt {
                    return GopBudgetWaitResult {
                        outcome: VideoWriteOutcome::Reset,
                        slot_bps,
                    };
                }
                let sleep_for = wait.min(remaining).min(BACKPRESSURE_POLL_STEP);
                tokio::select! {
                    biased;
                    _ = ctx.shutdown.cancelled() => {
                        return GopBudgetWaitResult {
                            outcome: VideoWriteOutcome::ConnectionClosed,
                            slot_bps,
                        };
                    }
                    _ = preempted => {}
                    _ = tokio::time::sleep(sleep_for) => {}
                }
            }
        }
    }
}

/// 带交付反馈帧号对账与冷启动有界等待的写前准入入口（供 `video_sender` 闭环调用）。
pub(crate) async fn wait_for_gop_send_budget_with_feedback(
    ctx: GopBudgetWaitCtx<'_>,
    sample_rb_bps: &mut (dyn FnMut(&GopPacingSample) -> u64 + Send),
    sample_feedback: &mut (dyn FnMut() -> (bool, Option<u64>) + Send),
) -> GopBudgetWaitResult {
    wait_for_gop_send_budget_impl(ctx, sample_rb_bps, Some(sample_feedback)).await
}

/// 带独立校验突发速率 `rb_bps` 的写前准入等待入口：每次轮询同步重采样 `R_0`/`B` 与 `R_b`，
/// 并在 `VideoFrameBacklog` 上实时同步未偿还视频借债 `U` 供编码端背压准入使用。
pub async fn wait_for_gop_send_budget_with_rb(
    ctx: GopBudgetWaitCtx<'_>,
    sample_rb_bps: &mut (dyn FnMut(&GopPacingSample) -> u64 + Send),
) -> GopBudgetWaitResult {
    wait_for_gop_send_budget_impl(ctx, sample_rb_bps, None).await
}

/// 在将下一帧增量 P 帧写入 `active_gop` 前执行准入等待：每个轮询周期重采样当前速率/预算/路径，
/// 直接返回最新 `slot_bps` 供成功落盘或超时疏散复用；等待期间刷新背压滞留，
/// 可被取消令牌、抢占通知、路径换代或剩余截止时间即时中断。
pub async fn wait_for_gop_send_budget(ctx: GopBudgetWaitCtx<'_>) -> GopBudgetWaitResult {
    let mut fallback_rb = |sample: &GopPacingSample| sample.slot_bps;
    wait_for_gop_send_budget_with_rb(ctx, &mut fallback_rb).await
}

/// 使用真实估算器判定首个完整 IDR 流是否排空；排空时驱动队列确认首帧交付。
/// 生产发送循环的活跃流与确定性整形回归测试共用这一状态转换。
pub fn confirm_first_idr_drain_if_complete(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    estimator: &GopStreamEstimator,
    now: Instant,
    slot_bps: u64,
) -> bool {
    if !estimator.has_complete_keyframe() {
        return false;
    }
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.is_first_idr_stream_draining() || !estimator.is_drained(now, slot_bps) {
        return false;
    }
    guard.mark_first_idr_stream_drained();
    true
}
