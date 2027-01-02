//! Plane 2 视频 GoP 保序 Uni-Stream 接收引擎：监管入站子流读取任务，把完整帧按单调 `stream_id` 送入
//! 按屏分槽的 `IncomingVideoQueue`，在首帧半截 Reset 时抢救已到达字节中的 `display_id` 归因，
//! 并自动过滤已被新一代 GoP 关键帧接替的 `draining_gop` 陈旧流重置信号。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};

use crate::quic_adapter::QuicConn;
use iroh::endpoint::{ReadError, RecvStream, VarInt};
use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_protocol::{
    DatagramPacket, FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader,
};
use tokio::{sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

use crate::video_delivery_feedback::DELIVERY_FEEDBACK_EMIT_INTERVAL;
pub use crate::video_delivery_feedback::{DeliveryFeedbackSample, VideoDeliveryFeedbackTracker};
pub use crate::video_idr_demand::is_read_exact_stream_reset;
pub use crate::video_incoming_queue::{
    IncomingVideoQueue, MAX_BUFFERED_FRAMES_PER_DISPLAY, MAX_TRACKED_DISPLAYS, VideoRecvEvent,
};
use crate::{
    video_idr_demand::wait_optional_delay,
    video_queue::VideoFrameBacklog,
    video_sender::{IdrNeededCallback, STILL_REFINEMENT_RESET_ERROR_CODE, VIDEO_RESET_ERROR_CODE},
};

/// 接收端周期回传 `DatagramPacket::VideoDeliveryFeedback` 的解耦发送回调签名。
pub type DeliveryFeedbackCallback = Arc<dyn Fn(DatagramPacket) + Send + Sync>;

const MAX_CONCURRENT_VIDEO_RECEIVERS: usize = 16;

pub use crate::video_receiver_header::{VideoGopStreamOutcome, salvage_partial_header_attribution};
use crate::video_receiver_header::{HeaderReadResult, read_header_preserving_prefix};

/// Plane 2 视频接收循环的交付反馈上下文，收拢协商门禁、回传回调与多屏追踪状态。
pub struct VideoReceiverFeedbackConfig {
    pub delivery_feedback_enabled: Arc<AtomicBool>,
    pub on_delivery_feedback: Option<DeliveryFeedbackCallback>,
    pub feedback_tracker: Arc<StdMutex<VideoDeliveryFeedbackTracker>>,
}

impl Default for VideoReceiverFeedbackConfig {
    fn default() -> Self {
        Self {
            delivery_feedback_enabled: Arc::new(AtomicBool::new(false)),
            on_delivery_feedback: None,
            feedback_tracker: Arc::new(StdMutex::new(VideoDeliveryFeedbackTracker::new())),
        }
    }
}

/// 后台 Plane 2 视频帧接收循环：通过 `JoinSet` 监管所有入站 Uni-Stream 读取任务，
/// 在检测到未被新关键帧覆盖的有效 `StreamReset` 时即时通知，并按 `500ms` 周期催促自愈。
pub async fn run_video_receiver(
    conn: QuicConn,
    epoch: Arc<std::sync::atomic::AtomicU64>,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    on_stream_reset: IdrNeededCallback,
    shutdown: CancellationToken,
) {
    run_video_receiver_with_feedback(
        conn,
        epoch,
        incoming_video,
        backlog,
        on_stream_reset,
        VideoReceiverFeedbackConfig::default(),
        shutdown,
    )
    .await;
}

/// 支持按 `FEAT_VIDEO_DELIVERY_FEEDBACK` 双边协商门禁回传 29 字节 `VideoDeliveryFeedback` 的接收主循环。
///
/// 设计约束：只有 `delivery_feedback_enabled == true` 且非零 `route_epoch` 已建立时才产出反馈包。
pub async fn run_video_receiver_with_feedback(
    conn: QuicConn,
    epoch: Arc<std::sync::atomic::AtomicU64>,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    on_stream_reset: IdrNeededCallback,
    feedback_config: VideoReceiverFeedbackConfig,
    shutdown: CancellationToken,
) {
    let VideoReceiverFeedbackConfig {
        delivery_feedback_enabled,
        on_delivery_feedback,
        feedback_tracker,
    } = feedback_config;
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_VIDEO_RECEIVERS));
    let mut active_readers = JoinSet::new();

    loop {
        let queue_wake = incoming_video.notified();
        tokio::pin!(queue_wake);
        queue_wake.as_mut().enable();
        let reminder_delay = incoming_video.next_reset_reminder_delay(std::time::Instant::now());
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            Some(_) = active_readers.join_next(), if !active_readers.is_empty() => continue,
            _ = wait_optional_delay(reminder_delay), if reminder_delay.is_some() => {
                if incoming_video.poll_reset_reminder(std::time::Instant::now()) {
                    on_stream_reset();
                }
                continue;
            }
            _ = &mut queue_wake, if reminder_delay.is_none() => continue,
            res = conn.accept_uni() => res,
        };
        let recv = match accepted {
            Ok(stream) => stream,
            Err(err) => {
                debug!(error = %err, "Plane 2 视频 Uni-Stream 接收循环退出");
                break;
            }
        };

        let permit = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = Arc::clone(&permits).acquire_owned() => match res {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };

        let mut stream_seq = recv.stream_index() & crate::video_epoch::STREAM_MASK;
        let mut stream_generation = None;
        let permitted = epoch.clone();
        let queue = Arc::clone(&incoming_video);
        let metrics_backlog = Arc::clone(&backlog);
        let reset_cb = Arc::clone(&on_stream_reset);
        let fb_tracker = Arc::clone(&feedback_tracker);
        let fb_enabled = Arc::clone(&delivery_feedback_enabled);
        let fb_cb = on_delivery_feedback.clone();
        let cancel = shutdown.clone();
        active_readers.spawn(async move {
            let _permit = permit;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                outcome = read_namespaced_stream(
                    recv.into_inner(),
                    &mut stream_seq,
                    &mut stream_generation,
                    Some(permitted.as_ref()),
                    Arc::clone(&queue),
                    metrics_backlog,
                    Some((Arc::clone(&fb_tracker), fb_enabled, fb_cb)),
                ) => {
                    if let VideoGopStreamOutcome::StreamReset {
                        display_id,
                        partial_frame_seq,
                    } = outcome {
                        let mut tracker = fb_tracker
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let generation = stream_generation.unwrap_or(0);
                        if permitted.load(Ordering::Acquire) != generation {
                            return;
                        }
                        if let Some(display_id) = display_id {
                            let (_, reset, victim) = tracker.prepare_display(
                                generation,
                                display_id,
                                std::time::Instant::now(),
                            );
                            if let Some(victim) = victim {
                                queue.release_display(victim);
                            }
                            if reset {
                                queue.release_display(display_id);
                            }
                        }
                        let notify = queue.record_stream_reset_from_stream(
                            Some(stream_seq),
                            display_id,
                            partial_frame_seq,
                        );
                        drop(tracker);
                        if notify {
                            reset_cb();
                        }
                    }
                }
            }
        });
    }

    active_readers.abort_all();
    while active_readers.join_next().await.is_some() {}
    if matches!(conn, QuicConn::Iroh(_)) {
        incoming_video.close();
    }
}

