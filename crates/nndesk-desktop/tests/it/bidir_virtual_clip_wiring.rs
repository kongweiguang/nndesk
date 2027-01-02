//! 桌面端双向虚拟文件剪贴板（C↔H / H↔C）目录树映射、白名单按需窗口流与并发取消外置回归测试。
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

use nndesk_application::{
    AppError, BulkChannelKind, ControlMessage, FileTransferService,
    ports::transport::{BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_desktop::{
    host_net_diag::HOST_EXT_FEATURE_BITS,
    virtual_clip_bridge::{
        WindowedVirtualFileChunkSource, build_tree_virtual_descriptors,
        handle_viewer_virtual_file_stream, is_interactive_desktop_session, top_level_offered_files,
    },
};
use nndesk_domain::{EndpointIdentity, TransferId};
use nndesk_infrastructure::platform::virtual_file_source::{
    VirtualFileChunkSource, VirtualFileError,
};
use nndesk_protocol::{
    BulkFrame, DatagramPacket, FEAT_BIDIR_VIRTUAL_FILE_TREE, FileTransferFrame, VideoFrameHeader,
    VirtualClipboardTreeEntry,
};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// 内存全双工 `BulkStream` 端点对，支持读写并发且与真实 `IrohBulkStream` 语义完全一致。
struct MemoryDuplexBulkStream {
    tx: mpsc::UnboundedSender<Option<BulkFrame>>,
    rx: AsyncMutex<mpsc::UnboundedReceiver<Option<BulkFrame>>>,
    closed: AtomicBool,
}

impl MemoryDuplexBulkStream {
    /// 创建一对互连的内存双工 `BulkStream`。
    fn pair() -> (Self, Self) {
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
impl BulkStream for MemoryDuplexBulkStream {
    /// 向对端内存通道推送协议帧。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.tx
            .send(Some(frame.clone()))
            .map_err(|_| AppError::Transport("内存测试流对端已关闭".to_owned()))
    }

    /// 从内存通道读取下一条协议帧；收到 `None` 或通道关闭即表示对端 EOF。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        let mut rx = self.rx.lock().await;
        Ok(rx.recv().await.flatten())
    }

    /// 幂等发送 EOF 哨兵关闭当前写半部。
    async fn close(&self) -> Result<(), AppError> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(None);
        }
        Ok(())
    }
}

/// 驱动真实 `handle_viewer_virtual_file_stream` 的内存对端传输桩。
struct ShelfLoopbackTransport {
    file_transfer: Arc<FileTransferService>,
    shelf: Arc<VirtualClipboardShelf>,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl PeerTransport for ShelfLoopbackTransport {
    /// 返回确定性测试节点标识。
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("c".repeat(64)).expect("valid endpoint")
    }
    /// 测试桩控制发送。
    async fn send_control(&self, _message: &ControlMessage) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩控制接收。
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }
    /// 测试桩数据报发送。
    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩数据报接收。
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }
    /// 测试桩视频发送。
    async fn send_video_frame(&self, _h: &VideoFrameHeader, _p: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
    /// 测试桩视频接收。
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }
    /// 每次开流均在后台自动由主控端真实 `handle_viewer_virtual_file_stream` 响应按需窗口拉流。
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        assert_eq!(kind, BulkChannelKind::FileTransfer);
        let (client_end, server_end) = MemoryDuplexBulkStream::pair();
        let ft = Arc::clone(&self.file_transfer);
        let sh = Arc::clone(&self.shelf);
        let c = self.cancel.child_token();
        tokio::spawn(async move {
            let _ = handle_viewer_virtual_file_stream(&server_end, &ft, &sh, c).await;
            let _ = server_end.close().await;
        });
        Ok(Box::new(client_end))
    }
    /// 测试桩不主动接受外部流。
    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }
    /// 返回本地回环链路统计。
    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats {
            remote_addr: Some(Ipv4Addr::LOCALHOST.to_string()),
            ..PeerConnectionStats::default()
        }
    }
    /// 测试桩关闭。
    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 模拟远端阻塞响应 `StreamRangeRequest` 的挂起流桩，用于验证并发 `cancel()` `0ms` 唤醒并发送 `Cancel` 帧。
struct HangingRangeStream {
    entered_tx: Mutex<Option<std_mpsc::SyncSender<()>>>,
    cancel_notify: Arc<Notify>,
    sent_frames: Arc<Mutex<Vec<BulkFrame>>>,
}

#[async_trait::async_trait]
impl BulkStream for HangingRangeStream {
    /// 记录客户端外发帧并在看到 `Cancel` 时唤醒测试断言。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.sent_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(frame.clone());
        if matches!(
            frame,
            BulkFrame::FileTransfer(FileTransferFrame::Cancel { .. })
        ) {
            self.cancel_notify.notify_waiters();
        }
        Ok(())
    }

    /// 通知主线程读协程已进入阻塞态后挂起 30 秒。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        if let Some(tx) = self
            .entered_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(None)
    }

    /// 空操作关闭。
    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

