//! 主控端 `Plane3VirtualFileChunkSource` 阻塞拉流期并发取消（`cancel(file_index)`）零漏发回归测试。
//!
//! 根因复现场景：
//! 1. **分块读取期取消**：工作线程调用 `read_chunk` 进入阻塞 `recv_frame` 等待远端磁盘/慢网分块时，
//!    原实现预先 `.take()` 走了 `cursors[file_index]`，导致并发线程调用 `cancel(file_index)` 时游标槽为 `None`，
//!    永远发不出 `FileTransferFrame::Cancel` 且未主动 `close()` 子流。
//! 2. **建流握手期取消**：首次 `read_chunk` 尚在等待远端 `FileTransferFrame::Offer` 握手响应期间并发触发 `cancel(file_index)`，
//!    同样必须在 `0ms` 唤醒阻塞读并向已打开的 Plane 3 子流发出 `Cancel` 帧与关闭信号。
//!
//! @author kongweiguang

use std::{
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, BulkChannelKind, ControlMessage,
    ports::transport::{BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerTransport},
};
use nndesk_desktop::viewer_virtual_files::Plane3VirtualFileChunkSource;
use nndesk_domain::{EndpointIdentity, TransferId};
use nndesk_infrastructure::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, VirtualFileChunkSource, VirtualFileError,
};
use nndesk_protocol::{
    BulkFrame, DatagramPacket, FileTransferFrame, OfferedRemoteFile, VideoFrameHeader,
};
use tokio::sync::Notify;

#[derive(Clone, Copy, PartialEq, Eq)]
enum StallStage {
    /// 发出 `DownloadRequest` 后阻塞在等待 `Offer` 握手帧。
    WaitingOffer,
    /// 完成 `Offer -> Accept` 握手后阻塞在等待首块 `Chunk` 数据帧。
    WaitingChunk,
}

/// 模拟远端慢盘/慢网挂起的全双工 `BulkStream` 测试桩：
/// `recv_frame` 与 `send_frame` 锁完全分离（与真实 `IrohBulkStream` 一致），支持接收挂起期间并发写入 `Cancel` 帧。
struct StallingBulkStream {
    stage: StallStage,
    offer_transfer_id: TransferId,
    entered_stall_tx: Mutex<Option<std_mpsc::SyncSender<()>>>,
    close_observed: Arc<Notify>,
    sent_frames: Arc<Mutex<Vec<BulkFrame>>>,
    closed: Arc<AtomicBool>,
    offer_delivered: AtomicBool,
}

#[async_trait::async_trait]
impl BulkStream for StallingBulkStream {
    /// 保留外发帧供关闭后核对，避免仅发出 Cancel 就误判为已完成关闭。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.sent_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(frame.clone());
        Ok(())
    }

    /// 按设定挂起阶段（`WaitingOffer` 或 `WaitingChunk`）通知主线程已进入阻塞读并模拟慢速远端等待。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        if self.stage == StallStage::WaitingChunk
            && !self.offer_delivered.swap(true, Ordering::AcqRel)
        {
            return Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: self.offer_transfer_id,
                file_name: "large.iso".to_owned(),
                remote_path: "C:/remote/large.iso".to_owned(),
                total_bytes: 64 * 1024 * 1024,
                chunk_size: DEFAULT_VIRTUAL_FILE_CHUNK_BYTES as u32,
                blake3_hash: [0u8; 32],
            })));
        }

        if let Some(tx) = self
            .entered_stall_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        // 挂起模拟慢速远端 I/O（最长 15s），验证 `cancel()` 无需等待读超时即可 0ms 唤醒并送达 `Cancel` 帧。
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(None)
    }

    /// 关闭是断言的完成条件，保留一个许可让尚未开始等待的测试也能观察到它。
    async fn close(&self) -> Result<(), AppError> {
        self.closed.store(true, Ordering::Release);
        self.close_observed.notify_one();
        Ok(())
    }
}

struct StallingTransport {
    stage: StallStage,
    offer_transfer_id: TransferId,
    entered_stall_tx: Mutex<Option<std_mpsc::SyncSender<()>>>,
    close_observed: Arc<Notify>,
    sent_frames: Arc<Mutex<Vec<BulkFrame>>>,
    closed: Arc<AtomicBool>,
    opened_streams: AtomicUsize,
}

#[async_trait::async_trait]
impl PeerTransport for StallingTransport {
    /// 返回测试用固定对端节点标识。
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("b".repeat(64)).expect("valid endpoint")
    }
    /// 测试桩空操作控制流发送。
    async fn send_control(&self, _message: &ControlMessage) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩空操作控制流接收。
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
    /// 测试桩空操作视频帧发送。
    async fn send_video_frame(&self, _h: &VideoFrameHeader, _p: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩空操作视频帧接收。
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }
    /// 打开模拟阻塞读取的 `BulkChannelKind::FileTransfer` 全双工测试子流。
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        assert_eq!(kind, BulkChannelKind::FileTransfer);
        self.opened_streams.fetch_add(1, Ordering::Relaxed);
        let tx = self
            .entered_stall_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        Ok(Box::new(StallingBulkStream {
            stage: self.stage,
            offer_transfer_id: self.offer_transfer_id,
            entered_stall_tx: Mutex::new(tx),
            close_observed: Arc::clone(&self.close_observed),
            sent_frames: Arc::clone(&self.sent_frames),
            closed: Arc::clone(&self.closed),
            offer_delivered: AtomicBool::new(false),
        }))
    }
    /// 测试桩不接受入站批量子流。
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

