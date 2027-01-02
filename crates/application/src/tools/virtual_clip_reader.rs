//! 接收端 `8 MiB` 滑动窗口虚拟文件读取器与无锁解耦取消令牌。
//!
//! 设计约束：
//! - `VirtualStreamCancelHandle` 与读取游标状态彻底分离，Explorer `IStream::Drop`、STA 线程或会话关闭调用
//!   `cancel()` 时无需等待阻塞中的读取互斥锁，0ms 唤醒本地 `.await` 并向对端发出 `FileTransferFrame::Cancel`；
//! - 每个 `8 MiB` 窗口独立完成 BLAKE3 完整性校验，跨窗口自动无缝续接直至 `declared_size`；
//! - 支持 `seek_to` / `read_chunk_at` 偏移感知重定位（同 `offer_id` 二次粘贴从 `0` 重读或消费端跨偏移读取），
//!   重定位与读取器 `Drop` 均会对未完结窗口子流补发 `Cancel` 并关闭，绝不让远端继续空推带宽。
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use nndesk_domain::TransferId;
use nndesk_protocol::{BulkChannelKind, BulkFrame, FileTransferFrame};
use tokio::sync::watch;

use crate::{
    error::AppError,
    ports::transport::{BulkStream, PeerTransport},
    tools::virtual_clip_tree::VIRTUAL_STREAM_WINDOW_BYTES,
};

/// 打开新 Plane 3 `FileTransfer` 批量子流的异步工厂闭包类型。
pub type VirtualStreamOpener = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Arc<dyn BulkStream>, AppError>> + Send>>
        + Send
        + Sync,
>;

type CancelTarget = (TransferId, Arc<dyn BulkStream>);

const CANCEL_IO_TIMEOUT: Duration = Duration::from_secs(2);

struct CancelSlot {
    target: Option<CancelTarget>,
    runtime: Option<tokio::runtime::Handle>,
}

/// 与读取锁彻底解耦的无阻塞取消令牌：支持从同步回调或会话退出路径 0ms 触发。
#[derive(Clone)]
pub struct VirtualStreamCancelHandle {
    cancel_tx: watch::Sender<bool>,
    slot: Arc<StdMutex<CancelSlot>>,
}

impl VirtualStreamCancelHandle {
    /// 与异步等待者读取同一份取消状态，避免原子标志与唤醒通道分歧。
    pub fn is_cancelled(&self) -> bool {
        *self.cancel_tx.borrow()
    }

    /// 先取得唯一的网络清理权再唤醒读取者，让同步取消和本地读返回均不受传输背压影响。
    pub fn cancel(&self) {
        let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        slot.dispatch();
        if !self.is_cancelled() {
            self.cancel_tx.send_replace(true);
        }
    }

    /// 只有完整请求才允许随后发送 Cancel；同步取消若先到，登记方负责收尾。
    fn register(&self, target: CancelTarget) {
        let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if slot.runtime.is_none() {
            slot.runtime = tokio::runtime::Handle::try_current().ok();
        }
        slot.target = Some(target);
        if self.is_cancelled() {
            slot.dispatch();
        }
    }

    /// 取消、重定位及协议终帧共用同一槽位，取走之后其余路径不得再写终帧。
    fn take_target(&self) -> Option<CancelTarget> {
        self.slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .target
            .take()
    }

    /// 握手 future 被外部丢弃时，下一次开窗及析构均能回收已经发过请求的旧流。
    fn abandon_window(&self) {
        self.slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .dispatch();
    }
}

impl CancelSlot {
    /// 注册时保留读任务的运行时，支持从 Explorer 等同步线程发起清理。
    fn dispatch(&mut self) {
        if let Some(runtime) = self.runtime.as_ref()
            && let Some((transfer_id, stream)) = self.target.take()
        {
            runtime.spawn(async move {
                send_best_effort_cancel(&stream, transfer_id).await;
            });
        }
    }
}

struct ActiveRangeWindow {
    stream: Arc<dyn BulkStream>,
    transfer_id: TransferId,
    window_end: u64,
    received_offset: u64,
    hasher: blake3::Hasher,
    pending: Vec<u8>,
    pending_pos: usize,
    window_done: bool,
}

