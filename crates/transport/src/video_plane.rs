//! Plane 2 视频独立 Uni-Stream 流水线发送与保序接收引擎。
//!
//! 发送侧结合 `VideoFrameBacklog` 与按链路 RTT 自适应的受控在途预算（并发流数 + 总在途字节），
//! 在避免 QUIC 16 MiB 发送窗 bufferbloat 的同时维持多帧流水线吞吐，杜绝 56ms 中继因停等协议被锁死
//! 及挤丢中间 P 帧破坏参考链；接收侧通过 `JoinSet` 受管并发读取并在 20ms 微窗内按 `frame_seq`
//! 轻量保序交付，消除多流轻微乱序误触发 `RequestIdr` 风暴。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use iroh::endpoint::{
    Connection, ReadError, ReadExactError, RecvStream, SendStream, StoppedError, VarInt,
};
use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader};
use tokio::{
    sync::{Notify, Semaphore},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

use crate::{stats::inspect_connection_path, video_queue::VideoFrameBacklog};

pub(crate) const VIDEO_KEYFRAME_PRIORITY: i32 = 50;
pub(crate) const VIDEO_DELTA_PRIORITY: i32 = 30;
pub(crate) const VIDEO_RESET_ERROR_CODE: u32 = 0x1002;

const MAX_CONCURRENT_VIDEO_RECEIVERS: usize = 16;
const MAX_BUFFERED_INCOMING_VIDEO_FRAMES: usize = 6;
/// 多条 Uni-Stream 并发发送时，接收端容忍相邻帧轻微乱序到达的最大等待窗口（20ms）。
const INCOMING_REORDER_GRACE: Duration = Duration::from_millis(20);

/// 按当前活跃链路路径与实时 RTT 计算 Plane 2 允许的最大并发在途流数与最大在途总字节数。
///
/// 设计约束：
/// - 局域网/公网直连提供充足并发窗口支撑 4K 60–120fps；
/// - 国内低延迟中继（如 56ms 阿里云）放行 4 路并发 + 384 KiB 字节窗，轻松跑满 30fps 且零缓冲膨胀；
/// - 海外高延迟慢中继（>= 400ms）收紧至 2 路 + 192 KiB，既防数秒 bufferbloat 又不饿死首帧 140 KiB IDR。
pub fn in_flight_budget_for_link(path: TransportPathKind, rtt_ms: u32) -> (usize, usize) {
    match path {
        TransportPathKind::DirectLan => (6, 1_536 * 1024),
        TransportPathKind::DirectWan => (5, 768 * 1024),
        TransportPathKind::Relay | TransportPathKind::Connecting => {
            if rtt_ms >= 400 {
                (2, 192 * 1024)
            } else if rtt_ms >= 150 {
                (3, 256 * 1024)
            } else {
                (4, 384 * 1024)
            }
        }
    }
}

struct BufferedIncomingFrame {
    frame: IncomingVideoFrame,
    arrived_at: Instant,
}

struct IncomingVideoState {
    frames: BTreeMap<u64, BufferedIncomingFrame>,
    last_delivered_seq: Option<u64>,
    closed: bool,
}

/// 接收端有界轻量保序视频帧队列：
/// - 正常顺序帧与新 IDR 零延迟立即交付；
/// - 并发 Uni-Stream 造成相邻帧轻微乱序时最多等待 20ms 重排后按序交付，避免误报 `seq_gap` 与花屏；
/// - 迟到旧帧静默丢弃，绝不倒灌解码器污染参考链。
pub(crate) struct IncomingVideoQueue {
    state: StdMutex<IncomingVideoState>,
    notify: Notify,
}

impl IncomingVideoQueue {
    /// 创建空的有界入站视频帧队列。
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(IncomingVideoState {
                frames: BTreeMap::new(),
                last_delivered_seq: None,
                closed: false,
            }),
            notify: Notify::new(),
        })
    }

    /// 推入完整解码输入帧：新 IDR 清空旧帧、丢弃已过期旧序号、满队优先淘汰最旧非关键帧。
    pub(crate) fn push(&self, frame: IncomingVideoFrame) {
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
            // 新关键帧刷新解码参考链，立即清理所有更旧的残余帧避免重复解码或倒序交付。
            state.frames.retain(|existing_seq, _| *existing_seq >= seq);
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
        self.notify.notify_one();
    }

    /// 标记入站队列关闭并唤醒所有已注册的等待者。
    pub(crate) fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        drop(state);
        self.notify.notify_waiters();
    }

    /// 等待并按序弹出下一帧视频包；加锁检查前先 `enable()` 注册 waiter，彻底消除 `notify_waiters` 唤醒丢失死锁。
    pub(crate) async fn pop(&self) -> Option<IncomingVideoFrame> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // 必须在读取 `closed` 之前将 waiter 注册到链表，确保并发 `close()` 绝不会丢通知。
            notified.as_mut().enable();

            let wait_for: Option<Duration> = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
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
                            return Some(entry.frame);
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

