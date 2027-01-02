//! Wave 4 复审回归：`WindowedVirtualStreamReader` 跨偏移重定位、同 `offer_id` 二次从 `0` 重读，
//! 以及读取器提前 `Drop` 时对未完结窗口补发 `Cancel`。
//!
//! @author kongweiguang

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, BulkFrame, FileTransferService,
    ports::transport::BulkStream,
    tools::{VirtualClipboardShelf, VirtualStreamOpener, WindowedVirtualStreamReader},
};
use nndesk_protocol::FileTransferFrame;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use uuid::Uuid;

/// 测试窗口大小（256 KiB），用小窗口在几百 KiB 内覆盖多窗口切换。
const WINDOW: u64 = 256 * 1024;

/// 每次开窗后服务端任务的结束结果，按开窗顺序追加。
type ServeOutcomes = Arc<StdMutex<Vec<Result<u64, AppError>>>>;

/// 单方向容量受限的内存 `BulkStream`：消费端停读后服务端必然阻塞在写出 `Chunk`。
struct BackpressuredBulkStream {
    tx: mpsc::Sender<BulkFrame>,
    rx: AsyncMutex<mpsc::Receiver<BulkFrame>>,
}

impl BackpressuredBulkStream {
    /// 构造一对互联的背压流（客户端半部, 服务端半部）。
    fn pair(capacity: usize) -> (Arc<Self>, Arc<Self>) {
        let (a_tx, b_rx) = mpsc::channel(capacity);
        let (b_tx, a_rx) = mpsc::channel(capacity);
        let a = Self {
            tx: a_tx,
            rx: AsyncMutex::new(a_rx),
        };
        let b = Self {
            tx: b_tx,
            rx: AsyncMutex::new(b_rx),
        };
        (Arc::new(a), Arc::new(b))
    }
}

#[async_trait::async_trait]
impl BulkStream for BackpressuredBulkStream {
    /// 发送一帧，对端已释放时返回传输错误。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.tx
            .send(frame.clone())
            .await
            .map_err(|_| AppError::Transport("背压测试流对端已释放".to_owned()))
    }

    /// 接收一帧，对端全部发送端释放后返回 `None`。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self.rx.lock().await.recv().await)
    }

    /// 内存流无需显式半关闭。
    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 测试夹具：临时源文件、已授权货架、计数开窗器与服务端结果收集器。
struct Fixture {
    dir: PathBuf,
    path: PathBuf,
    expected: Vec<u8>,
    opener: VirtualStreamOpener,
    opens: Arc<AtomicUsize>,
    outcomes: ServeOutcomes,
}

impl Drop for Fixture {
    /// 测试结束递归清理临时目录。
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// 构造长度为 `len` 的源文件，并返回每次开窗都经真实 `serve_shelf_stream_range_request` 服务的夹具。
fn fixture(tag: &str, len: usize) -> Fixture {
    let dir = std::env::temp_dir().join(format!("nndesk-vseek-{tag}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("payload.bin");
    let expected: Vec<u8> = (0..len)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8)
        .collect();
    fs::write(&path, &expected).expect("write payload");

    let shelf = Arc::new(VirtualClipboardShelf::new());
    shelf.offer_paths(std::slice::from_ref(&path));
    let svc = Arc::new(FileTransferService::new());
    let opens = Arc::new(AtomicUsize::new(0));
    let outcomes: ServeOutcomes = Arc::default();
    let (opens_c, outcomes_c) = (Arc::clone(&opens), Arc::clone(&outcomes));
    let opener: VirtualStreamOpener = Arc::new(move || {
        let (shelf, svc) = (Arc::clone(&shelf), Arc::clone(&svc));
        let (opens, outcomes) = (Arc::clone(&opens_c), Arc::clone(&outcomes_c));
        Box::pin(async move {
            opens.fetch_add(1, Ordering::AcqRel);
            let (client, server) = BackpressuredBulkStream::pair(2);
            tokio::spawn(async move {
                if let Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
                    transfer_id,
                    remote_path,
                    offset,
                    max_bytes,
                }))) = server.recv_frame().await
                {
                    let res = svc
                        .serve_shelf_stream_range_request(
                            &shelf,
                            server.as_ref(),
                            transfer_id,
                            remote_path,
                            (offset, max_bytes),
                            None,
                        )
                        .await;
                    outcomes.lock().expect("outcomes lock").push(res);
                }
            });
            let stream: Arc<dyn BulkStream> = client;
            Ok(stream)
        })
    });
    Fixture {
        dir,
        path,
        expected,
        opener,
        opens,
        outcomes,
    }
}

