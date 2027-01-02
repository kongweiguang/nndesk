//! Plane 2 单帧打开 Uni-Stream、向量化 `write_chunks`（零拷贝 `header_ring` + `payload`）与写入结果结算。
//!
//! 设计原因（P3）：
//! - 复用 `header_ring: BytesMut` 合并前导块（28B）与帧头（28B），稳态 `0` 堆分配；
//! - 单次向量化 `write_chunks(&mut [header_chunk, frame.payload.clone()])` 合并原先 2~3 次 `write_all().await`。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::AtomicBool,
    },
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use iroh::endpoint::{Connection, VarInt};
use std::sync::atomic::{AtomicU32, AtomicUsize};
use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    multiplexer_sidecar::MediaRoute,
    video_display_hub::DisplaySlotBackpressureHandle,
    video_gop_stream::{
        ActiveGopStream, DrainingGopSlot, mark_mid_write_reset_in_backlog,
        mark_prewrite_drop_in_backlog, park_active_gop, report_backlog_lag,
    },
    video_idr_demand::{
        IdrNeededCallback, VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write,
    },
    video_queue::{QueuedVideoFrame, VideoFrameBacklog},
    video_sender::run_video_sender_with_slot_and_feedback,
    video_sender_budget::{
        BudgetPauseState, SenderFeedbackHandle, SenderOperationOutcome, SenderSlotHooks,
        reset_active_gop_for_budget_pause, run_until_sender_interrupt, sample_send_pressure,
    },
    video_sender_recovery::SenderRecoveryCoordinator,
};

pub(crate) const VIDEO_KEYFRAME_PRIORITY: i32 = 50;
pub(crate) const VIDEO_DELTA_PRIORITY: i32 = 30;

/// 单帧写步骤控制流返回值，替代巨型主循环里的隐式 `continue` / `break`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WriteStepOutcome {
    Continue,
    Break,
}

/// 打包前导块/帧头至复用 `BytesMut` 环形缓冲并冻结为 `Bytes`，稳态避免逐帧堆分配。
#[inline]
pub(crate) fn pack_header_chunk(
    ring: &mut BytesMut,
    epoch: u64,
    needs_epoch_prefix: bool,
    header_bytes: &[u8; VIDEO_FRAME_HEADER_SIZE],
) -> Bytes {
    let header_len = if needs_epoch_prefix {
        VIDEO_FRAME_HEADER_SIZE * 2
    } else {
        VIDEO_FRAME_HEADER_SIZE
    };
    ring.reserve(header_len);
    if needs_epoch_prefix {
        ring.extend_from_slice(&crate::video_epoch::prefix(epoch));
    }
    ring.extend_from_slice(header_bytes);
    ring.split_to(header_len).freeze()
}

/// 单帧打开流与向量化写入所需的共享上下文。
pub(crate) struct FrameWriteCtx<'a> {
    pub(crate) route: &'a MediaRoute,
    pub(crate) epoch: u64,
    pub(crate) conn: &'a crate::quic_adapter::QuicConn,
    pub(crate) backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub(crate) bp_handle: Option<&'a Arc<DisplaySlotBackpressureHandle>>,
    pub(crate) preempt_notify: &'a Arc<Notify>,
    pub(crate) budget_pause_rx: &'a mut watch::Receiver<BudgetPauseState>,
    pub(crate) last_pause_generation: u64,
    pub(crate) feedback: Option<&'a SenderFeedbackHandle>,
    pub(crate) active_gop: &'a mut Option<ActiveGopStream>,
    pub(crate) draining_gop: &'a mut DrainingGopSlot,
    pub(crate) recovery: &'a mut SenderRecoveryCoordinator,
    pub(crate) shared_skip_flag: &'a Arc<AtomicBool>,
    pub(crate) on_idr_needed: &'a IdrNeededCallback,
    pub(crate) shutdown: &'a CancellationToken,
    pub(crate) reset_code: VarInt,
    pub(crate) header_ring: &'a mut BytesMut,
}

/// 待写视频帧的元信息快照。
pub(crate) struct FrameWriteMeta {
    pub(crate) header_bytes: [u8; VIDEO_FRAME_HEADER_SIZE],
    pub(crate) budget: Duration,
    pub(crate) base_frame_bytes: usize,
    pub(crate) is_keyframe: bool,
    pub(crate) is_keepalive: bool,
    pub(crate) keyframe_repairs_chain: bool,
    pub(crate) had_pressure: bool,
    pub(crate) latest_effective_drain_bps: u64,
}