/// 接收端 `8 MiB` 滑动窗口虚拟文件读取器：按需分段发起 `StreamRangeRequest`，每窗口独立校验 BLAKE3。
pub struct WindowedVirtualStreamReader {
    opener: VirtualStreamOpener,
    remote_path: String,
    declared_size: u64,
    window_bytes: u64,
    current_offset: u64,
    window: Option<ActiveRangeWindow>,
    cancel_handle: VirtualStreamCancelHandle,
}

impl WindowedVirtualStreamReader {
    /// 读取器和同步取消句柄共享窗口清理权；可选运行时在首次开窗时补全。
    pub fn new(
        opener: VirtualStreamOpener,
        remote_path: String,
        declared_size: u64,
        window_bytes: u64,
        runtime: Option<tokio::runtime::Handle>,
    ) -> (Self, VirtualStreamCancelHandle) {
        let (cancel_tx, _) = watch::channel(false);
        let cancel_handle = VirtualStreamCancelHandle {
            cancel_tx,
            slot: Arc::new(StdMutex::new(CancelSlot {
                target: None,
                runtime,
            })),
        };
        let reader = Self {
            opener,
            remote_path,
            declared_size,
            window_bytes: window_bytes.clamp(1024, VIRTUAL_STREAM_WINDOW_BYTES),
            current_offset: 0,
            window: None,
            cancel_handle: cancel_handle.clone(),
        };
        (reader, cancel_handle)
    }

    /// 面向 `PeerTransport` 的便捷构造器。
    pub fn for_transport(
        transport: Arc<dyn PeerTransport>,
        remote_path: String,
        declared_size: u64,
        runtime: Option<tokio::runtime::Handle>,
    ) -> (Self, VirtualStreamCancelHandle) {
        let opener: VirtualStreamOpener = Arc::new(move || {
            let peer = Arc::clone(&transport);
            Box::pin(async move {
                let boxed = peer.open_bulk_stream(BulkChannelKind::FileTransfer).await?;
                Ok(Arc::from(boxed))
            })
        });
        Self::new(
            opener,
            remote_path,
            declared_size,
            VIRTUAL_STREAM_WINDOW_BYTES,
            runtime,
        )
    }

    /// 返回当前已交付给消费端的字节偏移。
    pub fn position(&self) -> u64 {
        self.current_offset
    }

    /// 将读取游标重定位至 `offset`（允许等于 `declared_size` 表示 EOF）。
    ///
    /// 设计原因：同 `offer_id` 二次 `Ctrl+V` 会从 `0` 重读，消费端也可能跨偏移读取；偏移变化时先对尚未完结的
    /// 活动窗口在后台独立收尾，新位置的读取无需等待旧子流解除背压；偏移未变时保留当前窗口。
    pub async fn seek_to(&mut self, offset: u64) -> Result<(), AppError> {
        if self.cancel_handle.is_cancelled() {
            return Err(AppError::Cancelled("虚拟文件流已被取消".to_owned()));
        }
        if offset > self.declared_size {
            return Err(AppError::InvalidState(format!(
                "虚拟文件定位越界（请求 {offset}，文件长度 {}）",
                self.declared_size
            )));
        }
        if offset == self.current_offset {
            return Ok(());
        }
        self.window = None;
        self.cancel_handle.abandon_window();
        self.current_offset = offset;
        Ok(())
    }