/// 单帧视频流发送阶段所需上下文，聚合抢占通知、时效预算与取消令牌避免过长参数列表。
pub struct VideoWriteGuard<'a> {
    pub budget: Duration,
    pub is_keyframe: bool,
    pub backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub preempt_notify: &'a Arc<Notify>,
    pub shutdown: &'a CancellationToken,
}

/// 单帧视频受控写入结果：用于驱动发送循环记录成功、`reset()` 弃旧或连接退出。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoWriteOutcome {
    Sent,
    Reset,
    ConnectionClosed,
}

/// 单条后台等待对端 ACK 的在途视频流结束汇总，供主发送循环回收在途额度并刷新指标。
struct InFlightResult {
    bytes: usize,
    delivered: bool,
    connection_lost: bool,
}

/// 在途流水线预算与后台 ACK 收割状态机：将并发流数与总在途字节集中封装，避免主循环状态散落。
struct InFlightPipeline {
    tasks: JoinSet<InFlightResult>,
    streams: usize,
    bytes: usize,
    delta_cancel: CancellationToken,
}

impl InFlightPipeline {
    /// 创建空的在途视频流追踪器。
    fn new() -> Self {
        Self {
            tasks: JoinSet::new(),
            streams: 0,
            bytes: 0,
            delta_cancel: CancellationToken::new(),
        }
    }

    /// 非阻塞收割所有已完成 ACK 的在途流并更新指标；若检测到连接已断返回 `true`。
    fn drain_completed(&mut self, backlog: &Arc<StdMutex<VideoFrameBacklog>>) -> bool {
        while let Some(joined) = self.tasks.try_join_next() {
            if self.apply_result(joined, backlog) {
                return true;
            }
        }
        false
    }

