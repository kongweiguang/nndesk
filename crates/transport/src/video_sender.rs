//! Plane 2 视频 GoP 保序 Uni-Stream 发送主循环、单槽 draining_gop 防 IDR 雪崩与跨层背压上报。
//!
//! 拆分说明：
//! - ideo_sender_budget.rs：反馈句柄、无锁中继上限编码与预算暂停中断协调；
//! - ideo_sender_pace.rs：写前预算等待、静帧分流与关键帧排空裁决；
//! - ideo_sender_write.rs：复用 header_ring + 单次向量化 write_chunks（P3）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::Ordering,
    },
    time::{Duration, Instant},
};

use bytes::BytesMut;
use iroh::endpoint::VarInt;
use nndesk_application::ports::transport::DEFAULT_VIDEO_BACKPRESSURE_LAG_THRESHOLD;

pub use crate::video_delivery_feedback::DeliveryRateBounds;
pub use crate::video_idr_demand::{
    IDR_CALLBACK_THROTTLE, IDR_STALL_REMINDER_INTERVAL, IdrNeededCallback, SenderIdrDemandState,
    VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write, in_flight_budget_for_link,
};
pub use crate::video_sender_budget::{BudgetPauseState, SenderFeedbackHandle};
pub(crate) use crate::video_sender_budget::{
    SenderOperationOutcome, SenderSlotHooks, cleanup_budget_pause, compute_effective_rb_bps, encode_relay_cap_policy, prepare_budget_resume, run_until_sender_interrupt, wait_for_budget_pause,
    wait_for_budget_resume,
};
pub(crate) use crate::video_sender_write::VIDEO_DELTA_PRIORITY;

use crate::{
    video_gop_stream::{
        ActiveGopStream, DrainingGopSlot, confirm_first_idr_drain_if_complete, park_active_gop,
        report_backlog_lag,
    },
    video_idr_demand::{resolve_video_pacing, wait_optional_delay},
    video_queue::QueuedVideoFrame,
    video_sender_pace::{PaceFrameCtx, PreparedFrameWrite, prepare_frame_for_write},
    video_sender_recovery::{
        SenderDeferredOutcome, SenderFrameSelection, SenderRecoveryCoordinator,
    },
    video_sender_write::{FrameWriteCtx, FrameWriteMeta, WriteStepOutcome, open_and_write_frame},
};

const FIRST_IDR_WAIT_POLL: Duration = Duration::from_millis(5);
pub const VIDEO_RESET_ERROR_CODE: u32 = 0x1002;
pub const STILL_REFINEMENT_RESET_ERROR_CODE: u32 = 0x1003;

pub use crate::video_sender_write::{run_video_sender, run_video_sender_with_feedback};
pub(crate) use crate::video_sender_write::VideoSenderRunConfig;

