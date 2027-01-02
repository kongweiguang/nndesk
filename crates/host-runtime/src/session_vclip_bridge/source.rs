//! 基于 `WindowedVirtualStreamReader` 的同步虚拟文件分块拉流数据源（`session_vclip_bridge` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};

use nndesk_application::{
    AppError,
    ports::transport::PeerTransport,
    tools::{VirtualStreamCancelHandle, WindowedVirtualStreamReader},
};
use nndesk_infrastructure::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, VirtualFileChunkSource, VirtualFileError,
};
use nndesk_protocol::VirtualClipboardTreeEntry;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::HostTransportProviderFn;

const WINDOW_CHUNK_PULL_TIMEOUT: Duration = Duration::from_secs(15);

struct FileWindowSlot {
    reader: Arc<AsyncMutex<Option<WindowedVirtualStreamReader>>>,
    cancel_handle: Arc<StdMutex<Option<VirtualStreamCancelHandle>>>,
    cancelled: Arc<AtomicBool>,
    cancel_token: CancellationToken,
}

impl FileWindowSlot {
    /// 创建尚未打开窗口流的初始单文件槽位。
    fn new() -> Self {
        Self {
            reader: Arc::new(AsyncMutex::new(None)),
            cancel_handle: Arc::new(StdMutex::new(None)),
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel_token: CancellationToken::new(),
        }
    }

    /// `0ms` 无锁触发当前文件槽位取消：幂等取走独立 `cancel_handle` 发送唯一 `Cancel` 帧并立即唤醒阻塞中的 `read_chunk`。
    fn trigger_cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(cancel_handle) = self
            .cancel_handle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            cancel_handle.cancel();
        }
        self.cancel_token.cancel();
    }
}

/// 基于 `WindowedVirtualStreamReader`（`8 MiB` 窗口流 + 跨偏移重定位）的 `VirtualFileChunkSource` 同步桥接实现。
///
/// 根因防竞态设计：
/// - `FileWindowSlot::cancel_handle` 与 `reader` 异步互斥锁物理分离；创建 `WindowedVirtualStreamReader` 后立即将
///   `VirtualStreamCancelHandle` 登记至纯同步短锁槽位并在全读取周期驻留（绝不 `.take()` 移走）；
/// - 当 Explorer 后台工作线程阻塞在 `read_chunk_at` 时，任意线程调用 `cancel(file_index)` 无需等待 `reader` 锁释放，
///   即可 `0ms` 触发 `VirtualStreamCancelHandle::cancel()` 向对端发送 `FileTransferFrame::Cancel` 并唤醒阻塞读。
pub struct WindowedBulkVirtualFileSource {
    runtime: tokio::runtime::Handle,
    transport_provider: HostTransportProviderFn,
    entries: Vec<VirtualClipboardTreeEntry>,
    slots: Vec<FileWindowSlot>,
}

impl WindowedBulkVirtualFileSource {
    /// 使用指定 Tokio 运行时句柄、动态传输提供器与已校验目录树条目构造窗口流数据源。
    pub fn new(
        runtime: tokio::runtime::Handle,
        transport_provider: HostTransportProviderFn,
        entries: Vec<VirtualClipboardTreeEntry>,
    ) -> Self {
        let slots = (0..entries.len()).map(|_| FileWindowSlot::new()).collect();
        Self {
            runtime,
            transport_provider,
            entries,
            slots,
        }
    }

    /// 绑定固定 `Arc<dyn PeerTransport>` 构造窗口流数据源（供入站会话挂载与单元测试复用）。
    pub fn for_transport(
        runtime: tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        entries: Vec<VirtualClipboardTreeEntry>,
    ) -> Self {
        let provider: HostTransportProviderFn = Arc::new(move || Some(Arc::clone(&transport)));
        Self::new(runtime, provider, entries)
    }

    /// 批量取消当前数据源管理的全部文件窗口流（幂等，用于新 Offer 替换或会话退出回收）。
    pub fn cancel_all(&self) {
        for idx in 0..self.slots.len() {
            self.cancel(idx);
        }
    }

