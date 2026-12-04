//! Plane 2 视频 GoP 保序 Uni-Stream 接收引擎、有界重排队列与 `StreamReset` 断链信号上报模块。
//!
//! 根因级防死锁保证：
//! - `read_video_gop_stream` 读到 `ReadError::Reset` 或在帧头/载荷中途遭遇半截 EOF（`FinishedEarly`）时，
//!   不再静默吞没返回空，而是显式返回 `VideoGopStreamOutcome::StreamReset`；
//! - 入站队列同步置位 `VideoRecvEvent::StreamReset` 唤醒接收泵并触发 `on_stream_reset` 回调，
//!   确保即使最后一帧关键帧在半途 Reset 且对端随后进入静置，主控端也能 0ms 立即发送 `RequestIdr` 自愈！
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use iroh::endpoint::{Connection, ReadError, ReadExactError, RecvStream, VarInt};
use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_protocol::{FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader};
use tokio::{
    sync::{Notify, Semaphore},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

use crate::{
    video_queue::VideoFrameBacklog,
    video_sender::{IdrNeededCallback, VIDEO_RESET_ERROR_CODE},
};

const MAX_CONCURRENT_VIDEO_RECEIVERS: usize = 16;
const MAX_BUFFERED_INCOMING_VIDEO_FRAMES: usize = 6;
/// 跨流（如新旧 GoP 切换或旧版对端）轻微乱序到达时的最大重排宽限（20ms）。
const INCOMING_REORDER_GRACE: Duration = Duration::from_millis(20);

/// 单条入站视频 GoP Uni-Stream 读取结束的显式分类结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoGopStreamOutcome {
    /// 对端在完整帧边界正常结束流（EOF）。
    Completed,
    /// 对端发送 `RESET_STREAM` 或在帧头/帧载荷读取中途半截断开，主控端需立即发送 `RequestIdr`。
    StreamReset {
        display_id: Option<u16>,
        partial_frame_seq: Option<u64>,
    },
    /// 收到非法帧头，本地主动拦截丢弃该子流。
    InvalidHeader,
}

/// 主控端从 Plane 2 视频队列消费的强类型接收事件，显式暴露 `StreamReset` 断链信号。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VideoRecvEvent {
    /// 一帧已通过重排校验的完整视频包。
    Frame(IncomingVideoFrame),
    /// 入站 GoP 视频流被对端 `reset()` 或半截截断，且队列尚无更新的 IDR 关键帧到达。
    StreamReset { display_id: Option<u16> },
}

struct BufferedIncomingFrame {
    frame: IncomingVideoFrame,
    arrived_at: Instant,
}

struct IncomingVideoState {
    frames: BTreeMap<u64, BufferedIncomingFrame>,
    last_delivered_seq: Option<u64>,
    pending_stream_reset: Option<Option<u16>>,
    closed: bool,
}

/// 接收端有界保序视频帧与 `StreamReset` 事件队列。
pub struct IncomingVideoQueue {
    state: StdMutex<IncomingVideoState>,
    notify: Notify,
}