    /// 阻塞等待下一条在途流完成（可被 `shutdown` 取消）；若应退出发送循环返回 `true`。
    async fn wait_one(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        shutdown: &CancellationToken,
    ) -> bool {
        if self.tasks.is_empty() {
            return shutdown.is_cancelled();
        }
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => true,
            joined = self.tasks.join_next() => match joined {
                Some(res) => self.apply_result(res, backlog),
                None => false,
            }
        }
    }

    /// 当新 IDR 到达且已送达首帧时，立刻取消所有仍在途等 ACK 的旧 P 帧以腾出发送窗口。
    fn cancel_in_flight_deltas(&mut self) {
        self.delta_cancel.cancel();
        self.delta_cancel = CancellationToken::new();
    }

    /// 将已 `finish()` 的单条视频流交由后台异步等待对端 ACK（`send.stopped()`），不阻塞主循环流水线。
    fn track_stream(
        &mut self,
        send: SendStream,
        frame_bytes: usize,
        is_keyframe: bool,
        ack_budget: Duration,
        reset_code: VarInt,
        shutdown: CancellationToken,
    ) {
        self.streams = self.streams.saturating_add(1);
        self.bytes = self.bytes.saturating_add(frame_bytes);
        let cancel_delta = if is_keyframe {
            None
        } else {
            Some(self.delta_cancel.clone())
        };
        self.tasks.spawn(async move {
            await_in_flight_ack(
                send,
                frame_bytes,
                ack_budget,
                reset_code,
                cancel_delta,
                shutdown,
            )
            .await
        });
    }

    /// 将单个在途任务结果回写到在途计数器与 `VideoFrameBacklog` 指标；连接断开时返回 `true`。
    fn apply_result(
        &mut self,
        joined: Result<InFlightResult, tokio::task::JoinError>,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    ) -> bool {
        match joined {
            Ok(outcome) => {
                self.streams = self.streams.saturating_sub(1);
                self.bytes = self.bytes.saturating_sub(outcome.bytes);
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if outcome.delivered {
                    guard.record_sent();
                } else if !outcome.connection_lost {
                    guard.record_in_flight_reset();
                }
                outcome.connection_lost
            }
            Err(_) => {
                self.streams = self.streams.saturating_sub(1);
                false
            }
        }
    }

    /// 退出前优雅中止并回收全部在途 ACK 追踪任务，杜绝协程泄漏。
    async fn abort_all(&mut self) {
        self.delta_cancel.cancel();
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        self.streams = 0;
        self.bytes = 0;
    }
}