struct HangingRangeTransport {
    entered_tx: Mutex<Option<std_mpsc::SyncSender<()>>>,
    cancel_notify: Arc<Notify>,
    sent_frames: Arc<Mutex<Vec<BulkFrame>>>,
}

#[async_trait::async_trait]
impl PeerTransport for HangingRangeTransport {
    /// 返回测试对端节点 ID。
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("d".repeat(64)).expect("valid endpoint")
    }
    /// 空操作控制发送。
    async fn send_control(&self, _message: &ControlMessage) -> Result<(), AppError> {
        Ok(())
    }
    /// 空操作控制接收。
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }
    /// 空操作数据报发送。
    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Ok(())
    }
    /// 空操作数据报接收。
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }
    /// 空操作视频发送。
    async fn send_video_frame(&self, _h: &VideoFrameHeader, _p: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
    /// 空操作视频接收。
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }
    /// 返回挂起流测试桩。
    async fn open_bulk_stream(
        &self,
        _kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        let tx = self
            .entered_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        Ok(Box::new(HangingRangeStream {
            entered_tx: Mutex::new(tx),
            cancel_notify: Arc::clone(&self.cancel_notify),
            sent_frames: Arc::clone(&self.sent_frames),
        }))
    }
    /// 不接受外部流。
    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }
    /// 返回默认统计。
    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats::default()
    }
    /// 空操作关闭。
    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 验证目录树描述符映射保留空目录、净化相对路径并过滤越界项，同时验证特性位声明包含 `FEAT_BIDIR_VIRTUAL_FILE_TREE`。
#[test]
fn tree_descriptor_mapping_preserves_empty_dirs_and_filters_traversal() {
    assert_ne!(HOST_EXT_FEATURE_BITS & FEAT_BIDIR_VIRTUAL_FILE_TREE, 0);
    let _ = is_interactive_desktop_session();

    let entries = vec![
        VirtualClipboardTreeEntry {
            relative_path: "project".to_owned(),
            remote_path: String::new(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: None,
        },
        VirtualClipboardTreeEntry {
            relative_path: "project/empty_dir".to_owned(),
            remote_path: String::new(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: None,
        },
        VirtualClipboardTreeEntry {
            relative_path: "../escape.txt".to_owned(),
            remote_path: "/etc/passwd".to_owned(),
            is_dir: false,
            size_bytes: 128,
            modified_unix_secs: None,
        },
        VirtualClipboardTreeEntry {
            relative_path: "project/src/main.rs".to_owned(),
            remote_path: "C:/work/project/src/main.rs".to_owned(),
            is_dir: false,
            size_bytes: 2048,
            modified_unix_secs: Some(1_735_000_000),
        },
        VirtualClipboardTreeEntry {
            relative_path: "readme.md".to_owned(),
            remote_path: "C:/work/readme.md".to_owned(),
            is_dir: false,
            size_bytes: 512,
            modified_unix_secs: None,
        },
    ];

    let (descs, files) = build_tree_virtual_descriptors(&entries);
    assert_eq!(descs.len(), 4);
    assert_eq!(files.len(), 4);
    assert!(descs[0].is_directory());
    assert!(files[0].is_none());
    assert!(descs[1].is_directory());
    assert!(files[1].is_none());
    assert!(!descs[2].is_directory());
    assert_eq!(descs[2].modified_unix_secs, Some(1_735_000_000));
    assert_eq!(
        files[2].as_ref().map(|f| f.remote_path.as_str()),
        Some("C:/work/project/src/main.rs")
    );
    assert_eq!(
        files[3].as_ref().map(|f| f.remote_path.as_str()),
        Some("C:/work/readme.md")
    );

    let top = top_level_offered_files(&entries);
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].file_name, "readme.md");
}

