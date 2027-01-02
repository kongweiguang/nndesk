//! 四平面 QUIC 复用器（`IrohPeerTransport`）：
//! - Plane 0（优先级 100）：最高优可靠控制 Bi-Stream（4 字节长度前缀 + `postcard`，未知扩展变体安全跳过）；
//! - Plane 1（QUIC Datagrams）：高频鼠标移动 / Opus 音频 / RTT 探测，不阻塞控制流；
//! - Plane 2（优先级 50/30）：按 `display_id` 独立分槽的 GoP 保序 Uni-Stream + 零积压队列 + 按屏 IDR 自愈；
//! - Plane 3（优先级 -10）：低优独立批量 Bi-Streams（文件传输 / 端口映射 / 远端终端）。
//!
//! `PeerTransport` trait 实现与关闭流程拆分在 `multiplexer_peer.rs`。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use bytes::Bytes;
use iroh::endpoint::Connection;
use nndesk_application::{
    AppError, executor::ShutdownDeadline,
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::BulkChannelKind;
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    control_plane::{
        AbrMetricsCursor, CONTROL_STREAM_PRIORITY, ControlPlane, STREAM_TAG_CONTROL,
        build_throttled_recv_reset_hook, run_bi_stream_router,
    },
    stats::ConnectionStatsTracker,
    video_display_hub::{
        IdrCallbackSlots, VideoSendHub,
    },
    video_queue::{VideoFrameBacklog, VideoQueueConfig},
    video_receiver::{
        IncomingVideoQueue, VideoReceiverFeedbackConfig,
        run_video_receiver_with_feedback,
    },
    video_sender::IdrNeededCallback,
};

const BULK_ACCEPT_QUEUE_CAPACITY: usize = 32;

/// 基于单条 Iroh `Connection` 的四平面 QUIC 复用传输适配器。
pub struct IrohPeerTransport {
    pub(crate) mux: Arc<crate::multiplexer_sidecar::SidecarMux>,
    pub(crate) upgrade: Option<crate::p2p_upgrade_actor::P2pUpgradeController>,
    pub(crate) control_rx: Mutex<mpsc::Receiver<crate::control_ingress::ControlItem>>,
    pub(crate) datagram_rx: Mutex<mpsc::Receiver<crate::multiplexer_sidecar::DatagramItem>>,
    pub(crate) conn: Connection,
    pub(crate) remote_id: EndpointIdentity,
    pub(crate) control: Arc<ControlPlane>,
    pub(crate) video_hub: Arc<VideoSendHub>,
    pub(crate) idr_callbacks: IdrCallbackSlots,
    pub(crate) rx_metrics: Arc<StdMutex<VideoFrameBacklog>>,
    pub(crate) incoming_video: Arc<IncomingVideoQueue>,
    pub(crate) receiver_reset_cb: Arc<std::sync::RwLock<Option<IdrNeededCallback>>>,
    pub(crate) bulk_rx: Mutex<
        mpsc::Receiver<(
            BulkChannelKind,
            Box<dyn nndesk_application::ports::transport::BulkStream>,
        )>,
    >,
    pub(crate) stats_tracker: StdMutex<ConnectionStatsTracker>,
    pub(crate) abr_cursor: StdMutex<AbrMetricsCursor>,
    pub(crate) shutdown: CancellationToken,
    pub(crate) tasks: Mutex<Vec<JoinHandle<()>>>,
    /// 共享零拷贝视频帧与数据报 Slab 缓冲池，消除稳态发送路径反复堆分配。
    pub(crate) video_slab: Arc<crate::slab_pool::BytesMutSlabPool>,
    pub(crate) datagram_slab: Arc<crate::slab_pool::BytesMutSlabPool>,
    /// 强制中转连接的路径监视守卫；非强制中转连接严格为 `None`。
    pub(crate) force_relay_guard: Option<crate::force_relay::RelayOnlyGuard>,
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