/// 基于夹具构造窗口读取器。
fn reader_for(fx: &Fixture) -> WindowedVirtualStreamReader {
    WindowedVirtualStreamReader::new(
        Arc::clone(&fx.opener),
        fx.path.to_string_lossy().into_owned(),
        fx.expected.len() as u64,
        WINDOW,
        Some(tokio::runtime::Handle::current()),
    )
    .0
}

/// 在 3s 内取出最早一条服务端结束结果；超时说明服务端仍在空推流，未收到消费端取消。
async fn wait_first_outcome(outcomes: &ServeOutcomes) -> Result<u64, AppError> {
    for _ in 0..300 {
        {
            let mut guard = outcomes.lock().expect("outcomes lock");
            if !guard.is_empty() {
                return guard.remove(0);
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("服务端 3s 内未退出：未收到消费端取消");
}

/// 断言服务端结果为消费端主动发送的 `Cancel`（而非仅因流释放被动退出）。
fn assert_consumer_cancel(outcome: &Result<u64, AppError>) {
    assert!(
        matches!(outcome, Err(AppError::Cancelled(reason)) if reason.contains("消费端取消")),
        "服务端必须收到消费端显式 Cancel：{outcome:?}"
    );
}

#[tokio::test]
async fn seek_cancels_unfinished_window_rereads_from_zero_and_jumps_across_offsets() {
    let fx = fixture("seek", (WINDOW as usize) * 3 + 777);
    let mut reader = reader_for(&fx);

    // 首次粘贴只读约 96 KiB 便放弃，窗口 1 仍未完结且服务端阻塞在写出
    let mut head = Vec::new();
    while head.len() < 96 * 1024 {
        head.extend(reader.read_chunk(32 * 1024).await.expect("head chunk"));
    }
    assert_eq!(head[..], fx.expected[..head.len()]);

    // 同 offer 二次粘贴从 0 重读：旧窗口必须立即收到 Cancel 退出
    reader.seek_to(0).await.expect("seek to zero");
    assert_eq!(reader.position(), 0);
    assert_consumer_cancel(&wait_first_outcome(&fx.outcomes).await);

    let mut full = Vec::with_capacity(fx.expected.len());
    loop {
        let chunk = reader
            .read_chunk_at(full.len() as u64, 64 * 1024)
            .await
            .expect("reread chunk");
        if chunk.is_empty() {
            break;
        }
        full.extend(chunk);
    }
    assert_eq!(full, fx.expected);

    // 跨偏移跳读：按新偏移开窗且数据与源文件对应位置一致
    let jump = WINDOW * 2 + 5;
    let piece = reader.read_chunk_at(jump, 1000).await.expect("jump read");
    assert!(!piece.is_empty());
    let start = jump as usize;
    assert_eq!(piece[..], fx.expected[start..start + piece.len()]);

    let eof = fx.expected.len() as u64;
    assert!(reader.read_chunk_at(eof, 16).await.expect("eof").is_empty());
    assert!(matches!(
        reader.seek_to(eof + 1).await,
        Err(AppError::InvalidState(_))
    ));
    // 1 个被放弃窗口 + 4 个完整重读窗口 + 1 个跳读窗口
    assert_eq!(fx.opens.load(Ordering::Acquire), 6);
}

#[tokio::test]
async fn dropping_reader_mid_window_sends_cancel_so_server_stops_immediately() {
    let fx = fixture("drop", (WINDOW as usize) * 2);
    let mut reader = reader_for(&fx);
    let first = reader.read_chunk(16 * 1024).await.expect("first chunk");
    assert_eq!(first[..], fx.expected[..first.len()]);

    drop(reader);
    assert_consumer_cancel(&wait_first_outcome(&fx.outcomes).await);
    assert_eq!(fx.opens.load(Ordering::Acquire), 1);
}

/// 按请求偏移返回两字节文件的剩余内容；可关闭服务端读半部以精确注入末块 Ack 写失败。
async fn serve_tiny_window(server: &BackpressuredBulkStream, fail_ack: bool) -> u64 {
    let Some(BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
        transfer_id,
        offset,
        ..
    })) = server.recv_frame().await.expect("request")
    else {
        panic!("expected range request")
    };
    if fail_ack {
        server.rx.lock().await.close();
    }
    let data = [7, 8][offset as usize..].to_vec();
    let hash = *blake3::hash(&data).as_bytes();
    for frame in [
        FileTransferFrame::Offer {
            transfer_id,
            file_name: "tiny".into(),
            remote_path: "tiny".into(),
            total_bytes: 2,
            chunk_size: 2,
            blake3_hash: [0; 32],
        },
        FileTransferFrame::Chunk {
            transfer_id,
            offset,
            data,
        },
        FileTransferFrame::Complete {
            transfer_id,
            blake3_hash: hash,
        },
    ] {
        server
            .send_frame(&BulkFrame::FileTransfer(frame))
            .await
            .expect("frame");
    }
    offset
}

/// 每次开窗交付独立子流，使旧窗口的背压或故障不影响重试窗口。
fn tiny_reader(clients: Vec<Arc<BackpressuredBulkStream>>) -> WindowedVirtualStreamReader {
    let clients = StdMutex::new(clients.into_iter());
    let opener: VirtualStreamOpener = Arc::new(move || {
        let stream: Arc<dyn BulkStream> = clients.lock().unwrap().next().expect("unused stream");
        Box::pin(async move { Ok(stream) })
    });
    WindowedVirtualStreamReader::new(opener, "tiny".into(), 2, WINDOW, None).0
}

/// 第一字节已经交付，尾块 Ack 写失败后必须从第二字节重新发起请求。
#[tokio::test]
async fn failed_final_ack_retries_from_last_delivered_offset() {
    let (first, failed_peer) = BackpressuredBulkStream::pair(3);
    let (second, retry_peer) = BackpressuredBulkStream::pair(3);
    let mut reader = tiny_reader(vec![first, second]);
    let (head, offset) = tokio::join!(reader.read_chunk(1), serve_tiny_window(&failed_peer, true));
    assert_eq!((head.unwrap(), offset), (vec![7], 0));
    assert!(matches!(
        reader.read_chunk(1).await,
        Err(AppError::Transport(_))
    ));
    assert_eq!(reader.position(), 1);
    let (tail, offset) = tokio::join!(reader.read_chunk(1), serve_tiny_window(&retry_peer, false));
    assert_eq!((tail.unwrap(), offset, reader.position()), (vec![8], 1, 2));
}

/// 旧窗口的反向流完全写满时，重定位仍可完成，随后恢复流量时旧请求收到取消。
#[tokio::test]
async fn seek_is_independent_of_old_window_write_capacity() {
    let (client, peer) = BackpressuredBulkStream::pair(3);
    let mut reader = tiny_reader(vec![client.clone()]);
    let (head, _) = tokio::join!(reader.read_chunk(1), serve_tiny_window(&peer, false));
    assert_eq!(head.unwrap(), vec![7]);
    let held = client.tx.reserve_many(3).await.unwrap();
    tokio::time::timeout(Duration::from_millis(500), reader.seek_to(0))
        .await
        .expect("seek blocked")
        .unwrap();
    assert_eq!(reader.position(), 0);
    drop(held);
    assert!(matches!(
        tokio::time::timeout(Duration::from_millis(500), peer.recv_frame())
            .await
            .expect("Cancel")
            .unwrap(),
        Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { .. }))
    ));
}
