//! Plane 2 视频 GoP 保序 Uni-Stream 发送与接收引擎。
//!
//! 设计架构（借鉴 iroh-live 的 GoP-per-Stream 实践并结合 nnDesk 零积压队列）：
//! - 每个 IDR 关键帧开启一条新的高优先级 QUIC Uni-Stream，同一 GoP 内的后续 P 帧在同一条流上按序连续写出，
//!   彻底消除“一帧一并发流”在 QUIC 轮转调度下导致的大 P 帧被小 P 帧超车乱序、误触发 `seq_gap` 与 `RequestIdr` 风暴；
//! - 新 IDR 到达时立即 `reset()` 废弃旧 GoP 流（不计入 ABR 拥塞丢帧，消除正反馈降码率死循环），
//!   让新参考链独占带宽零队头阻塞；
//! - 发送前按当前路径与 RTT 约束未发字节水位（`in_flight_budget_for_link`），兼顾 4K 120fps 局域网零停等吞吐
//!   与慢速中继防 bufferbloat；
//! - 接收端按流循环读取 `[24B 帧头][载荷]` 直至流正常 EOF 或 Reset，既支持多帧 GoP 连续流，
//!   也 100% 向后兼容单帧 Uni-Stream。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use iroh::endpoint::{Connection, ReadError, ReadExactError, RecvStream, SendStream, VarInt};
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
/// 跨流（如新旧 GoP 切换或旧版对端）轻微乱序到达时的最大重排宽限（20ms）。
const INCOMING_REORDER_GRACE: Duration = Duration::from_millis(20);
/// 发送侧未出网字节水位超限时的短轮询步长（5ms），兼顾极低唤醒延迟与零忙等。
const BACKPRESSURE_POLL_STEP: Duration = Duration::from_millis(5);