/// 读取单条入站视频 GoP Uni-Stream：按 QUIC 单调流序号送入 `IncomingVideoQueue`，
/// 确保 `draining_gop` 晚于新 IDR 到达的迟到旧帧被严密丢弃，并在 `Reset` 时精确回传屏幕与序号上下文。
pub async fn read_video_gop_stream(
    recv: RecvStream,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
) -> VideoGopStreamOutcome {
    let mut stream_seq = recv.id().index();
    let mut stream_generation = None;
    read_namespaced_stream(
        recv,
        &mut stream_seq,
        &mut stream_generation,
        None,
        incoming_video,
        backlog,
        None,
    )
    .await
}

type StreamFeedbackHook = (
    Arc<StdMutex<VideoDeliveryFeedbackTracker>>,
    Arc<AtomicBool>,
    Option<DeliveryFeedbackCallback>,
);

/// 两条认证连接共享对端发送代次，只由合法前导推进，独立于本端发送路径。
async fn read_namespaced_stream(
    mut recv: RecvStream,
    stream_seq: &mut u64,
    stream_generation: &mut Option<u64>,
    permitted: Option<&std::sync::atomic::AtomicU64>,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    feedback: Option<StreamFeedbackHook>,
) -> VideoGopStreamOutcome {
    let mut last_display_id: Option<u16> = None;
    let mut last_frame_seq: Option<u64> = None;
    loop {
        let header_buf = match read_header_preserving_prefix(&mut recv).await {
            HeaderReadResult::Complete(buf) => buf,
            HeaderReadResult::CleanEof
            | HeaderReadResult::ConnectionLost
            | HeaderReadResult::LosslessStillAborted => {
                trace!("入站视频 GoP/静帧 Uni-Stream 正常结束或被抢占静默丢弃");
                return VideoGopStreamOutcome::Completed;
            }
            HeaderReadResult::ResetOrTruncated {
                salvaged_display_id,
                salvaged_seq,
            } => {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_received_reset();
                trace!("入站视频 GoP Uni-Stream 在帧头阶段被 reset 或半截中断");
                return VideoGopStreamOutcome::StreamReset {
                    display_id: salvaged_display_id.or(last_display_id),
                    partial_frame_seq: salvaged_seq.or(last_frame_seq),
                };
            }
        };

        if last_frame_seq.is_none()
            && *stream_seq <= crate::video_epoch::STREAM_MASK
            && let Some(limit) = permitted
            && let Some(wire_epoch) = crate::video_epoch::decode(&header_buf)
        {
            // 与帧提交、显示槽退订共用锁，确保代际发布不会穿过一次反馈提交。
            let generation = if let Some((tracker, _, _)) = feedback.as_ref() {
                tracker
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .accept_prefix(limit, wire_epoch as u16)
            } else {
                crate::video_epoch::advance_received_generation(limit, wire_epoch as u16)
            };
            let Some(generation) = generation else {
                return VideoGopStreamOutcome::Completed;
            };
            *stream_generation = Some(generation);
            *stream_seq |= wire_epoch << 48;
            continue;
        }
        let frame_generation = stream_generation.unwrap_or(0);
        if permitted.is_some_and(|limit| limit.load(Ordering::Acquire) != frame_generation) {
            return VideoGopStreamOutcome::Completed;
        }
        let header = match VideoFrameHeader::decode(&header_buf) {
            Ok(header) => header,
            Err(err) => {
                warn!(error = %err, "收到非法 Plane 2 视频帧头，已丢弃该子流");
                let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_ERROR_CODE));
                return VideoGopStreamOutcome::InvalidHeader;
            }
        };
        let is_lossless_still = header
            .frame_flags()
            .is_ok_and(FrameFlags::is_lossless_still);
        if is_lossless_still {
            // 非参考无损静帧独立子流：遇 Reset 静默丢弃半帧，绝不上报 `StreamReset` 误发 `RequestIdr`，
            // 也不污染 GoP `stream_id` 水位或 `VideoDeliveryFeedback`。
            // 按需增量读取（初始容量封顶 64 KiB），阻断恶意假头诱发瞬时 32 MiB OOM（#18.1）。
            let payload = match crate::slab_pool::read_exact_incremental_vec(
                &mut recv,
                &[],
                header.payload_len as usize,
            )
            .await
            {
                Ok(bytes) => bytes,
                Err(_) => {
                    trace!(
                        frame_seq = header.frame_seq,
                        display_id = header.display_id,
                        "LOSSLESS_STILL 子流载荷被抢占或中断，已静默丢弃"
                    );
                    return VideoGopStreamOutcome::Completed;
                }
            };
            if permitted.is_some_and(|limit| limit.load(Ordering::Acquire) != frame_generation) {
                return VideoGopStreamOutcome::Completed;
            }
            incoming_video.push_lossless_still(IncomingVideoFrame { header, payload });
            return VideoGopStreamOutcome::Completed;
        }
        last_display_id = Some(header.display_id);
        last_frame_seq = Some(header.frame_seq);

        let stream_identity = *stream_seq;
        let incarnation = if let Some((ref tracker, _, _)) = feedback {
            let mut guard = tracker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if permitted.is_some_and(|limit| limit.load(Ordering::Acquire) != frame_generation) {
                return VideoGopStreamOutcome::Completed;
            }
            let (incarnation, reset, victim) = guard.prepare_display(
                frame_generation,
                header.display_id,
                std::time::Instant::now(),
            );
            if let Some(victim) = victim {
                incoming_video.release_display(victim);
            }
            if reset {
                incoming_video.release_display(header.display_id);
            }
            Some(incarnation)
        } else {
            None
        };

        // 按需增量读取载荷（初始容量封顶 64 KiB），防止 16 路并发假头触发 512 MiB OOM（#18.1）。
        let payload = match crate::slab_pool::read_exact_incremental_vec(
            &mut recv,
            &[],
            header.payload_len as usize,
        )
        .await
        {
            Ok(bytes) => bytes,
            Err(err) => {
                let err: iroh::endpoint::ReadExactError = err.into();
                if matches!(
                    err,
                    iroh::endpoint::ReadExactError::ReadError(ReadError::Reset(code))
                        if code == VarInt::from_u32(STILL_REFINEMENT_RESET_ERROR_CODE)
                ) {
                    return VideoGopStreamOutcome::Completed;
                }
                if is_read_exact_stream_reset(&err, false) {
                    backlog
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .record_received_reset();
                    trace!(
                        frame_seq = header.frame_seq,
                        error = ?err,
                        "入站视频 GoP Uni-Stream 在载荷阶段被 reset 或半截断开"
                    );
                    return VideoGopStreamOutcome::StreamReset {
                        display_id: Some(header.display_id),
                        partial_frame_seq: Some(header.frame_seq),
                    };
                }
                return VideoGopStreamOutcome::Completed;
            }
        };

        let wire_bytes = VIDEO_FRAME_HEADER_SIZE.saturating_add(payload.len());
        let frame_seq = header.frame_seq;
        let display_id = header.display_id;
        let keyframe = (header.flags & FrameFlags::KEY_FRAME) != 0;
        if let Some((ref tracker, ref enabled, ref callback)) = feedback {
            let now = std::time::Instant::now();
            let ready = {
                let mut guard = tracker
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(incarnation_id) = incarnation else {
                    return VideoGopStreamOutcome::Completed;
                };
                if permitted.is_some_and(|limit| limit.load(Ordering::Acquire) != frame_generation)
                    || !guard.accept_stream_frame(
                        display_id,
                        frame_generation,
                        incarnation_id,
                        stream_identity & crate::video_epoch::STREAM_MASK,
                        keyframe,
                        now,
                    )
                {
                    return VideoGopStreamOutcome::Completed;
                }
                incoming_video.push_from_stream(
                    Some(stream_identity),
                    IncomingVideoFrame { header, payload },
                );
                if enabled.load(Ordering::Acquire) && callback.is_some() {
                    let wire_epoch = guard.wire_epoch(frame_generation);
                    guard.record_received_frame(wire_epoch, display_id, frame_seq, wire_bytes, now);
                    // 关键帧绕过 100ms 节流立即回传交付回执，使发送端在 4K IDR 落地后立即核销借债。
                    let emit_interval = if keyframe {
                        std::time::Duration::ZERO
                    } else {
                        DELIVERY_FEEDBACK_EMIT_INTERVAL
                    };
                    guard.poll_ready_samples(true, emit_interval, now)
                } else {
                    Vec::new()
                }
            };
            if let Some(cb) = callback {
                for sample in ready {
                    if let Some(pkt) = sample.into_datagram() {
                        cb(pkt);
                    }
                }
            }
        } else {
            incoming_video.push_from_stream(
                Some(stream_identity),
                IncomingVideoFrame { header, payload },
            );
        }
    }
}
