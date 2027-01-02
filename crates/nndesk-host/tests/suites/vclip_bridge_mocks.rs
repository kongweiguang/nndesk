//! 无头被控端虚拟文件剪贴板桥接测试共用内存全双工流与阻塞传输桩（`headless_vclip_bridge` 辅助模块）。
//!
//! @author kongweiguang

use std::{
    net::Ipv4Addr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant},
};

use nndesk_host::bulk_handler::dispatch_file_transfer_with_shelf;
use nndesk_proto::EndpointIdentity;
use nndesk_proto::{BulkFrame, DatagramPacket, FileTransferFrame, VideoFrameHeader};
use nndesk_session_core::{
    AppError, BulkChannelKind, ControlMessage, FileTransferService,
    ports::transport::{BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerTransport},
    tools::VirtualClipboardShelf,
};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// 内存全双工 `BulkStream` 端点：读写通道物理分离，用于端到端驱动真实 `dispatch_file_transfer_with_shelf`。
pub(super) struct DuplexBulkEnd {
    tx: mpsc::UnboundedSender<BulkFrame>,
    rx: AsyncMutex<mpsc::UnboundedReceiver<BulkFrame>>,
    closed: AtomicBool,
}

impl DuplexBulkEnd {
    /// 创建一对互相连通的全双工内存 `BulkStream`。
    pub(super) fn pair() -> (Self, Self) {
        let (a_tx, b_rx) = mpsc::unbounded_channel();
        let (b_tx, a_rx) = mpsc::unbounded_channel();
        (
            Self {
                tx: a_tx,
                rx: AsyncMutex::new(a_rx),
                closed: AtomicBool::new(false),
            },
            Self {
                tx: b_tx,
                rx: AsyncMutex::new(b_rx),
                closed: AtomicBool::new(false),
            },
        )
    }
}

#[async_trait::async_trait]
impl BulkStream for DuplexBulkEnd {
    /// 发送批量帧至对端内存通道。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.tx
            .send(frame.clone())
            .map_err(|_| AppError::Transport("对端已关闭内存批量流".to_owned()))
    }

    /// 从内存通道异步读取下一条批量帧。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self.rx.lock().await.recv().await)
    }

    /// 标记本端关闭。
    async fn close(&self) -> Result<(), AppError> {
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
}

/// 将 `open_bulk_stream` 直接路由到真实 `dispatch_file_transfer_with_shelf` 异步服务端的内存传输桩。
pub(super) struct LoopbackShelfTransport {
    pub(super) file_transfer: Arc<FileTransferService>,
    pub(super) shelf: Arc<VirtualClipboardShelf>,
    pub(super) download_dir: PathBuf,
}

#[async_trait::async_trait]
impl PeerTransport for LoopbackShelfTransport {
    /// 返回测试固定对端节点标识。
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("c".repeat(64)).expect("valid endpoint")
    }
    /// 测试桩空操作控制发送。
    async fn send_control(&self, _message: &ControlMessage) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩空操作控制接收。
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }
    /// 测试桩空操作数据报发送。
    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩空操作数据报接收。
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }
    /// 测试桩空操作视频发送。
    async fn send_video_frame(&self, _h: &VideoFrameHeader, _p: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩空操作视频接收。
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }
    /// 为每次窗口请求建立内存双工流并拉起真实无头服务端分流器响应 `StreamRangeRequest`。
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        assert_eq!(kind, BulkChannelKind::FileTransfer);
        let (client_end, server_end) = DuplexBulkEnd::pair();
        let ft = Arc::clone(&self.file_transfer);
        let shelf = Arc::clone(&self.shelf);
        let dl = self.download_dir.clone();
        tokio::spawn(async move {
            let _ = dispatch_file_transfer_with_shelf(
                &server_end,
                &dl,
                None,
                &ft,
                &shelf,
                CancellationToken::new(),
            )
            .await;
            let _ = server_end.close().await;
        });
        Ok(Box::new(client_end))
    }
    /// 测试桩不接受反向批量流。
    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }
    /// 返回本地回环模拟链路统计。
    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats {
            remote_addr: Some(Ipv4Addr::LOCALHOST.to_string()),
            ..PeerConnectionStats::default()
        }
    }
    /// 测试桩空操作连接关闭。
    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 模拟收到 `StreamRangeRequest` 后挂起阻塞的 `BulkStream`，用于锁死并发 `cancel()` `0ms` 送达 `Cancel` 帧。
struct StallingWindowBulkStream {
    entered_stall_tx: Mutex<Option<std_mpsc::SyncSender<()>>>,
    cancel_observed: Arc<Notify>,
    sent_frames: Arc<Mutex<Vec<BulkFrame>>>,
    closed: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl BulkStream for StallingWindowBulkStream {
    /// 记录客户端发出的请求与取消帧，收到 `Cancel` 时立即唤醒断言等待器。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.sent_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(frame.clone());
        if matches!(
            frame,
            BulkFrame::FileTransfer(FileTransferFrame::Cancel { .. })
        ) {
            self.cancel_observed.notify_waiters();
        }
        Ok(())
    }

    /// 通知主线程已进入阻塞接收并挂起模拟远端慢盘/慢网。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        if let Some(tx) = self
            .entered_stall_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(None)
    }

    /// 标记子流已关闭并唤醒等待器。
    async fn close(&self) -> Result<(), AppError> {
        self.closed.store(true, Ordering::Release);
        self.cancel_observed.notify_waiters();
        Ok(())
    }
}

/// 打开 `StallingWindowBulkStream` 的阻塞模拟传输桩。
pub(super) struct StallingWindowTransport {
    pub(super) entered_stall_tx: Mutex<Option<std_mpsc::SyncSender<()>>>,
    pub(super) cancel_observed: Arc<Notify>,
    pub(super) sent_frames: Arc<Mutex<Vec<BulkFrame>>>,
    pub(super) closed: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl PeerTransport for StallingWindowTransport {
    /// 返回测试固定节点标识。
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("d".repeat(64)).expect("valid endpoint")
    }
    /// 测试桩空操作控制发送。
    async fn send_control(&self, _message: &ControlMessage) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩空操作控制接收。
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }
    /// 测试桩空操作数据报发送。
    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩空操作数据报接收。
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }
    /// 测试桩空操作视频发送。
    async fn send_video_frame(&self, _h: &VideoFrameHeader, _p: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩空操作视频接收。
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }
    /// 打开模拟阻塞读取的窗口子流测试桩。
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        assert_eq!(kind, BulkChannelKind::FileTransfer);
        let tx = self
            .entered_stall_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        Ok(Box::new(StallingWindowBulkStream {
            entered_stall_tx: Mutex::new(tx),
            cancel_observed: Arc::clone(&self.cancel_observed),
            sent_frames: Arc::clone(&self.sent_frames),
            closed: Arc::clone(&self.closed),
        }))
    }
    /// 测试桩不接受反向批量流。
    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }
    /// 返回本地回环模拟链路统计。
    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats::default()
    }
    /// 测试桩空操作连接关闭。
    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}