/// 按当前活跃链路路径与实时 RTT 计算 Plane 2 允许的最大并发在途流数与最大未出网字节水位。
///
/// 设计约束：
/// - 局域网/公网直连提供充足字节水位支撑 4K 60–120fps 高清无卡顿串流；
/// - 国内低延迟中继（如 56ms 阿里云）放行 4 路并发 + 384 KiB 字节窗，轻松跑满 30fps 且零缓冲膨胀；
/// - 海外高延迟慢中继（>= 400ms）收紧至 2 路 + 192 KiB，既防数秒 bufferbloat 又不饿死首帧 140 KiB IDR。
pub fn in_flight_budget_for_link(path: TransportPathKind, rtt_ms: u32) -> (usize, usize) {
    match path {
        TransportPathKind::DirectLan => (6, 2_048 * 1024),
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
/// - 同 GoP 内连续帧天然严格保序，0ms 重排延迟即时交付；
/// - 新 IDR 立即清理更旧残余帧并零延迟交付；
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
            // 新关键帧刷新解码参考链，立即清理所有更旧的残余帧避免重复解码或倒序交付；
            // 若对端因编码器重建导致帧号回绕（seq <= last_delivered_seq），同步清空旧序号基线，
            // 防止紧随其后的新 GoP P 帧被误判为“迟到旧帧”而永久冻屏。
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

/// 读取当前连接累计有效净出网字节数（优先采用活跃路径 `sent_bytes - lost_bytes` 扣除丢包重传，
/// 防止高丢包重传被误判为发送队列已排空从而诱发中继 bufferbloat）。
fn net_wire_tx_bytes(conn: &Connection) -> u64 {
    if let Some(stats) = inspect_connection_path(conn).path_stats {
        stats.sent_bytes.saturating_sub(stats.lost_bytes)
    } else {
        conn.stats().udp_tx.bytes
    }
}

/// 当前活跃 GoP 的单向保序 QUIC 流与已写字节水位追踪器。
///
/// 通过比对流内已写字节与活跃路径累计有效净出网字节数，在不阻塞等待逐帧 `send.stopped()` RTT 的前提下，
/// 精准感知慢速链路发送缓冲区积压，避免多秒级 bufferbloat。
struct ActiveGopStream {
    send: SendStream,
    bytes_written: u64,
    tx_base_bytes: u64,
}

impl ActiveGopStream {
    /// 绑定一条新开启的 GoP QUIC Uni-Stream 并记录建流时的有效净出网字节基线。
    fn new(send: SendStream, conn: &Connection) -> Self {
        Self {
            send,
            bytes_written: 0,
            tx_base_bytes: net_wire_tx_bytes(conn),
        }
    }

    /// 估算当前滞留在 QUIC 协议栈尚未有效送出的字节数。
    fn estimated_unsent_bytes(&self, conn: &Connection) -> u64 {
        let tx_delta = net_wire_tx_bytes(conn).saturating_sub(self.tx_base_bytes);
        self.bytes_written.saturating_sub(tx_delta)
    }

    /// 记账刚刚写入该 GoP 流的字节数；当估算积压归零时同步刷新基线，防止其他平面出网流量长期拉偏估算。
    fn record_written(&mut self, bytes: usize, conn: &Connection) {
        let tx_now = net_wire_tx_bytes(conn);
        let tx_delta = tx_now.saturating_sub(self.tx_base_bytes);
        let remaining = self.bytes_written.saturating_sub(tx_delta);
        self.bytes_written = remaining.saturating_add(bytes as u64);
        self.tx_base_bytes = tx_now;
    }

    /// 当旧 GoP 字节均已出网时优雅关闭流尾（FIN），仅在仍有未出网积压时 `reset()` 止损。
    fn supersede_gracefully(mut self, conn: &Connection, code: VarInt) {
        if self.estimated_unsent_bytes(conn) == 0 {
            let _ = self.send.finish();
        } else {
            let _ = self.send.reset(code);
        }
    }

    /// 主动重置当前 GoP 流以立即止损并释放流控窗口。
    fn reset(mut self, code: VarInt) {
        let _ = self.send.reset(code);
    }
}

/// 后台 Plane 2 视频帧 GoP 保序发送循环：
/// - 每个 IDR 开启全新高优先级 Uni-Stream 并废弃旧 GoP 流（不计拥塞丢帧，杜绝 ABR 误杀）；
/// - 同一 GoP 的所有 P 帧顺序写入同一条 Uni-Stream，实现零乱序、零 20ms 重排延迟与零流创建开销；
/// - 仅在慢速链路未出网水位超时积压或写入超时时才中断并计入真实拥塞丢帧。
pub(crate) async fn run_video_sender(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    shutdown: CancellationToken,
) {
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    let mut active_gop: Option<ActiveGopStream> = None;
    let mut skip_deltas_until_idr = false;

    loop {
        let wake = video_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();

        let link_snap = inspect_connection_path(&conn);
        let (_, max_bytes) = in_flight_budget_for_link(link_snap.path_kind, link_snap.rtt_ms);

        let is_empty = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.update_link_state(
                Duration::from_millis(u64::from(link_snap.rtt_ms)),
                link_snap.path_kind,
            );
            guard.is_empty()
        };

        if is_empty {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = wake => continue,
            }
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
        if is_keyframe {
            skip_deltas_until_idr = false;
        } else if skip_deltas_until_idr {
            // 上一条 GoP 因真实拥塞卡死被重置后，静默跳过残缺旧 GoP 的孤立 P 帧，等待新 IDR 恢复参考链。
            continue;
        }

        let frame_bytes = VIDEO_FRAME_HEADER_SIZE.saturating_add(frame.payload.len());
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

        // 若新帧是 IDR，则优雅收尾或废弃旧 GoP 流并开启新流（正常参考链刷新，不计入拥塞丢帧）。
        // 若尚未打开 GoP 流（首帧或旧流因拥塞重置），同样懒创建新流。
        if is_keyframe {
            if let Some(old_gop) = active_gop.take() {
                old_gop.supersede_gracefully(&conn, reset_code);
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_superseded_by_keyframe();
            }
        } else if let Some(ref gop) = active_gop {
            // 普通 P 帧写出前检查当前 GoP 未出网水位，防止慢速中继把 2 MiB QUIC 发送窗填满引发数秒缓冲膨胀。
            let drain_outcome = wait_for_gop_send_budget(GopBudgetWaitCtx {
                conn: &conn,
                gop,
                max_unsent_bytes: max_bytes as u64,
                enqueued_at: frame.enqueued_at,
                budget,
                backlog: &backlog,
                preempt_notify: &preempt_notify,
                shutdown: &shutdown,
            })
            .await;
            match drain_outcome {
                VideoWriteOutcome::Sent => {}
                VideoWriteOutcome::Reset => {
                    if let Some(stalled) = active_gop.take() {
                        stalled.reset(reset_code);
                    }
                    // 若是因为队列已有新 IDR 抢占而非超时卡死，则不计拥塞丢帧。
                    let superseded_by_idr = {
                        let mut guard = backlog
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let has_kf = guard.should_preempt_awaiting_ack();
                        if has_kf {
                            guard.record_superseded_by_keyframe();
                        } else {
                            guard.record_in_flight_reset();
                        }
                        has_kf
                    };
                    if !superseded_by_idr {
                        skip_deltas_until_idr = true;
                    }
                    continue;
                }
                VideoWriteOutcome::ConnectionClosed => break,
            }
        }

        if active_gop.is_none() {
            let open_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
            if open_budget.is_zero() {
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_in_flight_reset();
                continue;
            }
            let open_res = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                res = tokio::time::timeout(open_budget, conn.open_uni()) => res,
            };
            let send = match open_res {
                Ok(Ok(stream)) => stream,
                Ok(Err(err)) => {
                    debug!(error = %err, "打开 Plane 2 视频 GoP Uni-Stream 失败，退出发送循环");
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
            active_gop = Some(ActiveGopStream::new(send, &conn));
        }

        let write_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
        if write_budget.is_zero() {
            if let Some(stalled) = active_gop.take() {
                stalled.reset(reset_code);
            }
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record_in_flight_reset();
            if !is_keyframe {
                skip_deltas_until_idr = true;
            }
            continue;
        }

        let Some(gop) = active_gop.as_mut() else {
            continue;
        };

        let ctx = VideoWriteGuard {
            budget: write_budget,
            is_keyframe,
            backlog: &backlog,
            preempt_notify: &preempt_notify,
            shutdown: &shutdown,
        };
        let write_outcome = {
            let send = &mut gop.send;
            let write_fut = async {
                send.write_all(&header_bytes).await?;
                send.write_all(&frame.payload).await?;
                Ok::<(), iroh::endpoint::WriteError>(())
            };
            execute_guarded_video_write(write_fut, ctx, |err| {
                matches!(err, iroh::endpoint::WriteError::ConnectionLost(_))
            })
            .await
        };

        match write_outcome {
            VideoWriteOutcome::Sent => {
                gop.record_written(frame_bytes, &conn);
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_sent();
            }
            VideoWriteOutcome::Reset => {
                if let Some(stalled) = active_gop.take() {
                    stalled.reset(reset_code);
                }
                let superseded_by_idr = {
                    let mut guard = backlog
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let has_kf = !is_keyframe && guard.should_preempt_awaiting_ack();
                    if has_kf {
                        guard.record_superseded_by_keyframe();
                    } else {
                        guard.record_in_flight_reset();
                    }
                    has_kf
                };
                if !is_keyframe && !superseded_by_idr {
                    skip_deltas_until_idr = true;
                }
            }
            VideoWriteOutcome::ConnectionClosed => {
                if let Some(old) = active_gop.take() {
                    old.reset(reset_code);
                }
                break;
            }
        }
    }

    if let Some(old) = active_gop.take() {
        old.reset(reset_code);
    }
}

/// 等待当前 GoP 流未出网字节回落至水位预算以内所需的上下文参数。
struct GopBudgetWaitCtx<'a> {
    conn: &'a Connection,
    gop: &'a ActiveGopStream,
    max_unsent_bytes: u64,
    enqueued_at: Instant,
    budget: Duration,
    backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    preempt_notify: &'a Arc<Notify>,
    shutdown: &'a CancellationToken,
}

/// 等待当前活跃 GoP 流未出网字节回落至链路预算以内；超时或被新 IDR/满队抢占时返回 `Reset`。
async fn wait_for_gop_send_budget(ctx: GopBudgetWaitCtx<'_>) -> VideoWriteOutcome {
    loop {
        if ctx.gop.estimated_unsent_bytes(ctx.conn) < ctx.max_unsent_bytes {
            return VideoWriteOutcome::Sent;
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
            return VideoWriteOutcome::Reset;
        }

        let remaining = ctx.budget.saturating_sub(ctx.enqueued_at.elapsed());
        if remaining.is_zero() {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = ctx.shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            _ = preempted => {}
            _ = tokio::time::sleep(remaining.min(BACKPRESSURE_POLL_STEP)) => {}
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
                _ = read_video_gop_stream(recv, queue, metrics_backlog) => {}
            }
        });
    }

    active_readers.abort_all();
    while active_readers.join_next().await.is_some() {}
    incoming_video.close();
}

/// 读取单条入站视频 GoP Uni-Stream：循环解码 `[24B 帧头][载荷]` 直至对端正常结束（EOF）或 `reset()`；
/// 既天然保障同一 GoP 内的 P 帧严格保序零乱序，又 100% 兼容单帧 Uni-Stream 对端。
async fn read_video_gop_stream(
    mut recv: RecvStream,
    incoming_video: Arc<IncomingVideoQueue>,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
) {
    loop {
        let mut header_buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
        if let Err(err) = recv.read_exact(&mut header_buf).await {
            match err {
                ReadExactError::FinishedEarly(0) => {
                    // 正常流尾（单帧流或 GoP 正常收尾）。
                }
                ReadExactError::ReadError(ReadError::Reset(_)) => {
                    backlog
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .record_received_reset();
                    trace!("入站视频 GoP Uni-Stream 在帧头阶段被对端 reset 废弃");
                }
                _ => {
                    trace!(error = ?err, "入站视频 GoP Uni-Stream 帧头读取结束");
                }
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
                    "入站视频 GoP Uni-Stream 在载荷阶段被对端 reset 废弃"
                );
            }
            return;
        }

        incoming_video.push(IncomingVideoFrame { header, payload });
    }
}