/// 验证主控端 `VirtualClipboardShelf` + `handle_viewer_virtual_file_stream` 与 `WindowedVirtualFileChunkSource`
/// 完整闭环：支持 180 KiB 顺序流式拉取、二次从 `0` 重读、跨偏移读取，且严格拒绝未供给路径越权读取。
#[test]
fn viewer_shelf_serves_authorized_windowed_stream_and_rejects_unoffered_paths() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let temp = tempfile::tempdir().expect("tempdir");
    let shared_dir = temp.path().join("bundle");
    std::fs::create_dir_all(shared_dir.join("empty")).expect("create empty dir");
    let offered_file = shared_dir.join("payload.bin");
    let secret_file = temp.path().join("secret_vault.toml");
    let payload: Vec<u8> = (0..(180 * 1024)).map(|i| ((i * 31) % 251) as u8).collect();
    std::fs::write(&offered_file, &payload).expect("write payload");
    std::fs::write(&secret_file, b"top-secret-key").expect("write secret");

    let shelf = Arc::new(VirtualClipboardShelf::new());
    let snap = shelf.offer_paths(std::slice::from_ref(&shared_dir));
    let (descs, files) = build_tree_virtual_descriptors(&snap.entries);
    let file_idx = files
        .iter()
        .position(|slot| slot.is_some())
        .expect("offered file entry");
    assert!(descs.iter().any(|d| d.is_directory()));

    let cancel = CancellationToken::new();
    let ft = Arc::new(FileTransferService::new());
    let transport: Arc<dyn PeerTransport> = Arc::new(ShelfLoopbackTransport {
        file_transfer: Arc::clone(&ft),
        shelf: Arc::clone(&shelf),
        cancel: cancel.clone(),
    });
    let source = WindowedVirtualFileChunkSource::new(
        rt.handle().clone(),
        Arc::new(move || Some(Arc::clone(&transport))),
        files,
    );

    // 1. 顺序读满 180 KiB 文件，完整字节匹配。
    let mut got = Vec::new();
    let mut offset = 0u64;
    loop {
        let chunk = source
            .read_chunk(file_idx, offset, 32 * 1024)
            .expect("sequential read");
        if chunk.is_empty() {
            break;
        }
        offset += chunk.len() as u64;
        got.extend_from_slice(&chunk);
    }
    assert_eq!(got, payload);

    // 2. 二次从偏移 0 重读首 4 KiB 与跨偏移 100 KiB 切片均准确返回。
    let reread = source.read_chunk(file_idx, 0, 4096).expect("reread at 0");
    assert_eq!(reread, payload[..4096]);
    let mid = source
        .read_chunk(file_idx, 100 * 1024, 4096)
        .expect("seek read");
    assert_eq!(mid, payload[100 * 1024..100 * 1024 + 4096]);

    // 3. 尝试越权拉取未在剪贴板货架中供给的同目录敏感文件必须被拒绝。
    rt.block_on(async {
        let (client_end, server_end) = MemoryDuplexBulkStream::pair();
        let req_id = TransferId::new();
        let secret_path: PathBuf = secret_file;
        client_end
            .send_frame(&BulkFrame::FileTransfer(
                FileTransferFrame::StreamRangeRequest {
                    transfer_id: req_id,
                    remote_path: secret_path.to_string_lossy().into_owned(),
                    offset: 0,
                    max_bytes: 1024,
                },
            ))
            .await
            .expect("send unauthorized request");
        let res = handle_viewer_virtual_file_stream(&server_end, &ft, &shelf, cancel.clone()).await;
        assert!(res.is_err(), "未供给路径严禁放行读取");
        let reply = client_end.recv_frame().await.expect("recv reject");
        assert!(matches!(
            reply,
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { transfer_id, .. }))
                if transfer_id == req_id
        ));
    });
}

/// 验证窗口流数据源在阻塞 `read_chunk` 期间并发触发 `cancel()` 能 `0ms` 唤醒并返回 `Cancelled` 且发送 `Cancel` 帧。
#[test]
fn windowed_chunk_source_cancel_during_blocking_pull_returns_immediately() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let (entered_tx, entered_rx) = std_mpsc::sync_channel(1);
    let cancel_notify = Arc::new(Notify::new());
    let sent_frames = Arc::new(Mutex::new(Vec::new()));
    let transport: Arc<dyn PeerTransport> = Arc::new(HangingRangeTransport {
        entered_tx: Mutex::new(Some(entered_tx)),
        cancel_notify: Arc::clone(&cancel_notify),
        sent_frames: Arc::clone(&sent_frames),
    });
    let entries = vec![VirtualClipboardTreeEntry {
        relative_path: "big.bin".to_owned(),
        remote_path: "C:/remote/big.bin".to_owned(),
        is_dir: false,
        size_bytes: 16 * 1024 * 1024,
        modified_unix_secs: None,
    }];
    let (_descs, files) = build_tree_virtual_descriptors(&entries);
    let source = Arc::new(WindowedVirtualFileChunkSource::new(
        rt.handle().clone(),
        Arc::new(move || Some(Arc::clone(&transport))),
        files,
    ));

    let reader_source = Arc::clone(&source);
    let reader = std::thread::spawn(move || reader_source.read_chunk(0, 0, 64 * 1024));
    entered_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("enter blocking recv_frame");

    let started = Instant::now();
    let wait_cancel = cancel_notify.notified();
    source.cancel(0);
    assert_eq!(
        reader.join().expect("join"),
        Err(VirtualFileError::Cancelled { file_index: 0 })
    );
    assert!(started.elapsed() < Duration::from_secs(1));

    rt.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(1), wait_cancel).await;
    });
    assert!(
        sent_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|f| matches!(f, BulkFrame::FileTransfer(FileTransferFrame::Cancel { .. }))),
        "并发取消必须经独立取消句柄向对端发出 FileTransferFrame::Cancel"
    );
}