/// 打开（或复用）活跃 GoP 流并执行单次向量化 `write_chunks` 写入，结算拥塞借债与恢复状态机。
pub(crate) async fn open_and_write_frame(
    frame: &QueuedVideoFrame,
    meta: FrameWriteMeta,
    ctx: FrameWriteCtx<'_>,
) -> WriteStepOutcome {
    let FrameWriteMeta {
        header_bytes,
        budget,
        base_frame_bytes,
        is_keyframe,
        is_keepalive,
        keyframe_repairs_chain,
        mut had_pressure,
        latest_effective_drain_bps,
    } = meta;
    let FrameWriteCtx {
        route,
        epoch,
        conn,
        backlog,
        bp_handle,
        preempt_notify,
        budget_pause_rx,
        last_pause_generation,
        feedback,
        active_gop,
        draining_gop,
        recovery,
        shared_skip_flag,
        on_idr_needed,
        shutdown,
        reset_code,
        header_ring,
    } = ctx;

    let open_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
    if open_budget.is_zero() {
        let expire_now = Instant::now();
        let expire_confirmed = feedback.and_then(SenderFeedbackHandle::confirmed_frame_seq);
        draining_gop.reconcile_confirmed_seq(
            expire_confirmed,
            expire_now,
            latest_effective_drain_bps,
        );
        if let Some(gop) = active_gop.as_mut() {
            gop.reconcile_confirmed_seq(expire_confirmed, expire_now, latest_effective_drain_bps);
        }
        park_active_gop(
            active_gop,
            draining_gop,
            backlog,
            expire_now,
            latest_effective_drain_bps,
            reset_code,
        );
        let superseded_by_idr = mark_prewrite_drop_in_backlog(backlog, is_keyframe);
        if !superseded_by_idr {
            recovery.note_gop_broken(expire_now, shared_skip_flag, on_idr_needed);
        }
        let _ = report_backlog_lag(backlog, bp_handle, expire_now, latest_effective_drain_bps);
        return WriteStepOutcome::Continue;
    }

    let needs_epoch_prefix = active_gop.is_none() && epoch != 0;
    let wire_frame_bytes = base_frame_bytes.saturating_add(if needs_epoch_prefix {
        VIDEO_FRAME_HEADER_SIZE
    } else {
        0
    });
    if active_gop.is_none() {
        let open_res = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return WriteStepOutcome::Break,
            outcome = run_until_sender_interrupt(
                route,
                epoch,
                budget_pause_rx,
                last_pause_generation,
                tokio::time::timeout(open_budget, conn.open_uni()),
            ) => match outcome {
                SenderOperationOutcome::BudgetPaused => {
                    reset_active_gop_for_budget_pause(active_gop, backlog, reset_code, is_keyframe);
                    return WriteStepOutcome::Continue;
                }
                SenderOperationOutcome::RouteChanged => return WriteStepOutcome::Continue,
                SenderOperationOutcome::Completed(res) => res,
            },
        };
        let send = match open_res {
            Ok(Ok(stream)) => stream.into_inner(),
            Ok(Err(err)) => {
                if matches!(conn, crate::quic_adapter::QuicConn::Noq(_)) {
                    return WriteStepOutcome::Continue;
                }
                debug!(error = %err, "打开 Plane 2 视频 GoP Uni-Stream 失败，退出发送循环");
                return WriteStepOutcome::Break;
            }
            Err(_) => {
                let superseded_by_idr = mark_prewrite_drop_in_backlog(backlog, is_keyframe);
                if !superseded_by_idr {
                    recovery.note_gop_broken(Instant::now(), shared_skip_flag, on_idr_needed);
                }
                let _ = report_backlog_lag(
                    backlog,
                    bp_handle,
                    Instant::now(),
                    latest_effective_drain_bps,
                );
                return WriteStepOutcome::Continue;
            }
        };
        let priority = if is_keyframe {
            VIDEO_KEYFRAME_PRIORITY
        } else {
            VIDEO_DELTA_PRIORITY
        };
        let _ = send.set_priority(priority);
        *active_gop = Some(ActiveGopStream::new(send, Instant::now()));
    }

    had_pressure |= sample_send_pressure(
        backlog,
        active_gop.as_ref(),
        Instant::now(),
        latest_effective_drain_bps,
    );
    let write_budget = budget
        .saturating_sub(frame.enqueued_at.elapsed())
        .max(Duration::from_millis(1));
    let write_branch = {
        let Some(gop) = active_gop.as_mut() else {
            return WriteStepOutcome::Continue;
        };
        let guard = VideoWriteGuard {
            budget: write_budget,
            is_keyframe,
            backlog,
            preempt_notify,
            shutdown,
        };
        let send = &mut gop.send;
        // 单次向量化 write_chunks 合并前导块/帧头（复用 header_ring 零分配）与零拷贝 payload（P3）。
        let header_chunk = pack_header_chunk(header_ring, epoch, needs_epoch_prefix, &header_bytes);
        let mut chunks = [header_chunk, frame.payload.clone()];
        let write_fut = send.write_all_chunks(&mut chunks);
        run_until_sender_interrupt(
            route,
            epoch,
            budget_pause_rx,
            last_pause_generation,
            execute_guarded_video_write(write_fut, guard, |err| {
                matches!(err, iroh::endpoint::WriteError::ConnectionLost(_))
            }),
        )
        .await
    };
    let write_outcome = match write_branch {
        SenderOperationOutcome::BudgetPaused => {
            reset_active_gop_for_budget_pause(active_gop, backlog, reset_code, is_keyframe);
            return WriteStepOutcome::Continue;
        }
        SenderOperationOutcome::RouteChanged => {
            if let Some(corrupted) = active_gop.take() {
                corrupted.reset_corrupted(reset_code);
            }
            return WriteStepOutcome::Continue;
        }
        SenderOperationOutcome::Completed(outcome) => outcome,
    };

    let finish_now = Instant::now();
    match write_outcome {
        VideoWriteOutcome::Sent => {
            let updated_debt = if let Some(gop) = active_gop.as_mut() {
                gop.record_written_with_seq(
                    wire_frame_bytes,
                    is_keyframe,
                    Some(frame.header.frame_seq),
                    finish_now,
                    latest_effective_drain_bps,
                );
                gop.estimator
                    .estimated_unsent_bytes(finish_now, latest_effective_drain_bps)
            } else {
                0
            };
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .set_outstanding_debt_bytes(updated_debt);
            if let Some(fb) = feedback {
                if is_keepalive {
                    fb.note_keepalive_frame(frame.header.frame_seq);
                }
                fb.note_sent_frame(wire_frame_bytes, had_pressure);
            }
            recovery.record_frame_write_success(
                backlog,
                is_keyframe,
                is_keepalive,
                keyframe_repairs_chain,
                shared_skip_flag,
            );
        }
        VideoWriteOutcome::Reset => {
            if let Some(corrupted) = active_gop.take() {
                corrupted.reset_corrupted(reset_code);
            }
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .abort_first_idr_stream_drain();
            let superseded_by_idr = mark_mid_write_reset_in_backlog(backlog, is_keyframe);
            if !superseded_by_idr {
                recovery.note_gop_broken(finish_now, shared_skip_flag, on_idr_needed);
            }
        }
        VideoWriteOutcome::ConnectionClosed => {
            if let Some(old) = active_gop.take() {
                old.reset_corrupted(reset_code);
            }
            if matches!(conn, crate::quic_adapter::QuicConn::Noq(_)) {
                return WriteStepOutcome::Continue;
            }
            return WriteStepOutcome::Break;
        }
    }
    let _ = report_backlog_lag(backlog, bp_handle, finish_now, latest_effective_drain_bps);
    WriteStepOutcome::Continue
}