impl IncomingVideoQueue {
    /// 创建空的有界入站视频帧队列。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(IncomingVideoState {
                frames: BTreeMap::new(),
                last_delivered_seq: None,
                pending_stream_reset: None,
                closed: false,
            }),
            notify: Notify::new(),
        })
    }

    /// 推入完整解码输入帧：新 IDR 清空旧帧及过时的 `StreamReset` 挂起信号、丢弃迟到旧序号、满队优先淘汰非关键帧。
    pub fn push(&self, frame: IncomingVideoFrame) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return;
        }
        let seq = frame.header.frame_seq;
        let is_keyframe = (frame.header.flags & FrameFlags::KEY_FRAME) != 0;
        if is_keyframe {
            // 新关键帧已抵达，自动消解此前旧 GoP 流的 StreamReset 告警，避免重复请求 IDR。
            state.pending_stream_reset = None;
            if state.last_delivered_seq.is_some_and(|last| seq <= last) {
                state.frames.clear();
                state.last_delivered_seq = None;
            } else {
                state.frames.retain(|existing_seq, _| *existing_seq >= seq);
            }
        } else if state.last_delivered_seq.is_some_and(|last| seq <= last) {
            trace!(
                frame_seq = seq,
                last_delivered = ?state.last_delivered_seq,
                "丢弃迟到乱序旧视频帧，避免污染解码器参考链"
            );
            return;
        }

        state.frames.insert(
            seq,
            BufferedIncomingFrame {
                frame,
                arrived_at: Instant::now(),
            },
        );

        while state.frames.len() > MAX_BUFFERED_INCOMING_VIDEO_FRAMES {
            let evict_seq = state
                .frames
                .iter()
                .find(|(_, entry)| (entry.frame.header.flags & FrameFlags::KEY_FRAME) == 0)
                .map(|(k, _)| *k)
                .or_else(|| state.frames.keys().next().copied());
            if let Some(evict_seq) = evict_seq {
                let _ = state.frames.remove(&evict_seq);
            } else {
                break;
            }
        }
        drop(state);
        self.notify.notify_waiters();
    }

    /// 记录一次入站视频 GoP 流被 `reset()` 或半截断开事件，若队列内尚无待交付 IDR 则立即唤醒接收方。
    pub fn record_stream_reset(&self, display_id: Option<u16>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return;
        }
        let has_ready_idr = state
            .frames
            .values()
            .any(|entry| (entry.frame.header.flags & FrameFlags::KEY_FRAME) != 0);
        if has_ready_idr {
            return;
        }
        state.pending_stream_reset = Some(display_id.or(state.pending_stream_reset.flatten()));
        drop(state);
        self.notify.notify_waiters();
    }

    /// 非阻塞原子取出挂起的 `StreamReset` 信号（供仅调用 `recv_video_frame` 的上层轮询补充观测）。
    pub fn take_stream_reset(&self) -> Option<Option<u16>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.pending_stream_reset.take()
    }

    /// 标记入站队列关闭并唤醒所有已注册的等待者。
    pub fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        drop(state);
        self.notify.notify_waiters();
    }

    /// 等待并弹出下一条强类型接收事件（完整视频帧或 `StreamReset` 信号）。
    pub async fn pop_event(&self) -> Option<VideoRecvEvent> {
        self.pop_internal(true).await
    }

    /// 等待并按序弹出下一帧完整视频包（保持 `PeerTransport::recv_video_frame` 兼容语义）。
    pub async fn pop(&self) -> Option<IncomingVideoFrame> {
        match self.pop_internal(false).await {
            Some(VideoRecvEvent::Frame(frame)) => Some(frame),
            Some(VideoRecvEvent::StreamReset { .. }) | None => None,
        }
    }

    /// 内部共享弹出逻辑：`emit_reset_events = true` 时立即向调用方交付 `VideoRecvEvent::StreamReset`。
    async fn pop_internal(&self, emit_reset_events: bool) -> Option<VideoRecvEvent> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let wait_for: Option<Duration> = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());

                if emit_reset_events {
                    let front_is_idr = state
                        .frames
                        .first_key_value()
                        .is_some_and(|(_, e)| (e.frame.header.flags & FrameFlags::KEY_FRAME) != 0);
                    if !front_is_idr && let Some(display_id) = state.pending_stream_reset.take() {
                        return Some(VideoRecvEvent::StreamReset { display_id });
                    }
                }

                let decision = state.frames.first_key_value().map(|(&min_seq, entry)| {
                    let is_keyframe = (entry.frame.header.flags & FrameFlags::KEY_FRAME) != 0;
                    let in_order = state
                        .last_delivered_seq
                        .is_none_or(|last| min_seq <= last.saturating_add(1));
                    let buffer_full = state.frames.len() >= MAX_BUFFERED_INCOMING_VIDEO_FRAMES;
                    let elapsed = entry.arrived_at.elapsed();
                    let grace_expired = elapsed >= INCOMING_REORDER_GRACE;
                    if is_keyframe || in_order || buffer_full || grace_expired || state.closed {
                        (min_seq, None)
                    } else {
                        (
                            min_seq,
                            Some(INCOMING_REORDER_GRACE.saturating_sub(elapsed)),
                        )
                    }
                });

                match decision {
                    Some((min_seq, None)) => {
                        if let Some(entry) = state.frames.remove(&min_seq) {
                            state.last_delivered_seq = Some(entry.frame.header.frame_seq);
                            return Some(VideoRecvEvent::Frame(entry.frame));
                        }
                        None
                    }
                    Some((_, Some(delay))) => Some(delay),
                    None => {
                        if state.closed {
                            return None;
                        }
                        None
                    }
                }
            };

            if let Some(delay) = wait_for {
                tokio::select! {
                    biased;
                    _ = notified => {}
                    _ = tokio::time::sleep(delay) => {}
                }
            } else {
                notified.await;
            }
        }
    }
}