    /// 组装四平面状态并拉起后台 Bi-Stream 路由、按屏分槽视频发送枢纽与视频接收协作任务。
    fn spawn_with_control(
        conn: Connection,
        control: Arc<ControlPlane>,
        video_config: VideoQueueConfig,
    ) -> Result<Self, AppError> {
        let remote_id = EndpointIdentity::parse(conn.remote_id().to_string())?;
        let rx_metrics = Arc::new(StdMutex::new(VideoFrameBacklog::new(video_config)));
        let incoming_video = IncomingVideoQueue::new();
        let idr_callbacks = IdrCallbackSlots::default();
        let receiver_reset_cb: Arc<std::sync::RwLock<Option<IdrNeededCallback>>> =
            Arc::new(std::sync::RwLock::new(None));
        let (bulk_tx, bulk_rx) = mpsc::channel(BULK_ACCEPT_QUEUE_CAPACITY);
        let shutdown = CancellationToken::new();

        let route = crate::multiplexer_sidecar::MediaRoute::new(conn.clone());
        let video_hub = Arc::new(VideoSendHub::new(
            route.clone(),
            video_config,
            shutdown.clone(),
            idr_callbacks.clone(),
        ));
        let (writer, control_write_task) =
            crate::control_writer::ControlWriter::start(control.clone(), shutdown.clone());
        let writer_health = writer.clone();
        let poison_conn = conn.clone();
        let poison_route = route.clone();
        let poison_video = Arc::clone(&incoming_video);
        let control_write_task = tokio::spawn(async move {
            let _ = control_write_task.await;
            if writer_health.is_primary_poisoned() {
                if let crate::quic_adapter::QuicConn::Noq(direct) = poison_route.snapshot().1 {
                    direct.close(0u32.into(), b"control stream failed");
                }
                poison_conn.close(0u32.into(), b"control stream failed");
                poison_video.close();
            }
        });
        let bi_task = tokio::spawn(run_bi_stream_router(
            crate::quic_adapter::QuicConn::Iroh(conn.clone()),
            Arc::clone(&control),
            bulk_tx.clone(),
            shutdown.clone(),
        ));
        let recv_hook = build_throttled_recv_reset_hook(Arc::clone(&receiver_reset_cb));
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let delivery_feedback_enabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let feedback_tracker = Arc::new(StdMutex::new(
            crate::video_delivery_feedback::VideoDeliveryFeedbackTracker::new(),
        ));
        let primary = crate::quic_adapter::QuicConn::Iroh(conn.clone());
        let primary_feedback_cb = {
            let route = route.clone();
            Arc::new(move |packet: nndesk_protocol::DatagramPacket| {
                if let Ok(encoded) = packet.to_bytes() {
                    let (_, active_conn) = route.snapshot();
                    if active_conn
                        .max_datagram_size()
                        .is_none_or(|max| encoded.len() <= max)
                    {
                        let _ = active_conn.send_datagram(Bytes::from(encoded));
                    }
                }
            })
        };
        let video_recv_task = tokio::spawn(run_video_receiver_with_feedback(
            primary.clone(),
            epoch.clone(),
            Arc::clone(&incoming_video),
            Arc::clone(&rx_metrics),
            recv_hook.clone(),
            VideoReceiverFeedbackConfig {
                delivery_feedback_enabled: delivery_feedback_enabled.clone(),
                on_delivery_feedback: Some(primary_feedback_cb),
                feedback_tracker: Arc::clone(&feedback_tracker),
            },
            shutdown.clone(),
        ));

        let stats_tracker = StdMutex::new(ConnectionStatsTracker::new(&conn));
        let (datagrams, datagram_rx) = mpsc::channel(256);
        let dg_task = tokio::spawn(crate::multiplexer_sidecar::pump_datagrams(
            primary,
            datagrams.clone(),
            video_hub.clone(),
            shutdown.clone(),
        ));
        let (ingress, control_rx) = crate::control_ingress::ControlIngress::new();
        let reader = ingress.clone();
        let read_control = control.clone();
        let read_cancel = shutdown.clone();
        let read_task = tokio::spawn(async move {
            tokio::select! {_=reader.primary(read_control)=>(),_=read_cancel.cancelled()=>()}
        });
        let mux = Arc::new(crate::multiplexer_sidecar::SidecarMux {
            primary: conn.clone(),
            writer,
            ingress,
            route,
            received_epoch: epoch,
            delivery_feedback_enabled,
            feedback_tracker,
            video: video_hub.clone(),
            callbacks: idr_callbacks.clone(),
            queue: incoming_video.clone(),
            metrics: rx_metrics.clone(),
            reset: recv_hook,
            bulk: bulk_tx,
            datagrams,
            cancel: shutdown.clone(),
        });
        let mut policy_rx = mux.writer.traversal_state().subscribe();
        let feedback_mux = Arc::clone(&mux);
        let feedback_cancel = shutdown.clone();
        let feedback_sync_task = tokio::spawn(async move {
            feedback_mux.refresh_delivery_feedback_enabled();
            loop {
                tokio::select! {
                    _ = feedback_cancel.cancelled() => break,
                    changed = policy_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        feedback_mux.refresh_delivery_feedback_enabled();
                    }
                }
            }
        });
        Ok(Self {
            mux,
            upgrade: None,
            control_rx: Mutex::new(control_rx),
            datagram_rx: Mutex::new(datagram_rx),
            conn,
            remote_id,
            control,
            video_hub,
            idr_callbacks,
            rx_metrics,
            incoming_video,
            receiver_reset_cb,
            bulk_rx: Mutex::new(bulk_rx),
            stats_tracker,
            abr_cursor: StdMutex::new(AbrMetricsCursor::default()),
            shutdown,
            tasks: Mutex::new(vec![
                control_write_task,
                bi_task,
                video_recv_task,
                dg_task,
                read_task,
                feedback_sync_task,
            ]),
            video_slab: Arc::new(crate::slab_pool::BytesMutSlabPool::video_default()),
            datagram_slab: Arc::new(crate::slab_pool::BytesMutSlabPool::datagram_default()),
            force_relay_guard: None,
        })
    }
}