/// 内部视频发送主循环运行上下文，聚合路由、队列、通知、槽位钩子与交付反馈句柄。
pub(crate) struct VideoSenderRunConfig {
    pub(crate) route: MediaRoute,
    pub(crate) backlog: Arc<StdMutex<VideoFrameBacklog>>,
    pub(crate) video_notify: Arc<Notify>,
    pub(crate) preempt_notify: Arc<Notify>,
    pub(crate) on_idr_needed: IdrNeededCallback,
    pub(crate) hooks: SenderSlotHooks,
    pub(crate) feedback: Option<SenderFeedbackHandle>,
    pub(crate) shutdown: CancellationToken,
}

/// 后台 Plane 2 视频帧 GoP 保序发送循环（支持外部注入无耦合 `on_idr_needed` 自愈回调）。
pub async fn run_video_sender(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    shutdown: CancellationToken,
) {
    let (_budget_pause_tx, budget_pause_rx) = watch::channel(BudgetPauseState::default());
    let hooks = SenderSlotHooks {
        shared_skip_flag: Arc::new(AtomicBool::new(false)),
        bp_handle: None,
        active_slot_count: Arc::new(AtomicUsize::new(1)),
        target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
        budget_pause_rx,
    };
    run_video_sender_with_slot(
        MediaRoute::new(conn),
        backlog,
        video_notify,
        preempt_notify,
        on_idr_needed,
        hooks,
        shutdown,
    )
    .await;
}

/// 运行独立 Plane 2 发送槽并消费共享的交付反馈句柄。
pub async fn run_video_sender_with_feedback(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    feedback: SenderFeedbackHandle,
    shutdown: CancellationToken,
) {
    let (_budget_pause_tx, budget_pause_rx) = watch::channel(BudgetPauseState::default());
    let hooks = SenderSlotHooks {
        shared_skip_flag: Arc::new(AtomicBool::new(false)),
        bp_handle: None,
        active_slot_count: Arc::new(AtomicUsize::new(1)),
        target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
        budget_pause_rx,
    };
    run_video_sender_with_slot_and_feedback(VideoSenderRunConfig {
        route: MediaRoute::new(conn),
        backlog,
        video_notify,
        preempt_notify,
        on_idr_needed,
        hooks,
        feedback: Some(feedback),
        shutdown,
    })
    .await;
}

/// 启动带屏幕槽位背压上报与单槽 `draining_gop` 保活的发送主循环（无反馈句柄）。
pub(crate) async fn run_video_sender_with_slot(
    route: MediaRoute,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    hooks: SenderSlotHooks,
    shutdown: CancellationToken,
) {
    run_video_sender_with_slot_and_feedback(VideoSenderRunConfig {
        route,
        backlog,
        video_notify,
        preempt_notify,
        on_idr_needed,
        hooks,
        feedback: None,
        shutdown,
    })
    .await;
}
