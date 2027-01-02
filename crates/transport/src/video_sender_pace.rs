//! Plane 2 视频帧写前预算等待、静帧分流与关键帧裁决辅助。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::VarInt;
use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    multiplexer_sidecar::MediaRoute,
    video_display_hub::DisplaySlotBackpressureHandle,
    video_gop_stream::{
        ActiveGopStream, DrainingGopAdjudication, DrainingGopSlot, GopBudgetWaitCtx,
        GopPacingSample, mark_prewrite_drop_in_backlog,
        park_active_gop, report_backlog_lag, wait_for_gop_send_budget_with_feedback,
    },
    video_idr_demand::{IdrNeededCallback, ResolvedVideoPacing, VideoWriteOutcome, resolve_video_pacing},
    video_queue::{QueuedVideoFrame, VideoFrameBacklog},
    video_sender::STILL_REFINEMENT_RESET_ERROR_CODE,
    video_sender_budget::{
        BudgetPauseState, SenderFeedbackHandle, SenderOperationOutcome, compute_effective_rb_bps,
        reset_active_gop_for_budget_pause, run_until_sender_interrupt, sample_send_pressure,
    },
    video_sender_recovery::SenderRecoveryCoordinator,
    video_still_sender,
};

pub(crate) struct PreparedFrameWrite {
    pub(crate) header_bytes: [u8; VIDEO_FRAME_HEADER_SIZE],
    pub(crate) budget: Duration,
    pub(crate) base_frame_bytes: usize,
    pub(crate) had_pressure: bool,
    pub(crate) latest_effective_drain_bps: u64,
}

pub(crate) struct PaceFrameCtx<'a> {
    pub(crate) route: &'a MediaRoute,
    pub(crate) epoch: u64,
    pub(crate) backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub(crate) bp_handle: Option<&'a Arc<DisplaySlotBackpressureHandle>>,
    pub(crate) preempt_notify: &'a Arc<Notify>,
    pub(crate) budget_pause_rx: &'a mut watch::Receiver<BudgetPauseState>,
    pub(crate) last_pause_generation: u64,
    pub(crate) feedback: Option<&'a SenderFeedbackHandle>,
    pub(crate) active_slot_count: &'a Arc<AtomicUsize>,
    pub(crate) target_bitrate_kbps: &'a Arc<AtomicU32>,
    pub(crate) active_gop: &'a mut Option<ActiveGopStream>,
    pub(crate) draining_gop: &'a mut DrainingGopSlot,
    pub(crate) recovery: &'a mut SenderRecoveryCoordinator,
    pub(crate) shared_skip_flag: &'a Arc<AtomicBool>,
    pub(crate) on_idr_needed: &'a IdrNeededCallback,
    pub(crate) shutdown: &'a CancellationToken,
    pub(crate) reset_code: VarInt,
    pub(crate) confirmed_seq: Option<u64>,
    pub(crate) resolved: ResolvedVideoPacing,
    pub(crate) drain_rate_bps: u64,
    pub(crate) budget_bytes: u64,
}

