//! Plane 2 非参考 `LOSSLESS_STILL` 无损静帧独立短命 QUIC Uni-Stream 发送辅助模块。
//!
//! 设计原因与约束：
//! - 严禁混入 `active_gop` 流，避免被新运动帧抢占时破坏 GoP 参考链或触发 `note_gop_broken` / `RequestIdr`；
//! - 发送前及每个 64 KiB 载荷分块期间监听新运动帧入队信号：一旦检测到运动帧立即 `reset()` 中止当前短命流；
//! - 尚未写出任何字节前被抢占时直接丢弃 `SendStream`（产生干净 EOF，不触发无归属 `StreamReset`）；
//! - 实际写出的字节正常计入拥塞反馈预算（`SenderFeedbackHandle::note_sent_frame`）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use iroh::endpoint::VarInt;
use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tracing::trace;

use crate::{
    multiplexer_sidecar::MediaRoute,
    video_queue::{QueuedVideoFrame, VideoFrameBacklog},
    video_sender::{
        BudgetPauseState, SenderFeedbackHandle, SenderOperationOutcome, VIDEO_DELTA_PRIORITY,
        run_until_sender_interrupt,
    },
};

const STILL_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STILL_STREAM_PRIORITY: i32 = VIDEO_DELTA_PRIORITY - 1;

/// 确保任何提前返回路径都会清除 `VideoFrameBacklog::still_in_flight` 标志的 RAII 守卫。
struct StillInFlightGuard<'a>(&'a Arc<StdMutex<VideoFrameBacklog>>);

impl Drop for StillInFlightGuard<'_> {
    /// 退出短命静帧发送时立即复位在途抢占标记。
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_still_in_flight(false);
    }
}

pub(crate) struct LosslessStillSendCtx<'a> {
    pub(crate) route: &'a MediaRoute,
    pub(crate) epoch: u64,
    pub(crate) backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub(crate) preempt_notify: &'a Arc<Notify>,
    pub(crate) budget_pause_rx: &'a mut watch::Receiver<BudgetPauseState>,
    pub(crate) last_pause_generation: u64,
    pub(crate) feedback: Option<&'a SenderFeedbackHandle>,
    pub(crate) had_pressure: bool,
    pub(crate) reset_code: VarInt,
    pub(crate) shutdown: &'a CancellationToken,
}

/// 在独立短命 QUIC Uni-Stream 上发送单帧 `LOSSLESS_STILL` 无损静帧（携带当前 `video_epoch` 前导）。
///
/// 绝不修改 `active_gop`、`draining_gop` 或调用 `note_gop_broken`；抢占时立即 `reset()` 并计入已发字节。
pub(crate) async fn send_lossless_still_stream(
    frame: &QueuedVideoFrame,
    header_bytes: [u8; VIDEO_FRAME_HEADER_SIZE],
    budget: Duration,
    ctx: LosslessStillSendCtx<'_>,
) {
    let has_motion = ctx
        .backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .has_pending_motion_or_keyframe();
    if has_motion {
        return;
    }
    let open_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
    if open_budget.is_zero() {
        return;
    }
    ctx.backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .set_still_in_flight(true);
    let _in_flight_guard = StillInFlightGuard(ctx.backlog);

    let (_, conn) = ctx.route.snapshot();
    let open_res = tokio::select! {
        biased;
        _ = ctx.shutdown.cancelled() => return,
        outcome = run_until_sender_interrupt(
            ctx.route,
            ctx.epoch,
            ctx.budget_pause_rx,
            ctx.last_pause_generation,
            tokio::time::timeout(open_budget, conn.open_uni()),
        ) => match outcome {
            SenderOperationOutcome::Completed(res) => res,
            SenderOperationOutcome::RouteChanged | SenderOperationOutcome::BudgetPaused => return,
        },
    };
    let mut send = match open_res {
        Ok(Ok(stream)) => stream.into_inner(),
        Ok(Err(_)) | Err(_) => return,
    };
    let _ = send.set_priority(STILL_STREAM_PRIORITY);

    let mut bytes_written = 0usize;
    let mut aborted = false;

    let write_outcome = {
        let write_fut = write_still_chunks_preemptible(
            &mut send,
            ctx.epoch,
            &header_bytes,
            &frame.payload,
            frame.enqueued_at,
            budget,
            ctx.backlog,
            ctx.preempt_notify,
            ctx.shutdown,
            &mut bytes_written,
        );
        run_until_sender_interrupt(
            ctx.route,
            ctx.epoch,
            ctx.budget_pause_rx,
            ctx.last_pause_generation,
            write_fut,
        )
        .await
    };

    match write_outcome {
        SenderOperationOutcome::Completed(true) => {
            let _ = send.finish();
        }
        SenderOperationOutcome::Completed(false)
        | SenderOperationOutcome::RouteChanged
        | SenderOperationOutcome::BudgetPaused => {
            aborted = true;
            if bytes_written > 0 {
                // 已写出字节后被新运动帧抢占或中断：立即 reset 中止短命流，接收端会静默忽略。
                let _ = send.reset(ctx.reset_code);
                trace!(
                    frame_seq = frame.header.frame_seq,
                    bytes_written, "LOSSLESS_STILL 短命流被抢占中止"
                );
            }
            // 未写出任何字节时直接 drop 流，不发无归属 RESET_STREAM。
        }
    }

    if bytes_written > 0
        && let Some(fb) = ctx.feedback
    {
        fb.note_sent_frame(bytes_written, ctx.had_pressure || aborted);
    }
}

/// 分块写入可选 `video_epoch` 前导、28B 帧头与 PNG 载荷；任意分块前/中若检测到新运动帧入队立即中止。
#[allow(clippy::too_many_arguments)]
async fn write_still_chunks_preemptible(
    send: &mut iroh::endpoint::SendStream,
    epoch: u64,
    header_bytes: &[u8; VIDEO_FRAME_HEADER_SIZE],
    payload: &[u8],
    enqueued_at: std::time::Instant,
    budget: Duration,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    preempt_notify: &Arc<Notify>,
    shutdown: &CancellationToken,
    bytes_written: &mut usize,
) -> bool {
    let mut write_slice = async |chunk: &[u8]| -> bool {
        let preempted = preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();
        let has_motion = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .has_pending_motion_or_keyframe();
        if has_motion {
            return false;
        }
        let remaining = budget.saturating_sub(enqueued_at.elapsed());
        if remaining.is_zero() {
            return false;
        }
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => false,
            _ = async {
                loop {
                    preempt_notify.notified().await;
                    let motion = backlog
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .has_pending_motion_or_keyframe();
                    if motion {
                        break;
                    }
                }
            } => false,
            res = tokio::time::timeout(remaining, send.write_all(chunk)) => match res {
                Ok(Ok(())) => {
                    *bytes_written = bytes_written.saturating_add(chunk.len());
                    true
                }
                _ => false,
            },
        }
    };

    if epoch != 0 {
        let prefix = crate::video_epoch::prefix(epoch);
        if !write_slice(&prefix).await {
            return false;
        }
    }
    if !write_slice(header_bytes).await {
        return false;
    }
    for chunk in payload.chunks(STILL_STREAM_CHUNK_BYTES) {
        if !write_slice(chunk).await {
            return false;
        }
    }
    true
}