/// 支持注入 `SenderFeedbackHandle` 的内部视频发送主循环。
pub(crate) async fn run_video_sender_with_slot_and_feedback(config: VideoSenderRunConfig) {
    let VideoSenderRunConfig {
        route,
        backlog,
        video_notify,
        preempt_notify,
        on_idr_needed,
        hooks,
        feedback,
        shutdown,
    } = config;
    let SenderSlotHooks {
        shared_skip_flag,
        bp_handle,
        active_slot_count,
        target_bitrate_kbps,
        mut budget_pause_rx,
    } = hooks;
    // 回调出口再读一次最新暂停值：即使暂停发布与 begin_cycle 并发，也能把“暂停期间零 IDR 回调”
    // 从“下一轮才清理”收紧为回调時点的硬门禁，避免竞态窗口漏发恢复请求。
    let callback_pause_rx = budget_pause_rx.clone();
    let on_idr_needed: IdrNeededCallback = {
        let inner = on_idr_needed.clone();
        Arc::new(move || {
            if callback_pause_rx.borrow().paused {
                return;
            }
            inner();
        })
    };
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    let mut active_gop: Option<ActiveGopStream> = None;
    let mut draining_gop = DrainingGopSlot::new();
    let mut recovery = SenderRecoveryCoordinator::new();
    let mut last_epoch = 0;
    let mut header_ring = BytesMut::with_capacity(4096);
    let mut last_pause_generation = 0;

    loop {
        let pause_state = *budget_pause_rx.borrow_and_update();
        let pause_changed = pause_state.paused || pause_state.generation != last_pause_generation;
        if pause_changed {
            cleanup_budget_pause(
                (&mut active_gop, &mut draining_gop),
                &backlog,
                &mut recovery,
                &shared_skip_flag,
                bp_handle.as_ref(),
                reset_code,
                pause_state.generation,
            );
            // 清理期间若 hub 已推进更新代次，不得用旧目标执行 prepare 或推进 last_generation。
            if budget_pause_rx.borrow().generation != pause_state.generation {
                continue;
            }
            last_pause_generation = pause_state.generation;
            if pause_state.paused {
                let Some(resume_state) =
                    wait_for_budget_resume(&mut budget_pause_rx, &shutdown).await
                else {
                    return;
                };
                if resume_state.generation != pause_state.generation {
                    // 等待期间又发生了新暂停：保留 hub 的恢复武装标记，先由顶部处理最新 generation。
                    continue;
                }
            }
            // 即使 watch 已把 `暂停 → 恢复` 合并成 false，generation 仍保证这里执行完整清理和恢复武装。
            prepare_budget_resume(&backlog, &mut recovery, &shared_skip_flag, Instant::now());
            continue;
        }

        let wake = video_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();

        let now = Instant::now();
        let (epoch, conn) = route.snapshot();
        if epoch != last_epoch {
            if let Some(old) = active_gop.take() {
                old.reset_corrupted(reset_code);
            }
            draining_gop.reset_on_shutdown(reset_code);
            {
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // 与 SidecarMux::switch 双处调用共享同一单调 reset；此处再兜底一次，确保单元路由发布也隔离旧 epoch。
                guard.reset_for_route_epoch(epoch);
                // 代次切换本身已由 on_route_epoch_reset 触发一次新 IDR 请求，消费队列侧重复断链需求避免二次即时回调。
                let _ = guard.take_drop_idr_demand();
            }
            recovery.on_route_epoch_reset(now, &shared_skip_flag);
            if let Some(ref fb) = feedback {
                fb.invalidate();
            }
            last_epoch = epoch;
        }
        // 先完成代次切换清理再进入循环门控，确保旧 epoch 抑制与旧延迟关键帧不会跳过新链路恢复回调。
        recovery.begin_cycle(&backlog, now, &shared_skip_flag, &on_idr_needed);
        let link_snap = crate::stats::inspect_route(&conn, epoch);
        let slots_now = active_slot_count.load(Ordering::Acquire).max(1);
        let configured_raw = target_bitrate_kbps.load(Ordering::Acquire);
        let resolved = resolve_video_pacing(&link_snap, slots_now, configured_raw);
        let drain_rate_bps = resolved.slot_bps;
        let budget_bytes = resolved.budget_bytes;
        let effective_kbps = resolved.effective_kbps;
        let fb_enabled = feedback
            .as_ref()
            .is_some_and(SenderFeedbackHandle::is_enabled);
        let rb_bps = feedback.as_ref().map_or(drain_rate_bps, |fb| {
            compute_effective_rb_bps(fb, &link_snap, epoch, slots_now, drain_rate_bps, now)
        });
        let effective_drain_bps = if fb_enabled {
            drain_rate_bps.max(rb_bps)
        } else {
            drain_rate_bps
        };
        let confirmed_seq = feedback
            .as_ref()
            .and_then(SenderFeedbackHandle::confirmed_frame_seq);
        if let Some(gop) = active_gop.as_mut() {
            gop.reconcile_confirmed_seq(confirmed_seq, now, effective_drain_bps);
        }
        draining_gop.reconcile_confirmed_seq(confirmed_seq, now, effective_drain_bps);
        let current_unsent = active_gop.as_ref().map_or(0, |gop| {
            gop.estimator
                .estimated_unsent_bytes(now, effective_drain_bps)
        });
        let draining_finished_keyframe =
            draining_gop.poll_finish_if_drained(now, effective_drain_bps);
        let active_first_drained = active_gop.as_ref().is_some_and(|gop| {
            confirm_first_idr_drain_if_complete(&backlog, &gop.estimator, now, effective_drain_bps)
        });

        let (is_empty, queue_drop_broke_gop, _oldest_lag, first_idr_draining_now) = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.set_outstanding_debt_bytes(current_unsent);
            guard.update_link_state(link_snap.rtt, link_snap.path_kind);
            if effective_kbps > 0 {
                guard.update_target_bitrate(effective_kbps);
            }
            if draining_finished_keyframe || active_first_drained {
                guard.mark_first_idr_stream_drained();
            }
            let maintenance = guard.maintain_for_sender(now);
            (
                maintenance.is_empty,
                maintenance.chain_broken,
                maintenance.oldest_pending_lag,
                maintenance.first_idr_stream_draining,
            )
        };
        let debt_drain_lag =
            report_backlog_lag(&backlog, bp_handle.as_ref(), now, effective_drain_bps);
        recovery.release_protection_if_ready(&backlog, now, &shared_skip_flag, &on_idr_needed);

        if queue_drop_broke_gop {
            park_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                Instant::now(),
                effective_drain_bps,
                reset_code,
            );
            recovery.recover_from_queue_break(
                true,
                Instant::now(),
                &shared_skip_flag,
                &on_idr_needed,
            );
        }

        let mut next_entry: Option<(QueuedVideoFrame, bool)> = None;
        if recovery.has_deferred_keyframe() {
            match recovery.resolve_deferred_keyframe(&backlog, Instant::now()) {
                SenderDeferredOutcome::Idle | SenderDeferredOutcome::Superseded => {}
                SenderDeferredOutcome::Stale => {
                    // resolve 已在队列锁内确认该 deferred IDR 无法修复当前断链，这里只维持恢复请求。
                    recovery.maintain_idr_request_for_stale_keyframe(
                        Instant::now(),
                        &shared_skip_flag,
                        &on_idr_needed,
                    );
                    continue;
                }
                SenderDeferredOutcome::StillDraining => {
                    let wait_now = Instant::now();
                    let active_delay = active_gop
                        .as_mut()
                        .and_then(|gop| gop.remaining_drain_delay(wait_now, effective_drain_bps));
                    let draining_delay =
                        draining_gop.next_drain_delay(wait_now, effective_drain_bps);
                    let wakeup_delay = match (active_delay, draining_delay) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                    let sleep_for = wakeup_delay
                        .map_or(FIRST_IDR_WAIT_POLL, |delay| delay.min(FIRST_IDR_WAIT_POLL))
                        .max(Duration::from_millis(1));
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        _ = route.wait_epoch_change(epoch) => continue,
                        _ = wait_for_budget_pause(&mut budget_pause_rx, last_pause_generation) => continue,
                        _ = wake => continue,
                        _ = tokio::time::sleep(sleep_for) => continue,
                    }
                }
                SenderDeferredOutcome::Ready {
                    frame,
                    is_keepalive,
                } => next_entry = Some((frame, is_keepalive)),
            }
        }

        if next_entry.is_none() {
            if is_empty {
                let now_wait = Instant::now();
                let remind_delay = recovery.next_wakeup_delay(now_wait);
                let active_drain_delay = if first_idr_draining_now {
                    active_gop
                        .as_mut()
                        .and_then(|gop| gop.remaining_drain_delay(now_wait, effective_drain_bps))
                } else {
                    None
                };
                let draining_delay = draining_gop.next_drain_delay(now_wait, effective_drain_bps);
                let drain_delay = match (active_drain_delay, draining_delay) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let mut wakeup_delay = match (remind_delay, drain_delay) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if first_idr_draining_now && wakeup_delay.is_none() {
                    // 首帧流可能在判定与调度之间刚排空：短轮询回顶确认交付并释放待触发恢复需求。
                    wakeup_delay = Some(Duration::from_millis(1));
                }
                // 防死锁不变量：即使空队列且无任何交付回执到达，也按借债排空跨越背压阈值的时长主动回顶刷新，
                // 确保编码端背压能够在模拟借债自然排空后自动解除。
                if bp_handle.is_some() && debt_drain_lag > DEFAULT_VIDEO_BACKPRESSURE_LAG_THRESHOLD
                {
                    let bp_release_delay = debt_drain_lag
                        .saturating_sub(DEFAULT_VIDEO_BACKPRESSURE_LAG_THRESHOLD)
                        .max(Duration::from_millis(1));
                    wakeup_delay =
                        Some(wakeup_delay.map_or(bp_release_delay, |d| d.min(bp_release_delay)));
                }
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = route.wait_epoch_change(epoch) => continue,
                    _ = wait_for_budget_pause(&mut budget_pause_rx, last_pause_generation) => continue,
                    _ = wake => continue,
                    _ = wait_optional_delay(wakeup_delay), if wakeup_delay.is_some() => continue,
                }
            }

            let pop_now = Instant::now();
            let Some(outcome) = ({
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.dequeue_for_sender_if_generation(pop_now, last_pause_generation)
            }) else {
                // 取锁前已发生预算代次切换：不弹出任何帧，直接回顶部处理新代次。
                continue;
            };
            let _ = report_backlog_lag(&backlog, bp_handle.as_ref(), pop_now, effective_drain_bps);
            if outcome.chain_broken {
                park_active_gop(
                    &mut active_gop,
                    &mut draining_gop,
                    &backlog,
                    Instant::now(),
                    effective_drain_bps,
                    reset_code,
                );
                recovery.recover_from_queue_break(
                    true,
                    Instant::now(),
                    &shared_skip_flag,
                    &on_idr_needed,
                );
            }
            let Some((frame, is_keepalive)) = outcome.frame else {
                continue;
            };
            next_entry = Some((frame, is_keepalive));
        }

        let Some((frame, is_keepalive)) = next_entry else {
            continue;
        };
        let (frame, is_keepalive, keyframe_repairs_chain) = match recovery.handle_dequeued_frame(
            &backlog,
            frame,
            is_keepalive,
            Instant::now(),
            &shared_skip_flag,
            &on_idr_needed,
        ) {
            SenderFrameSelection::Ready {
                frame,
                is_keepalive,
                keyframe_repairs_chain,
            } => (frame, is_keepalive, keyframe_repairs_chain),
            SenderFrameSelection::Deferred | SenderFrameSelection::SkippedDelta => continue,
        };
        let is_keyframe = frame.is_keyframe();
        let Some(PreparedFrameWrite {
            header_bytes,
            budget,
            base_frame_bytes,
            had_pressure,
            latest_effective_drain_bps,
        }) = prepare_frame_for_write(
            &frame,
            is_keyframe,
            effective_drain_bps,
            PaceFrameCtx {
                route: &route,
                epoch,
                backlog: &backlog,
                bp_handle: bp_handle.as_ref(),
                preempt_notify: &preempt_notify,
                budget_pause_rx: &mut budget_pause_rx,
                last_pause_generation,
                feedback: feedback.as_ref(),
                active_slot_count: &active_slot_count,
                target_bitrate_kbps: &target_bitrate_kbps,
                active_gop: &mut active_gop,
                draining_gop: &mut draining_gop,
                recovery: &mut recovery,
                shared_skip_flag: &shared_skip_flag,
                on_idr_needed: &on_idr_needed,
                shutdown: &shutdown,
                reset_code,
                confirmed_seq,
                resolved,
                drain_rate_bps,
                budget_bytes,
            },
        )
        .await
        else {
            continue;
        };

        match open_and_write_frame(
            &frame,
            FrameWriteMeta {
                header_bytes,
                budget,
                base_frame_bytes,
                is_keyframe,
                is_keepalive,
                keyframe_repairs_chain,
                had_pressure,
                latest_effective_drain_bps,
            },
            FrameWriteCtx {
                route: &route,
                epoch,
                conn: &conn,
                backlog: &backlog,
                bp_handle: bp_handle.as_ref(),
                preempt_notify: &preempt_notify,
                budget_pause_rx: &mut budget_pause_rx,
                last_pause_generation,
                feedback: feedback.as_ref(),
                active_gop: &mut active_gop,
                draining_gop: &mut draining_gop,
                recovery: &mut recovery,
                shared_skip_flag: &shared_skip_flag,
                on_idr_needed: &on_idr_needed,
                shutdown: &shutdown,
                reset_code,
                header_ring: &mut header_ring,
            },
        )
        .await
        {
            WriteStepOutcome::Continue => {}
            WriteStepOutcome::Break => break,
        }
    }

    if let Some(old) = active_gop.take() {
        old.reset_corrupted(reset_code);
    }
    draining_gop.reset_on_shutdown(reset_code);
    if let Some(ref bp) = bp_handle {
        bp.report_lag(Duration::ZERO);
    }
}

#[cfg(test)]
mod tests;
