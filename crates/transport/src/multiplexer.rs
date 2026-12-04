//! 四平面 QUIC 复用器（`IrohPeerTransport`）：
//! - Plane 0（优先级 100）：最高优可靠控制 Bi-Stream（4 字节长度前缀 + `postcard`）；
//! - Plane 1（QUIC Datagrams）：高频鼠标移动 / Opus 音频 / RTT 探测，不阻塞控制流；
//! - Plane 2（优先级 50/30）：GoP 保序 Uni-Stream + 零积压队列 + 双向断链 IDR 自愈回调；
//! - Plane 3（优先级 -10）：低优独立批量 Bi-Streams（文件传输 / 端口映射 / 远端终端）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex, RwLock as StdRwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::endpoint::{Connection, ConnectionError, VarInt};
use nndesk_application::{
    AppError,
    executor::ShutdownDeadline,
    ports::transport::{BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerTransport},
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::{
    BulkChannelKind, ControlMessage, DatagramPacket, MAX_CONTROL_FRAME_BYTES, ProtocolError,
    VideoFrameHeader, decode_control_frame, encode_control_frame,
};
use tokio::{
    sync::{Mutex, Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    abr::{AbrLinkActivity, AbrSample},
    bulk_stream::{IrohBulkStream, read_length_prefixed_frame},
    control_plane::{
        AbrMetricsCursor, BULK_STREAM_PRIORITY, CONTROL_STREAM_PRIORITY, ControlPlane,
        STREAM_TAG_CONTROL, await_or_abort_tasks, run_bi_stream_router, truncate_utf8_bytes,
    },
    stats::ConnectionStatsTracker,
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig, VideoQueueMetrics},
    video_receiver::{IncomingVideoQueue, VideoRecvEvent, run_video_receiver},
    video_sender::{IDR_CALLBACK_THROTTLE, IdrNeededCallback, run_video_sender_with_flag},
};

const BULK_ACCEPT_QUEUE_CAPACITY: usize = 32;
const CONTROL_CLOSE_FLUSH_BUDGET: Duration = Duration::from_millis(250);
const MAX_CLOSE_REASON_BYTES: usize = 512;

/// 基于单条 Iroh `Connection` 的四平面 QUIC 复用传输适配器。
pub struct IrohPeerTransport {
    conn: Connection,
    remote_id: EndpointIdentity,
    control: Arc<ControlPlane>,
    video_backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    incoming_video: Arc<IncomingVideoQueue>,
    sender_idr_cb: Arc<StdRwLock<Option<IdrNeededCallback>>>,
    sender_skip_flag: Arc<AtomicBool>,
    receiver_reset_cb: Arc<StdRwLock<Option<IdrNeededCallback>>>,
    bulk_rx: Mutex<mpsc::Receiver<(BulkChannelKind, IrohBulkStream)>>,
    stats_tracker: StdMutex<ConnectionStatsTracker>,
    abr_cursor: StdMutex<AbrMetricsCursor>,
    shutdown: CancellationToken,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl IrohPeerTransport {
    /// 主动端（`connect`）初始化四平面复用器：立即建立高优先级 Plane 0 控制流并写入首字节路由标签。
    pub async fn from_initiator(
        conn: Connection,
        video_config: VideoQueueConfig,
        deadline: ShutdownDeadline,
    ) -> Result<Self, AppError> {
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(AppError::Timeout(
                "初始化 Plane 0 控制流前已超过截止时间".to_owned(),
            ));
        }
        let (mut send, recv) = tokio::time::timeout(remaining, conn.open_bi())
            .await
            .map_err(|_| AppError::Timeout("打开 Plane 0 控制流超时".to_owned()))?
            .map_err(|err| AppError::Transport(format!("打开 Plane 0 控制流失败：{err}")))?;
        let _ = send.set_priority(CONTROL_STREAM_PRIORITY);
        tokio::time::timeout(
            deadline.remaining().max(Duration::from_millis(50)),
            send.write_all(&[STREAM_TAG_CONTROL]),
        )
        .await
        .map_err(|_| AppError::Timeout("写入 Plane 0 控制流标识超时".to_owned()))?
        .map_err(|err| AppError::Transport(format!("写入 Plane 0 控制流标识失败：{err}")))?;

        let control = ControlPlane::ready(send, recv);
        Self::spawn_with_control(conn, control, video_config)
    }

    /// 被动端（`accept`）初始化四平面复用器：后台分派器自动识别首条控制流与后续批量子流。
    pub fn from_acceptor(
        conn: Connection,
        video_config: VideoQueueConfig,
    ) -> Result<Self, AppError> {
        let control = ControlPlane::pending();
        Self::spawn_with_control(conn, control, video_config)
    }

    /// 组装四平面状态并拉起后台 Bi-Stream 路由、视频零积压发送与视频接收三个协作任务。
    fn spawn_with_control(
        conn: Connection,
        control: Arc<ControlPlane>,
        video_config: VideoQueueConfig,
    ) -> Result<Self, AppError> {
        let remote_id = EndpointIdentity::parse(conn.remote_id().to_string())?;
        let video_backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(video_config)));
        let video_notify = Arc::new(Notify::new());
        let preempt_notify = Arc::new(Notify::new());
        let incoming_video = IncomingVideoQueue::new();
        let sender_idr_cb: Arc<StdRwLock<Option<IdrNeededCallback>>> =
            Arc::new(StdRwLock::new(None));
        let sender_skip_flag = Arc::new(AtomicBool::new(false));
        let receiver_reset_cb: Arc<StdRwLock<Option<IdrNeededCallback>>> =
            Arc::new(StdRwLock::new(None));
        let (bulk_tx, bulk_rx) = mpsc::channel(BULK_ACCEPT_QUEUE_CAPACITY);
        let shutdown = CancellationToken::new();

        let bi_task = tokio::spawn(run_bi_stream_router(
            conn.clone(),
            Arc::clone(&control),
            bulk_tx,
            shutdown.clone(),
        ));

        let sender_cb_slot = Arc::clone(&sender_idr_cb);
        let sender_hook: IdrNeededCallback = Arc::new(move || {
            let maybe_cb = sender_cb_slot
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(cb) = maybe_cb {
                cb();
            }
        });
        let video_send_task = tokio::spawn(run_video_sender_with_flag(
            conn.clone(),
            Arc::clone(&video_backlog),
            Arc::clone(&video_notify),
            Arc::clone(&preempt_notify),
            sender_hook,
            Arc::clone(&sender_skip_flag),
            shutdown.clone(),
        ));

        let recv_cb_slot = Arc::clone(&receiver_reset_cb);
        let recv_last_fire = Arc::new(StdMutex::new(None::<Instant>));
        let recv_hook: IdrNeededCallback = Arc::new(move || {
            let now = Instant::now();
            {
                let mut guard = recv_last_fire
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard
                    .is_some_and(|prev| now.saturating_duration_since(prev) < IDR_CALLBACK_THROTTLE)
                {
                    return;
                }
                *guard = Some(now);
            }
            let maybe_cb = recv_cb_slot
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(cb) = maybe_cb {
                cb();
            }
        });
        let video_recv_task = tokio::spawn(run_video_receiver(
            conn.clone(),
            Arc::clone(&incoming_video),
            Arc::clone(&video_backlog),
            recv_hook,
            shutdown.clone(),
        ));

        let stats_tracker = StdMutex::new(ConnectionStatsTracker::new(&conn));
        Ok(Self {
            conn,
            remote_id,
            control,
            video_backlog,
            video_notify,
            preempt_notify,
            incoming_video,
            sender_idr_cb,
            sender_skip_flag,
            receiver_reset_cb,
            bulk_rx: Mutex::new(bulk_rx),
            stats_tracker,
            abr_cursor: StdMutex::new(AbrMetricsCursor::default()),
            shutdown,
            tasks: Mutex::new(vec![bi_task, video_send_task, video_recv_task]),
        })
    }

    /// 绑定发送端 GoP 断链自愈回调：当发送循环因 P 帧或关键帧超时 Reset、建流超时或队列丢帧进入
    /// `skip_deltas_until_idr = true` 时，按 150ms 合并节流与 500ms 持续催促自动调用该回调请求新 IDR。
    /// 若绑定瞬间发送端已处于等待 IDR 状态，将立即触发一次回调消除建链竞态。
    pub fn set_on_idr_needed(&self, callback: IdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        *self
            .sender_idr_cb
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
        if self.sender_skip_flag.load(Ordering::Acquire) {
            immediate();
            self.video_notify.notify_one();
        }
    }

    /// 绑定接收端入站视频流 `StreamReset` / 半截断开即时回调，供主控端 0ms 下发 `RequestIdr`。
    pub fn set_on_recv_stream_reset(&self, callback: IdrNeededCallback) {
        *self
            .receiver_reset_cb
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
    }

    /// 接收下一条强类型 Plane 2 视频事件（区分正常 `Frame` 与流中断 `StreamReset`）。
    pub async fn recv_video_event(&self) -> Result<Option<VideoRecvEvent>, AppError> {
        Ok(self.incoming_video.pop_event().await)
    }

    /// 非阻塞读取并清除挂起的入站流 `StreamReset` 信号。
    pub fn take_received_stream_reset(&self) -> Option<Option<u16>> {
        self.incoming_video.take_stream_reset()
    }

    /// 发送一帧显式标记为 1~2fps 静态桌面保活脉冲的重复 P 帧（不解除 ABR `IdleHold` 空闲冻结态）。
    pub async fn send_keepalive_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.enqueue_video_frame(header, payload, true)
    }

    /// 原子采样供 `AbrController::observe_with_activity` 使用的完整网络与视频队列活动指标。
    pub fn sample_abr_inputs(&self, host_in_keepalive_mode: bool) -> (AbrSample, AbrLinkActivity) {
        let (stats, rtt_ms_f32, delta_sent_packets) = {
            let mut tracker = self
                .stats_tracker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let stats = tracker.sample(&self.conn);
            (
                stats,
                tracker.last_rtt_ms_f32(),
                tracker.last_delta_sent_packets(),
            )
        };
        let qm = self.video_queue_metrics();
        let (delta_regular, delta_keepalive, delta_resets) = self
            .abr_cursor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .advance(&qm);
        let (effective_regular, effective_keepalive) = if host_in_keepalive_mode {
            (0, delta_regular.saturating_add(delta_keepalive))
        } else {
            (delta_regular, delta_keepalive)
        };
        let sample = AbrSample {
            stats,
            dropped_video_frames: qm.total_send_drops(),
            sampled_at: Instant::now(),
        };
        let activity = AbrLinkActivity {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_sent_packets: Some(delta_sent_packets),
            regular_video_frames_sent: effective_regular,
            keepalive_frames_sent: effective_keepalive,
            delta_stream_resets: delta_resets,
        };
        (sample, activity)
    }

    /// 返回 Plane 2 视频零积压队列的实时调度与拥塞丢帧指标，供 ABR 与测试观测。
    pub fn video_queue_metrics(&self) -> VideoQueueMetrics {
        self.video_backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .metrics()
    }

    /// 返回底层 Iroh `Connection` 的只读引用，供上层按需观测原始路径事件或诊断信息。
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// 内部共享入队实现（同时服务常规视频帧与静态保活脉冲帧）。
    fn enqueue_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
        is_keepalive: bool,
    ) -> Result<(), AppError> {
        header.validate()?;
        if header.payload_len as usize != payload.len() {
            return Err(AppError::Protocol(ProtocolError::InvalidPayload {
                reason: format!(
                    "视频帧头声明长度 {} 与实际载荷长度 {} 不一致",
                    header.payload_len,
                    payload.len()
                ),
            }));
        }
        if self.shutdown.is_cancelled() || self.conn.close_reason().is_some() {
            return Err(AppError::Transport(
                "连接已关闭，无法继续发送视频帧".to_owned(),
            ));
        }

        let frame = QueuedVideoFrame {
            header: *header,
            payload: Bytes::copy_from_slice(payload),
            enqueued_at: Instant::now(),
        };
        let (evicted, should_preempt) = {
            let mut backlog = self
                .video_backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let evicted = backlog.push_with_kind(frame, is_keepalive, Instant::now());
            let should_preempt = backlog.should_preempt_in_flight(false);
            (evicted, should_preempt)
        };
        if !evicted.is_empty() {
            debug!(
                dropped_count = evicted.len(),
                dropped_seqs = ?evicted,
                "Plane 2 视频零积压队列淘汰旧帧"
            );
        }
        if should_preempt {
            self.preempt_notify.notify_waiters();
        }
        self.video_notify.notify_one();
        Ok(())
    }
}