/// 后台 Plane 2 视频帧流水线发送循环：
/// 在受控在途流数/字节窗约束下按序写入独立 Uni-Stream 并异步追踪对端 ACK，兼顾流畅帧率与零 bufferbloat。
pub(crate) async fn run_video_sender(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    shutdown: CancellationToken,
) {
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    let mut pipeline = InFlightPipeline::new();

    loop {
        if pipeline.drain_completed(&backlog) {
            break;
        }

        let wake = video_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();

        let link_snap = inspect_connection_path(&conn);
        let (max_streams, max_bytes) =
            in_flight_budget_for_link(link_snap.path_kind, link_snap.rtt_ms);

        let (has_pending_kf, has_first_frame, is_empty) = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.update_link_state(
                Duration::from_millis(u64::from(link_snap.rtt_ms)),
                link_snap.path_kind,
            );
            (
                guard.should_preempt_awaiting_ack(),
                guard.has_delivered_first_frame(),
                guard.is_empty(),
            )
        };

        if is_empty {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                joined = pipeline.tasks.join_next(), if !pipeline.tasks.is_empty() => {
                    if let Some(res) = joined && pipeline.apply_result(res, &backlog) {
                        break;
                    }
                    continue;
                }
                _ = wake => continue,
            }
        }

        // 若已送达首帧且队列有更新的关键帧，立即中止仍在途等 ACK 的旧 P 帧腾出带宽给新 IDR。
        if has_pending_kf && has_first_frame && pipeline.streams > 0 {
            pipeline.cancel_in_flight_deltas();
        }

        // 在途流数或总在途字节已触达当前链路窗口上限时，等待一条在途流 ACK 完成再继续发送。
        if pipeline.streams >= max_streams || (pipeline.streams > 0 && pipeline.bytes >= max_bytes)
        {
            if pipeline.wait_one(&backlog, &shutdown).await {
                break;
            }
            continue;
        }

        let next_frame = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.pop_next(Instant::now())
        };
        let Some(frame) = next_frame else {
            continue;
        };

        let is_keyframe = frame.is_keyframe();
        let frame_bytes = VIDEO_FRAME_HEADER_SIZE.saturating_add(frame.payload.len());

        // 对新关键帧（已有首帧后）再次清理残余在途旧 P 帧，避免与关键帧争抢中继上行带宽。
        if is_keyframe && has_first_frame && pipeline.streams > 0 {
            pipeline.cancel_in_flight_deltas();
        }

        // 非关键帧若叠加后超过字节窗上限，短暂等待在途流释放后再发出，杜绝突发撑爆 QUIC 缓冲。
        while !is_keyframe
            && pipeline.streams > 0
            && pipeline.bytes.saturating_add(frame_bytes) > max_bytes
        {
            if pipeline.wait_one(&backlog, &shutdown).await {
                pipeline.abort_all().await;
                return;
            }
        }

        let budget = {
            let guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.frame_budget(&frame)
        };
        let remaining = budget.saturating_sub(frame.enqueued_at.elapsed());
        if remaining.is_zero() {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = guard.prune_expired(Instant::now());
            guard.record_in_flight_reset();
            continue;
        }

        let header_bytes = match frame.header.to_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(error = %err, "视频帧头编码失败，已跳过");
                continue;
            }
        };

        let open_res = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = tokio::time::timeout(remaining, conn.open_uni()) => res,
        };
        let mut send = match open_res {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                debug!(error = %err, "打开 Plane 2 视频 Uni-Stream 失败，退出发送循环");
                break;
            }
            Err(_) => {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_in_flight_reset();
                continue;
            }
        };

        let priority = if is_keyframe {
            VIDEO_KEYFRAME_PRIORITY
        } else {
            VIDEO_DELTA_PRIORITY
        };
        let _ = send.set_priority(priority);

        let write_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
        if write_budget.is_zero() {
            let _ = send.reset(reset_code);
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record_in_flight_reset();
            continue;
        }

        let ctx = VideoWriteGuard {
            budget: write_budget,
            is_keyframe,
            backlog: &backlog,
            preempt_notify: &preempt_notify,
            shutdown: &shutdown,
        };
        let write_outcome = {
            let write_fut = async {
                send.write_all(&header_bytes).await?;
                send.write_all(&frame.payload).await?;
                let _ = send.finish();
                Ok::<(), iroh::endpoint::WriteError>(())
            };
            execute_guarded_video_write(write_fut, ctx, |err| {
                matches!(err, iroh::endpoint::WriteError::ConnectionLost(_))
            })
            .await
        };

        match write_outcome {
            VideoWriteOutcome::Sent => {
                let ack_budget = budget
                    .saturating_sub(frame.enqueued_at.elapsed())
                    .max(Duration::from_millis(80));
                pipeline.track_stream(
                    send,
                    frame_bytes,
                    is_keyframe,
                    ack_budget,
                    reset_code,
                    shutdown.clone(),
                );
            }
            VideoWriteOutcome::Reset => {
                let _ = send.reset(reset_code);
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_in_flight_reset();
            }
            VideoWriteOutcome::ConnectionClosed => {
                let _ = send.reset(reset_code);
                break;
            }
        }
    }

    pipeline.abort_all().await;
}