/// 在真正打开流或写入前完成帧预算检查、无损静帧分流、关键帧排空裁决与 P 帧预算等待。
/// 返回 None 表示本帧已处理（静帧/过期/被暂停/路由切换），调用方直接进入下一轮循环。
pub(crate) async fn prepare_frame_for_write(
    frame: &QueuedVideoFrame,
    _is_keyframe: bool,
    effective_drain_bps: u64,
    ctx: PaceFrameCtx<'_>,
) -> Option<PreparedFrameWrite> {
    let PaceFrameCtx {
        route,
        epoch,
        backlog,
        bp_handle,
        preempt_notify,
        budget_pause_rx,
        last_pause_generation,
        feedback,
        active_slot_count,
        target_bitrate_kbps,
        active_gop,
        draining_gop,
        recovery,
        shared_skip_flag,
        on_idr_needed,
        shutdown,
        reset_code,
        confirmed_seq,
        resolved,
        drain_rate_bps,
        budget_bytes,
    } = ctx;
        let mut latest_effective_drain_bps = effective_drain_bps;
        let is_keyframe = frame.is_keyframe();

        let base_frame_bytes = VIDEO_FRAME_HEADER_SIZE.saturating_add(frame.payload.len());
        let delta_needs_prefix = active_gop.is_none() && epoch != 0;
        let delta_wire_bytes = base_frame_bytes.saturating_add(if delta_needs_prefix {
            VIDEO_FRAME_HEADER_SIZE
        } else {
            0
        });
        let budget = {
            let guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.frame_budget(&frame)
        };
        if budget.saturating_sub(frame.enqueued_at.elapsed()).is_zero() {
            park_active_gop(
                active_gop,
                draining_gop,
                backlog,
                Instant::now(),
                latest_effective_drain_bps,
                reset_code,
            );
            let superseded_by_idr = mark_prewrite_drop_in_backlog(backlog, is_keyframe);
            if !superseded_by_idr {
                recovery.note_gop_broken(Instant::now(), shared_skip_flag, on_idr_needed);
            }
            return None;
        }

        let header_bytes = match frame.header.to_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(error = %err, "视频帧头编码失败，已跳过并请求新 IDR");
                park_active_gop(
                    active_gop,
                    draining_gop,
                    backlog,
                    Instant::now(),
                    latest_effective_drain_bps,
                    reset_code,
                );
                recovery.note_gop_broken(Instant::now(), shared_skip_flag, on_idr_needed);
                return None;
            }
        };

        let had_pressure = sample_send_pressure(
            backlog,
            active_gop.as_ref(),
            Instant::now(),
            latest_effective_drain_bps,
        );
        if frame.is_lossless_still() {
            // 非参考无损静帧走独立短命 Uni-Stream，绝不混入或污染 `active_gop` 与 `draining_gop`。
            video_still_sender::send_lossless_still_stream(
                &frame,
                header_bytes,
                budget,
                video_still_sender::LosslessStillSendCtx {
                    route: route,
                    epoch,
                    backlog: backlog,
                    preempt_notify: preempt_notify,
                    budget_pause_rx: budget_pause_rx,
                    last_pause_generation,
                    feedback: feedback,
                    had_pressure,
                    reset_code: VarInt::from_u32(STILL_REFINEMENT_RESET_ERROR_CODE),
                    shutdown: shutdown,
                },
            )
            .await;
            return None;
        }
        if is_keyframe {
            let kf_now = Instant::now();
            // 关键帧裁决前重新同步最新确认帧号与 R_b，避免模拟残余借债把已交付的旧流误判为 ResetImmediate。
            let (kf_confirmed, kf_drain_bps) = if let Some(ref fb) = feedback {
                let (cur_epoch, cur_conn) = route.snapshot();
                let cur_snap = crate::stats::inspect_route(&cur_conn, cur_epoch);
                let slots = active_slot_count.load(Ordering::Acquire).max(1);
                let configured = target_bitrate_kbps.load(Ordering::Acquire);
                let cur_pacing = resolve_video_pacing(&cur_snap, slots, configured);
                let cur_rb = compute_effective_rb_bps(
                    fb,
                    &cur_snap,
                    cur_epoch,
                    slots,
                    cur_pacing.slot_bps,
                    kf_now,
                );
                let cur_drain = if fb.is_enabled() {
                    cur_pacing.slot_bps.max(cur_rb)
                } else {
                    cur_pacing.slot_bps
                };
                (fb.confirmed_frame_seq(), cur_drain)
            } else {
                (confirmed_seq, effective_drain_bps)
            };
            draining_gop.reconcile_confirmed_seq(kf_confirmed, kf_now, kf_drain_bps);
            if let Some(gop) = active_gop.as_mut() {
                gop.reconcile_confirmed_seq(kf_confirmed, kf_now, kf_drain_bps);
            }
            latest_effective_drain_bps = kf_drain_bps;
            if let Some(verdict) = draining_gop.adjudicate_for_new_keyframe(
                kf_now,
                latest_effective_drain_bps,
                reset_code,
            ) {
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match verdict {
                    DrainingGopAdjudication::ResetImmediate => guard.record_in_flight_reset(),
                    DrainingGopAdjudication::FinishGracefully => {
                        guard.record_superseded_by_keyframe();
                    }
                }
            }
            if let Some(old_gop) = active_gop.take() {
                let _ = old_gop.adjudicate_on_new_keyframe(
                    kf_now,
                    latest_effective_drain_bps,
                    reset_code,
                );
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_superseded_by_keyframe();
            }
        } else if let Some(gop) = active_gop.as_mut() {
            let strict_relay_pacing = resolved.strict_relay_pacing;
            let mut sample_pacing = || -> GopPacingSample {
                let (current_epoch, current_conn) = route.snapshot();
                if current_epoch != epoch {
                    return GopPacingSample {
                        slot_bps: drain_rate_bps,
                        budget_bytes,
                        route_changed: true,
                        strict_relay_pacing,
                    };
                }
                let snap = crate::stats::inspect_route(&current_conn, current_epoch);
                let slots = active_slot_count.load(Ordering::Acquire).max(1);
                let configured = target_bitrate_kbps.load(Ordering::Acquire);
                let pacing = resolve_video_pacing(&snap, slots, configured);
                GopPacingSample {
                    slot_bps: pacing.slot_bps,
                    budget_bytes: pacing.budget_bytes,
                    route_changed: false,
                    strict_relay_pacing: pacing.strict_relay_pacing,
                }
            };
            let mut sample_rb_bps = |pacing: &GopPacingSample| -> u64 {
                let Some(ref fb) = feedback else {
                    return pacing.slot_bps;
                };
                let (cur_epoch, cur_conn) = route.snapshot();
                let cur_snap = crate::stats::inspect_route(&cur_conn, cur_epoch);
                let slots = active_slot_count.load(Ordering::Acquire).max(1);
                compute_effective_rb_bps(
                    fb,
                    &cur_snap,
                    cur_epoch,
                    slots,
                    pacing.slot_bps,
                    Instant::now(),
                )
            };
            let mut sample_feedback = || -> (bool, Option<u64>) {
                feedback.map_or((false, None), |fb| {
                    (fb.is_enabled(), fb.confirmed_frame_seq())
                })
            };
            let wait_result = match run_until_sender_interrupt(
                route,
                epoch,
                budget_pause_rx,
                last_pause_generation,
                wait_for_gop_send_budget_with_feedback(
                    GopBudgetWaitCtx {
                        estimator: &mut gop.estimator,
                        frame_bytes: delta_wire_bytes as u64,
                        enqueued_at: frame.enqueued_at,
                        budget,
                        backlog: backlog,
                        bp_handle: bp_handle.map(|h| h.as_ref()),
                        preempt_notify: preempt_notify,
                        shutdown: shutdown,
                        sample_pacing: &mut sample_pacing,
                    },
                    &mut sample_rb_bps,
                    &mut sample_feedback,
                ),
            )
            .await
            {
                SenderOperationOutcome::BudgetPaused => {
                    // 预算等待也可能在快速恢复后才被调度，活跃旧流必须在此立即 reset，不能等顶部。
                    reset_active_gop_for_budget_pause(
                        active_gop,
                        backlog,
                        reset_code,
                        is_keyframe,
                    );
                    return None;
                }
                SenderOperationOutcome::RouteChanged => return None,
                SenderOperationOutcome::Completed(result) => result,
            };
            let latest_slot_bps = wait_result.slot_bps;
            let post_wait_confirmed = if let Some(ref fb) = feedback {
                let (cur_epoch, cur_conn) = route.snapshot();
                let cur_snap = crate::stats::inspect_route(&cur_conn, cur_epoch);
                let slots = active_slot_count.load(Ordering::Acquire).max(1);
                let cur_rb = compute_effective_rb_bps(
                    fb,
                    &cur_snap,
                    cur_epoch,
                    slots,
                    latest_slot_bps,
                    Instant::now(),
                );
                latest_effective_drain_bps = if fb.is_enabled() {
                    latest_slot_bps.max(cur_rb)
                } else {
                    latest_slot_bps
                };
                fb.confirmed_frame_seq()
            } else {
                latest_effective_drain_bps = latest_slot_bps;
                None
            };
            match wait_result.outcome {
                VideoWriteOutcome::Sent => {}
                VideoWriteOutcome::Reset => {
                    let reset_now = Instant::now();
                    // 疏散前同步对账排空槽与活跃槽，避免等待退出瞬间已落地回执的旧流被误判 ResetImmediate。
                    draining_gop.reconcile_confirmed_seq(
                        post_wait_confirmed,
                        reset_now,
                        latest_effective_drain_bps,
                    );
                    if let Some(gop) = active_gop.as_mut() {
                        gop.reconcile_confirmed_seq(
                            post_wait_confirmed,
                            reset_now,
                            latest_effective_drain_bps,
                        );
                    }
                    park_active_gop(
                        active_gop,
                        draining_gop,
                        backlog,
                        reset_now,
                        latest_effective_drain_bps,
                        reset_code,
                    );
                    let superseded_by_idr = mark_prewrite_drop_in_backlog(backlog, false);
                    if !superseded_by_idr {
                        recovery.note_gop_broken(reset_now, shared_skip_flag, on_idr_needed);
                    }
                    let _ = report_backlog_lag(
                        backlog,
                        bp_handle,
                        reset_now,
                        latest_effective_drain_bps,
                    );
                    return None;
                }
                VideoWriteOutcome::ConnectionClosed => return None,
            }
        }

    Some(PreparedFrameWrite {
        header_bytes,
        budget,
        base_frame_bytes,
        had_pressure,
        latest_effective_drain_bps,
    })
}