/// 验证当 `read_chunk` 正在阻塞等待远端 `Chunk`（原代码已 `.take()` 走游标）时，
/// 另一线程调用 `cancel(0)` 必须在毫秒级唤醒阻塞读，并向活跃子流准确发出唯一一条 `FileTransferFrame::Cancel` 及 `close()`。
#[test]
fn cancel_during_in_flight_chunk_pull_immediately_sends_cancel_frame_and_closes_stream() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let expected_offer_id = TransferId::new();
    let (stall_tx, stall_rx) = std_mpsc::sync_channel(1);
    let close_observed = Arc::new(Notify::new());
    let sent_frames = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let transport: Arc<dyn PeerTransport> = Arc::new(StallingTransport {
        stage: StallStage::WaitingChunk,
        offer_transfer_id: expected_offer_id,
        entered_stall_tx: Mutex::new(Some(stall_tx)),
        close_observed: Arc::clone(&close_observed),
        sent_frames: Arc::clone(&sent_frames),
        closed: Arc::clone(&closed),
        opened_streams: AtomicUsize::new(0),
    });

    let source = Arc::new(Plane3VirtualFileChunkSource::new(
        rt.handle().clone(),
        Arc::new(move || Some(Arc::clone(&transport))),
        vec![OfferedRemoteFile {
            file_name: "large.iso".to_owned(),
            remote_path: "C:/remote/large.iso".to_owned(),
            size_bytes: 64 * 1024 * 1024,
        }],
    ));

    let reader_source = Arc::clone(&source);
    let reader_thread = std::thread::spawn(move || reader_source.read_chunk(0, 0, 64 * 1024));

    // 等待工作线程真正完成握手并进入阻塞 `recv_frame`（此时游标已被读任务独占持有）。
    stall_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("reader must enter blocking recv_frame");

    let cancel_started = Instant::now();
    source.cancel(0);
    // 重复调用 `cancel(0)` 必须幂等，不得重复发送多条 `Cancel` 帧。
    source.cancel(0);

    let read_res = reader_thread.join().expect("reader thread join");
    assert_eq!(read_res, Err(VirtualFileError::Cancelled { file_index: 0 }));
    assert!(
        cancel_started.elapsed() < Duration::from_secs(1),
        "cancel(0) 必须立即唤醒阻塞 read_chunk，不得卡满 15s 超时"
    );

    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(1), close_observed.notified())
            .await
            .expect("cancel must close the stream");
    });

    let cancel_ids: Vec<TransferId> = sent_frames
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter_map(|frame| match frame {
            BulkFrame::FileTransfer(FileTransferFrame::Cancel { transfer_id, .. }) => {
                Some(*transfer_id)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        cancel_ids,
        vec![expected_offer_id],
        "并发取消必须携带对端 Offer 的 transfer_id 发送且仅发送 1 条 FileTransferFrame::Cancel"
    );
    assert!(
        closed.load(Ordering::Acquire),
        "并发取消发送 Cancel 帧后必须关闭 Plane 3 子流"
    );
}

/// 验证首次建流尚阻塞在等待 `Offer` 握手响应期间并发触发 `cancel(0)`，同样能发出 `Cancel` 帧并关闭子流。
#[test]
fn cancel_during_initial_offer_handshake_sends_cancel_and_closes_stream() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let (stall_tx, stall_rx) = std_mpsc::sync_channel(1);
    let close_observed = Arc::new(Notify::new());
    let sent_frames = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let transport: Arc<dyn PeerTransport> = Arc::new(StallingTransport {
        stage: StallStage::WaitingOffer,
        offer_transfer_id: TransferId::new(),
        entered_stall_tx: Mutex::new(Some(stall_tx)),
        close_observed: Arc::clone(&close_observed),
        sent_frames: Arc::clone(&sent_frames),
        closed: Arc::clone(&closed),
        opened_streams: AtomicUsize::new(0),
    });

    let source = Arc::new(Plane3VirtualFileChunkSource::new(
        rt.handle().clone(),
        Arc::new(move || Some(Arc::clone(&transport))),
        vec![OfferedRemoteFile {
            file_name: "large.iso".to_owned(),
            remote_path: "C:/remote/large.iso".to_owned(),
            size_bytes: 64 * 1024 * 1024,
        }],
    ));

    let reader_source = Arc::clone(&source);
    let reader_thread = std::thread::spawn(move || reader_source.read_chunk(0, 0, 64 * 1024));

    stall_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("reader must stall waiting for Offer");

    source.cancel(0);

    let read_res = reader_thread.join().expect("reader thread join");
    assert_eq!(read_res, Err(VirtualFileError::Cancelled { file_index: 0 }));

    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(1), close_observed.notified())
            .await
            .expect("cancel must close the stream");
    });

    let frames = sent_frames.lock().unwrap_or_else(|p| p.into_inner());
    let req_id = frames
        .iter()
        .find_map(|f| match f {
            BulkFrame::FileTransfer(FileTransferFrame::DownloadRequest { transfer_id, .. }) => {
                Some(*transfer_id)
            }
            _ => None,
        })
        .expect("DownloadRequest sent");
    let cancel_count = frames
        .iter()
        .filter(|f| {
            matches!(
                f,
                BulkFrame::FileTransfer(FileTransferFrame::Cancel { transfer_id, .. })
                    if *transfer_id == req_id
            )
        })
        .count();
    assert_eq!(
        cancel_count, 1,
        "握手期取消必须按请求 transfer_id 补发唯一 Cancel 帧"
    );
    assert!(closed.load(Ordering::Acquire));
}