impl Drop for IrohPeerTransport {
    /// 兜底释放后台任务句柄并取消令牌，防止上层直接丢弃连接对象时泄漏协程。
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.control.mark_closed_if_pending();
        self.incoming_video.close();
        self.video_notify.notify_waiters();
        self.preempt_notify.notify_waiters();
        if let Ok(mut guard) = self.tasks.try_lock() {
            for handle in guard.drain(..) {
                handle.abort();
            }
        }
    }
}

#[async_trait::async_trait]
impl PeerTransport for IrohPeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.remote_id.clone()
    }

    fn stats(&self) -> PeerConnectionStats {
        let mut tracker = self
            .stats_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tracker.sample(&self.conn)
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        if !self.control.wait_ready().await? {
            return Err(AppError::Transport("Plane 0 控制通道已关闭".to_owned()));
        }
        let encoded = encode_control_frame(message)?;
        let mut guard = self.control.send.lock().await;
        let send = guard
            .as_mut()
            .ok_or_else(|| AppError::Transport("Plane 0 控制发送流不可用".to_owned()))?;
        send.write_all(&encoded)
            .await
            .map_err(|err| AppError::Transport(format!("发送 Plane 0 控制消息失败：{err}")))
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        if !self.control.wait_ready().await? {
            return Ok(None);
        }
        let mut guard = self.control.recv.lock().await;
        let Some(recv) = guard.as_mut() else {
            return Ok(None);
        };
        let Some(framed) = read_length_prefixed_frame(recv, MAX_CONTROL_FRAME_BYTES).await? else {
            return Ok(None);
        };
        let msg = decode_control_frame(&framed)?;
        Ok(Some(msg))
    }

    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        let encoded = packet.to_bytes()?;
        if let Some(max_size) = self.conn.max_datagram_size()
            && encoded.len() > max_size
        {
            return Err(AppError::Transport(format!(
                "Datagram 长度 {} 超过当前连接 Path MTU 上限 {}",
                encoded.len(),
                max_size
            )));
        }
        self.conn
            .send_datagram(Bytes::from(encoded))
            .map_err(|err| AppError::Transport(format!("发送 Plane 1 Datagram 失败：{err}")))
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        match self.conn.read_datagram().await {
            Ok(raw) => {
                let packet = DatagramPacket::decode(&raw)?;
                Ok(Some(packet))
            }
            Err(ConnectionError::ApplicationClosed(_) | ConnectionError::LocallyClosed) => Ok(None),
            Err(err) => Err(AppError::Transport(format!(
                "接收 Plane 1 Datagram 失败：{err}"
            ))),
        }
    }

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.enqueue_video_frame(header, payload, false)
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(self.incoming_video.pop().await)
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        let (mut send, recv) = self
            .conn
            .open_bi()
            .await
            .map_err(|err| AppError::Transport(format!("打开 Plane 3 批量子流失败：{err}")))?;
        let _ = send.set_priority(BULK_STREAM_PRIORITY);
        send.write_all(&[kind as u8])
            .await
            .map_err(|err| AppError::Transport(format!("写入 Plane 3 子通道标识失败：{err}")))?;
        Ok(Box::new(IrohBulkStream::new(send, recv)))
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        let mut rx = self.bulk_rx.lock().await;
        Ok(rx
            .recv()
            .await
            .map(|(kind, stream)| (kind, Box::new(stream) as Box<dyn BulkStream>)))
    }

    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        let budget = ShutdownDeadline::at(deadline);
        let flush_deadline =
            ShutdownDeadline::from_timeout(CONTROL_CLOSE_FLUSH_BUDGET).earlier(budget);
        if !flush_deadline.is_expired()
            && let Ok(mut send_guard) =
                tokio::time::timeout(flush_deadline.remaining(), self.control.send.lock()).await
            && let Some(send) = send_guard.as_mut()
        {
            let _ = send.finish();
            let stopped_budget = flush_deadline.remaining();
            if !stopped_budget.is_zero() {
                let _ = tokio::time::timeout(stopped_budget, send.stopped()).await;
            }
        }

        self.shutdown.cancel();
        self.control.mark_closed_if_pending();
        self.incoming_video.close();
        self.video_notify.notify_waiters();
        self.preempt_notify.notify_waiters();

        let reason_bytes = truncate_utf8_bytes(reason, MAX_CLOSE_REASON_BYTES);
        self.conn.close(VarInt::from_u32(0), reason_bytes);

        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self.tasks.lock().await;
            std::mem::take(&mut *guard)
        };
        if await_or_abort_tasks(handles, budget).await {
            return Err(AppError::Timeout("关闭四平面复用后台任务超时".to_owned()));
        }
        Ok(())
    }
}