/// 后台异步等待单条已 `finish()` 视频流的对端送达确认（`SendStream::stopped()`）。
///
/// 超时或收到新 IDR 抢占取消信号时主动 `reset()` 释放在途额度，绝不阻塞主循环并发流水线。
async fn await_in_flight_ack(
    mut send: SendStream,
    frame_bytes: usize,
    ack_budget: Duration,
    reset_code: VarInt,
    delta_cancel: Option<CancellationToken>,
    shutdown: CancellationToken,
) -> InFlightResult {
    let deadline = tokio::time::sleep(ack_budget);
    tokio::pin!(deadline);
    let stopped_fut = send.stopped();
    tokio::pin!(stopped_fut);

    let delta_cancelled = async {
        match delta_cancel {
            Some(token) => token.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(delta_cancelled);

    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {
            let _ = send.reset(reset_code);
            InFlightResult { bytes: frame_bytes, delivered: false, connection_lost: true }
        }
        res = &mut stopped_fut => match res {
            Ok(None) => InFlightResult { bytes: frame_bytes, delivered: true, connection_lost: false },
            Ok(Some(_)) => InFlightResult { bytes: frame_bytes, delivered: false, connection_lost: false },
            Err(StoppedError::ConnectionLost(_)) => InFlightResult { bytes: frame_bytes, delivered: false, connection_lost: true },
            Err(_) => InFlightResult { bytes: frame_bytes, delivered: false, connection_lost: false },
        },
        _ = &mut delta_cancelled => {
            let _ = send.reset(reset_code);
            InFlightResult { bytes: frame_bytes, delivered: false, connection_lost: false }
        }
        _ = &mut deadline => {
            let _ = send.reset(reset_code);
            InFlightResult { bytes: frame_bytes, delivered: false, connection_lost: false }
        }
    }
}

/// 在单帧动态预算、队列抢占信号与取消令牌约束下执行任意异步视频写入 Future。
///
/// 每次循环均先 `enable()` 抢占 waiter 再检查 `should_preempt_in_flight`，彻底消除唤醒丢失窗口。
pub async fn execute_guarded_video_write<F, E>(
    write_fut: F,
    guard: VideoWriteGuard<'_>,
    is_connection_lost: impl Fn(&E) -> bool,
) -> VideoWriteOutcome
where
    F: std::future::Future<Output = Result<(), E>>,
{
    let deadline = tokio::time::sleep(guard.budget);
    tokio::pin!(deadline);
    tokio::pin!(write_fut);

    loop {
        let preempted = guard.preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();

        let already_preempted = guard
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_preempt_in_flight(guard.is_keyframe);
        if already_preempted {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = guard.shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            res = &mut write_fut => {
                return match res {
                    Ok(()) => VideoWriteOutcome::Sent,
                    Err(ref err) if is_connection_lost(err) => {
                        VideoWriteOutcome::ConnectionClosed
                    }
                    Err(_) => VideoWriteOutcome::Reset,
                };
            }
            _ = &mut deadline => return VideoWriteOutcome::Reset,
            _ = preempted => {
                let should_preempt = guard
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_in_flight(guard.is_keyframe);
                if should_preempt {
                    return VideoWriteOutcome::Reset;
                }
            }
        }
    }
}

/// 后台 Plane 2 视频帧接收循环：通过 `JoinSet` 监管所有入站 Uni-Stream 读取任务，确保关闭零协程残留。
pub(crate) async fn run_video_receiver(
    conn: Connection,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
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
        let cancel = shutdown.clone();
        active_readers.spawn(async move {
            let _permit = permit;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = read_single_video_stream(recv, queue, metrics_backlog) => {}
            }
        });
    }

    active_readers.abort_all();
    while active_readers.join_next().await.is_some() {}
    incoming_video.close();
}

/// 读取单条入站视频 Uni-Stream：校验 24 字节头与载荷，遇到发送端拥塞 `reset()` 时安静丢弃。
async fn read_single_video_stream(
    mut recv: RecvStream,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
) {
    let mut header_buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
    if let Err(err) = recv.read_exact(&mut header_buf).await {
        if matches!(err, ReadExactError::ReadError(ReadError::Reset(_))) {
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record_received_reset();
            trace!("入站视频 Uni-Stream 在帧头阶段被对端 reset 丢弃");
        }
        return;
    }

    let header = match VideoFrameHeader::decode(&header_buf) {
        Ok(header) => header,
        Err(err) => {
            warn!(error = %err, "收到非法 Plane 2 视频帧头，已丢弃该子流");
            let _ = recv.stop(VarInt::from_u32(VIDEO_RESET_ERROR_CODE));
            return;
        }
    };

    let mut payload = vec![0u8; header.payload_len as usize];
    if header.payload_len > 0
        && let Err(err) = recv.read_exact(&mut payload).await
    {
        if matches!(err, ReadExactError::ReadError(ReadError::Reset(_))) {
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record_received_reset();
            trace!(
                frame_seq = header.frame_seq,
                "入站视频 Uni-Stream 在载荷阶段被对端 reset 丢弃"
            );
        }
        return;
    }

    incoming_video.push(IncomingVideoFrame { header, payload });
}