    /// 在有界超时内驱动单次窗口拉流并支持 `cancel_token` `0ms` 即时唤醒中止；超时时主动中止对端活动窗口。
    fn run_blocking_pull<T, Fut>(&self, file_index: usize, fut: Fut) -> Result<T, VirtualFileError>
    where
        T: Send + 'static,
        Fut: std::future::Future<Output = Result<T, VirtualFileError>> + Send + 'static,
    {
        let (tx, rx) = std_mpsc::sync_channel(1);
        let cancel_tok = self.slots[file_index].cancel_token.clone();
        let join = self.runtime.spawn(async move {
            let res = tokio::select! {
                biased;
                _ = cancel_tok.cancelled() => Err(VirtualFileError::Cancelled { file_index }),
                out = fut => out,
            };
            let _ = tx.send(res);
        });
        match rx.recv_timeout(WINDOW_CHUNK_PULL_TIMEOUT) {
            Ok(res) => res,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                join.abort();
                if let Some(cancel_handle) = self.slots[file_index]
                    .cancel_handle
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                {
                    cancel_handle.cancel();
                }
                Err(VirtualFileError::TimedOut {
                    file_index,
                    reason: "等待对端 Plane 3 窗口文件分块超过 15 秒".to_owned(),
                })
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                join.abort();
                Err(VirtualFileError::Disconnected {
                    file_index,
                    reason: "本地异步运行时已退出".to_owned(),
                })
            }
        }
    }
}

/// 将应用层 `WindowedVirtualStreamReader` 错误精准映射为平台层 `VirtualFileError` 语义。
fn map_reader_error(file_index: usize, err: AppError) -> VirtualFileError {
    match err {
        AppError::Cancelled(_) => VirtualFileError::Cancelled { file_index },
        AppError::Timeout(reason) => VirtualFileError::TimedOut { file_index, reason },
        AppError::Transport(reason) => VirtualFileError::Disconnected { file_index, reason },
        other => VirtualFileError::RemoteIo {
            file_index,
            reason: other.to_string(),
        },
    }
}

impl VirtualFileChunkSource for WindowedBulkVirtualFileSource {
    /// 同步拉取指定目录树文件在 `offset` 处至多 `max_len`（上限 `64 KiB`）字节；支持顺序续窗、跨偏移重定位与 `0ms` 并发取消。
    fn read_chunk(
        &self,
        file_index: usize,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, VirtualFileError> {
        let total_files = self.entries.len();
        let Some(entry) = self.entries.get(file_index) else {
            return Err(VirtualFileError::InvalidFileIndex {
                file_index,
                total_files,
            });
        };
        let slot = &self.slots[file_index];
        if slot.cancelled.load(Ordering::Acquire) {
            return Err(VirtualFileError::Cancelled { file_index });
        }
        if entry.is_dir || max_len == 0 || offset >= entry.size_bytes {
            return Ok(Vec::new());
        }

        let cap_len = max_len.min(DEFAULT_VIRTUAL_FILE_CHUNK_BYTES);
        let reader_arc = Arc::clone(&slot.reader);
        let cancel_handle_slot = Arc::clone(&slot.cancel_handle);
        let cancelled = Arc::clone(&slot.cancelled);
        let transport_provider = Arc::clone(&self.transport_provider);
        let remote_path = entry.remote_path.clone();
        let size_bytes = entry.size_bytes;
        let runtime = self.runtime.clone();

        self.run_blocking_pull(file_index, async move {
            let mut guard = reader_arc.lock().await;
            if cancelled.load(Ordering::Acquire) {
                return Err(VirtualFileError::Cancelled { file_index });
            }
            if guard.is_none() {
                let transport =
                    (transport_provider)().ok_or_else(|| VirtualFileError::Disconnected {
                        file_index,
                        reason: "远控会话已断开".to_owned(),
                    })?;
                let (reader, cancel_handle) = WindowedVirtualStreamReader::for_transport(
                    transport,
                    remote_path,
                    size_bytes,
                    Some(runtime),
                );
                if cancelled.load(Ordering::Acquire) {
                    cancel_handle.cancel();
                    return Err(VirtualFileError::Cancelled { file_index });
                }
                *cancel_handle_slot.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(cancel_handle.clone());
                if cancelled.load(Ordering::Acquire) {
                    if let Some(taken) = cancel_handle_slot
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take()
                    {
                        taken.cancel();
                    }
                    return Err(VirtualFileError::Cancelled { file_index });
                }
                *guard = Some(reader);
            }
            let Some(reader) = guard.as_mut() else {
                return Err(VirtualFileError::Cancelled { file_index });
            };
            reader
                .read_chunk_at(offset, cap_len)
                .await
                .map_err(|err| map_reader_error(file_index, err))
        })
    }

    /// 幂等中止指定文件的窗口拉流：无需等待读锁释放即 `0ms` 触发 `Cancel` 帧发送并唤醒阻塞读。
    fn cancel(&self, file_index: usize) {
        if let Some(slot) = self.slots.get(file_index) {
            slot.trigger_cancel();
        }
    }
}