/// 将 `read_exact` 错误精确判定为正常流尾（`false`）或流重置/半截截断（`true`）。
///
/// 设计原因：仅当帧头第 0 字节遇到 `FinishedEarly(0)` 时才代表上一帧结束后对端正常关闭 GoP 流；
/// 任何 `ReadError::Reset`、帧头读了半截（`FinishedEarly(n > 0)`）或载荷读了半截均意味着帧数据残缺、
/// 参考链断裂，必须归类为 `StreamReset` 以驱动主控端立即请求 IDR。
pub fn is_read_exact_stream_reset(err: &ReadExactError, at_frame_boundary: bool) -> bool {
    match err {
        ReadExactError::FinishedEarly(0) if at_frame_boundary => false,
        ReadExactError::FinishedEarly(_) => true,
        ReadExactError::ReadError(ReadError::Reset(_)) => true,
        ReadExactError::ReadError(ReadError::ConnectionLost(_)) => false,
        ReadExactError::ReadError(_) => true,
    }
}

/// 后台 Plane 2 视频帧接收循环：通过 `JoinSet` 监管所有入站 Uni-Stream 读取任务，并在检测到 `StreamReset` 时即时通知。
pub async fn run_video_receiver(
    conn: Connection,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    on_stream_reset: IdrNeededCallback,
    shutdown: CancellationToken,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_VIDEO_RECEIVERS));
    let mut active_readers = JoinSet::new();

    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            Some(_) = active_readers.join_next(), if !active_readers.is_empty() => continue,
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

        let queue = Arc::clone(&incoming_video);
        let metrics_backlog = Arc::clone(&backlog);
        let reset_cb = Arc::clone(&on_stream_reset);
        let cancel = shutdown.clone();
        active_readers.spawn(async move {
            let _permit = permit;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                outcome = read_video_gop_stream(recv, Arc::clone(&queue), metrics_backlog) => {
                    if let VideoGopStreamOutcome::StreamReset { display_id, .. } = outcome {
                        queue.record_stream_reset(display_id);
                        reset_cb();
                    }
                }
            }
        });
    }

    active_readers.abort_all();
    while active_readers.join_next().await.is_some() {}
    incoming_video.close();
}

/// 读取单条入站视频 GoP Uni-Stream：循环解码 `[24B 帧头][载荷]` 直至对端正常结束（EOF），
/// 遇到 `ReadError::Reset` 或半截流断开时明确返回 `VideoGopStreamOutcome::StreamReset`！
pub async fn read_video_gop_stream(
    mut recv: RecvStream,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
) -> VideoGopStreamOutcome {
    let mut last_display_id: Option<u16> = None;
    loop {
        let mut header_buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
        if let Err(err) = recv.read_exact(&mut header_buf).await {
            if is_read_exact_stream_reset(&err, true) {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_received_reset();
                trace!(error = ?err, "入站视频 GoP Uni-Stream 在帧头阶段被 reset 或半截中断");
                return VideoGopStreamOutcome::StreamReset {
                    display_id: last_display_id,
                    partial_frame_seq: None,
                };
            }
            trace!(error = ?err, "入站视频 GoP Uni-Stream 正常结束");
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
        last_display_id = Some(header.display_id);

        let mut payload = vec![0u8; header.payload_len as usize];
        if header.payload_len > 0
            && let Err(err) = recv.read_exact(&mut payload).await
        {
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

        incoming_video.push(IncomingVideoFrame { header, payload });
    }
}