    /// 偏移感知读取：供组合根直接桥接 `VirtualFileChunkSource::read_chunk(file_index, offset, max_len)`，
    /// `offset` 与当前游标不一致时自动 `seek_to` 取消旧窗口并按新偏移开窗。
    pub async fn read_chunk_at(
        &mut self,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, AppError> {
        self.seek_to(offset).await?;
        self.read_chunk(max_len).await
    }

    /// 在整次读取外等待取消，覆盖请求写入、握手及分块读取，同时避免在半截请求后追加 Cancel。
    pub async fn read_chunk(&mut self, max_len: usize) -> Result<Vec<u8>, AppError> {
        let mut cancelled = self.cancel_handle.cancel_tx.subscribe();
        tokio::select! {
            biased;
            _ = wait_watch_true(&mut cancelled) => {
                self.window = None;
                if let Some((transfer_id, stream)) = self.cancel_handle.take_target() {
                    send_best_effort_cancel(&stream, transfer_id).await;
                }
                Err(AppError::Cancelled("虚拟文件流已被取消".to_owned()))
            }
            result = self.read_window_chunk(max_len) => result,
        }
    }

    /// 仅在本次读取成功交付时推进游标，以便完整性校验或确认失败后从原偏移重试。
    async fn read_window_chunk(&mut self, max_len: usize) -> Result<Vec<u8>, AppError> {
        if max_len == 0 || self.current_offset >= self.declared_size {
            return Ok(Vec::new());
        }

        loop {
            if self.window.is_none() {
                if self.current_offset >= self.declared_size {
                    return Ok(Vec::new());
                }
                self.cancel_handle.abandon_window();
                match self.open_next_window().await {
                    Ok(window) => self.window = Some(window),
                    Err(error) => {
                        self.clear_active_window();
                        return Err(error);
                    }
                }
            }

            let Some(win) = self.window.as_mut() else {
                return Err(AppError::InvalidState("虚拟文件窗口状态丢失".to_owned()));
            };
            if win.pending_pos >= win.pending.len()
                && !win.window_done
                && let Err(err) = Self::pull_window_frame(win, &self.cancel_handle).await
            {
                self.clear_active_window();
                return Err(err);
            }

            let Some(win) = self.window.as_mut() else {
                return Err(AppError::InvalidState("虚拟文件窗口状态丢失".to_owned()));
            };
            let avail = win.pending.len().saturating_sub(win.pending_pos);
            if avail > 0 {
                let take = avail.min(max_len);
                let out = win.pending[win.pending_pos..win.pending_pos + take].to_vec();
                win.pending_pos += take;
                let next_offset = self.current_offset + take as u64;

                if next_offset == win.window_end
                    && !win.window_done
                    && let Err(err) = Self::pull_window_frame(win, &self.cancel_handle).await
                {
                    self.clear_active_window();
                    return Err(err);
                }
                if self
                    .window
                    .as_ref()
                    .is_some_and(|w| w.window_done && w.pending_pos >= w.pending.len())
                {
                    self.clear_active_window();
                }
                self.current_offset = next_offset;
                return Ok(out);
            }

            self.clear_active_window();
            if self.current_offset >= self.declared_size {
                return Ok(Vec::new());
            }
        }
    }

    /// 结束窗口后释放两处流引用，已被取消句柄接管的子流不会再次收尾。
    fn clear_active_window(&mut self) {
        self.cancel_handle.take_target();
        self.window = None;
    }

    /// 完整写出请求后才登记取消目标，避免取消帧抢在请求前或插入半截帧。
    async fn open_next_window(&mut self) -> Result<ActiveRangeWindow, AppError> {
        let req_bytes = (self.declared_size - self.current_offset).min(self.window_bytes);
        let stream = (self.opener)().await?;
        let transfer_id = TransferId::new();

        stream
            .send_frame(&BulkFrame::FileTransfer(
                FileTransferFrame::StreamRangeRequest {
                    transfer_id,
                    remote_path: self.remote_path.clone(),
                    offset: self.current_offset,
                    max_bytes: req_bytes,
                },
            ))
            .await?;

        self.cancel_handle
            .register((transfer_id, Arc::clone(&stream)));
        let frame = stream.recv_frame().await?;

        match frame {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id: id,
                total_bytes,
                ..
            })) if id == transfer_id => {
                if total_bytes != self.declared_size {
                    if let Some((id, target)) = self.cancel_handle.take_target() {
                        send_best_effort_cancel(&target, id).await;
                    }
                    return Err(AppError::Transport(format!(
                        "远端虚拟文件长度已变化（期望 {}，当前 {}）",
                        self.declared_size, total_bytes
                    )));
                }
                Ok(ActiveRangeWindow {
                    stream,
                    transfer_id,
                    window_end: self.current_offset + req_bytes,
                    received_offset: self.current_offset,
                    hasher: blake3::Hasher::new(),
                    pending: Vec::new(),
                    pending_pos: 0,
                    window_done: false,
                })
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { reason, .. })) => {
                Err(AppError::PermissionDenied(reason))
            }
            other => Err(AppError::Transport(format!(
                "窗口握手期望 Offer，收到 {other:?}"
            ))),
        }
    }

    /// 校验偏移与 BLAKE3；写出终帧前先取清理权，避免与并发取消交错写入。
    async fn pull_window_frame(
        win: &mut ActiveRangeWindow,
        cancel_handle: &VirtualStreamCancelHandle,
    ) -> Result<(), AppError> {
        win.pending.clear();
        win.pending_pos = 0;
        let frame = win.stream.recv_frame().await?;
        if cancel_handle.is_cancelled() {
            return Err(AppError::Cancelled("虚拟文件流已取消".to_owned()));
        }

        match frame {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset,
                data,
            })) if transfer_id == win.transfer_id => {
                let end = offset.checked_add(data.len() as u64);
                if offset != win.received_offset || end.is_none_or(|e| e > win.window_end) {
                    if let Some((id, target)) = cancel_handle.take_target() {
                        send_best_effort_cancel(&target, id).await;
                    }
                    return Err(AppError::Transport(
                        "收到越界或乱序的窗口数据分块".to_owned(),
                    ));
                }
                let Some(next_offset) = end else {
                    if let Some((id, target)) = cancel_handle.take_target() {
                        send_best_effort_cancel(&target, id).await;
                    }
                    return Err(AppError::Transport("窗口数据分块偏移量溢出".to_owned()));
                };
                win.hasher.update(&data);
                win.received_offset = next_offset;
                win.pending = data;
                Ok(())
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id,
                blake3_hash,
            })) if transfer_id == win.transfer_id => {
                if cancel_handle.take_target().is_none() {
                    return Err(AppError::Cancelled("虚拟文件流已被取消".to_owned()));
                }
                if win.received_offset != win.window_end
                    || *win.hasher.finalize().as_bytes() != blake3_hash
                {
                    let _ = win
                        .stream
                        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                            transfer_id,
                            reason: "窗口长度或 BLAKE3 完整性校验失败".to_owned(),
                        }))
                        .await;
                    let _ = win.stream.close().await;
                    return Err(AppError::Transport(
                        "窗口长度或 BLAKE3 完整性校验不匹配".to_owned(),
                    ));
                }
                win.stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
                        transfer_id,
                        next_offset: win.window_end,
                    }))
                    .await?;
                win.stream.close().await?;
                win.window_done = true;
                Ok(())
            }
            Some(BulkFrame::FileTransfer(
                FileTransferFrame::Cancel { reason, .. } | FileTransferFrame::Reject { reason, .. },
            )) => Err(AppError::Cancelled(reason)),
            other => Err(AppError::Transport(format!(
                "窗口拉流收到非预期帧：{other:?}"
            ))),
        }
    }
}

impl Drop for WindowedVirtualStreamReader {
    /// 读取器提前释放（Explorer 释放 `IStream`、同 `offer_id` 二次粘贴替换旧读取器等）时，
    /// 若仍有未完结活动窗口，在后台运行时补发 `Cancel` 并关闭子流，避免远端继续推流占用带宽与文件句柄。
    fn drop(&mut self) {
        self.cancel_handle.abandon_window();
    }
}

/// 异步等待 `watch::Receiver<bool>` 进入 `true` 取消态；通道关闭且未取消时挂起避免误唤醒。
pub(crate) async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// 对端停止读包时取消帧可能永远不可写；限定写入预算，并独立尝试关闭半部以释放对端句柄。
async fn send_best_effort_cancel(stream: &Arc<dyn BulkStream>, transfer_id: TransferId) {
    let cancel = BulkFrame::FileTransfer(FileTransferFrame::Cancel {
        transfer_id,
        reason: "消费端取消虚拟文件窗口拉流".to_owned(),
    });
    let _ = tokio::time::timeout(CANCEL_IO_TIMEOUT, stream.send_frame(&cancel)).await;
    let _ = tokio::time::timeout(CANCEL_IO_TIMEOUT, stream.close()).await;
}
