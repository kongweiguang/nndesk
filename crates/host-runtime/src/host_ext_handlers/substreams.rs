//! 受并发上限与有界通道约束的 WebRTC `nndesk-bulk` 子流表与异步背压适配器（`host_ext_handlers` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_net::WebRtcHostBridge;
use nndesk_proto::BulkFrame;
use nndesk_session_core::{AppError, BulkChannelKind};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

const MAX_CLOSED_SUBSTREAM_TOMBSTONES: usize = 256;
/// 单会话 WebRTC `nndesk-bulk` 并发子流硬上限，阻断对端海量开流帧耗尽宿主内存（B02）。
pub const MAX_ACTIVE_BULK_SUBSTREAMS: usize = 32;
/// 单条 WebRTC `nndesk-bulk` 入站子流有界队列容量，慢消费者溢出时复位该子流并向接收端报告传输错误而不阻塞控制面（B02）。
pub const BULK_SUBSTREAM_CHANNEL_CAPACITY: usize = 256;

/// 单条 WebRTC `nndesk-bulk` 入站子流投递裁决结果。
#[derive(Debug, PartialEq, Eq)]
pub enum BulkDispatchOutcome {
    /// 已投递到既有活跃子流的有界队列。
    Delivered,
    /// 已接受合法首帧并创建新子流接收端。
    Opened,
    /// 已关闭或已复位的子流残余帧，静默丢弃。
    IgnoredTombstoned,
    /// 非法首帧、超出并发子流上限或单子流队列满溢，已复位并记入 Tombstone。
    ResetAndTombstoned(&'static str),
}

/// 新建有界批量子流返回的接收端与共享溢出错误锁存标志。
pub type OpenedBulkSubstream = (mpsc::Receiver<BulkFrame>, Arc<AtomicBool>);

struct ActiveBulkSubstream {
    tx: mpsc::Sender<BulkFrame>,
    overflowed: Arc<AtomicBool>,
}

/// 受并发上限与有界通道约束的 WebRTC `nndesk-bulk` 子流表（B02 核心防线）。
///
/// 设计约束：
/// - 任何新子流必须同时满足「首帧合法」且「当前活跃子流数 < `MAX_ACTIVE_BULK_SUBSTREAMS`」；
/// - 向活跃子流投递时统一使用 `try_send`，队列满溢时先置位 `overflowed` 错误锁存再摘除并记入
///   Tombstone（使接收端返回 `Err(AppError::Transport("bulk substream buffer overflow"))` 而非伪 EOF `Ok(None)`），
///   既将单会话内存锁定在 `32 * 256` 帧以内，又避免单条慢磁盘子流拖死同循环的键鼠/控制事件。
pub struct BoundedBulkSubstreams {
    active: HashMap<u32, ActiveBulkSubstream>,
    tombstones: BoundedStreamTombstones,
}

impl Default for BoundedBulkSubstreams {
    fn default() -> Self {
        Self::new()
    }
}

impl BoundedBulkSubstreams {
    /// 创建空的有界子流分发器。
    pub fn new() -> Self {
        Self {
            active: HashMap::new(),
            tombstones: BoundedStreamTombstones::new(),
        }
    }

    /// 返回当前活跃子流数量。
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// 判断 `stream_id` 是否已进入复位/关闭 Tombstone。
    pub fn is_tombstoned(&self, stream_id: u32) -> bool {
        self.tombstones.contains(stream_id)
    }

    /// 将指定子流标记为已关闭并释放其发送端，唤醒接收端 EOF。
    pub fn close_and_tombstone(&mut self, stream_id: u32) {
        self.active.remove(&stream_id);
        self.tombstones.insert(stream_id);
    }

    /// 退出循环时清空全部活跃子流发送端，确保所有工作任务及时收到 EOF。
    pub fn clear(&mut self) {
        self.active.clear();
    }

    /// 尝试向既有子流投递帧或按策略新建有界子流；新建成功时返回 `(Opened, Some(rx))`。
    pub fn dispatch(
        &mut self,
        stream_id: u32,
        frame: BulkFrame,
        is_valid_opening: bool,
    ) -> (BulkDispatchOutcome, Option<mpsc::Receiver<BulkFrame>>) {
        let (outcome, opened) = self.dispatch_with_overflow(stream_id, frame, is_valid_opening);
        (outcome, opened.map(|(rx, _)| rx))
    }

    /// 与 [`Self::dispatch`] 相同，但额外返回随子流共享的溢出错误锁存标志，确保队列满溢绝不伪装成正常 EOF。
    pub fn dispatch_with_overflow(
        &mut self,
        stream_id: u32,
        frame: BulkFrame,
        is_valid_opening: bool,
    ) -> (BulkDispatchOutcome, Option<OpenedBulkSubstream>) {
        if self.tombstones.contains(stream_id) {
            return (BulkDispatchOutcome::IgnoredTombstoned, None);
        }
        if let Some(sub) = self.active.get(&stream_id) {
            return match sub.tx.try_send(frame) {
                Ok(()) => (BulkDispatchOutcome::Delivered, None),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // 必须在摘除 Sender 唤醒接收端之前 Release 写入溢出锁存，防止 recv_frame 竞态误读为正常 EOF。
                    sub.overflowed.store(true, Ordering::Release);
                    self.close_and_tombstone(stream_id);
                    (
                        BulkDispatchOutcome::ResetAndTombstoned("substream queue overflow"),
                        None,
                    )
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.close_and_tombstone(stream_id);
                    (
                        BulkDispatchOutcome::ResetAndTombstoned("substream closed"),
                        None,
                    )
                }
            };
        }
        if !is_valid_opening {
            self.tombstones.insert(stream_id);
            return (
                BulkDispatchOutcome::ResetAndTombstoned("invalid opening frame"),
                None,
            );
        }
        if self.active.len() >= MAX_ACTIVE_BULK_SUBSTREAMS {
            self.tombstones.insert(stream_id);
            return (
                BulkDispatchOutcome::ResetAndTombstoned("max active substreams exceeded"),
                None,
            );
        }
        let (tx, rx) = mpsc::channel(BULK_SUBSTREAM_CHANNEL_CAPACITY);
        if tx.try_send(frame).is_err() {
            self.tombstones.insert(stream_id);
            return (
                BulkDispatchOutcome::ResetAndTombstoned("initial enqueue failed"),
                None,
            );
        }
        let overflowed = Arc::new(AtomicBool::new(false));
        self.active.insert(
            stream_id,
            ActiveBulkSubstream {
                tx,
                overflowed: Arc::clone(&overflowed),
            },
        );
        (BulkDispatchOutcome::Opened, Some((rx, overflowed)))
    }
}

struct BoundedStreamTombstones {
    order: VecDeque<u32>,
}

impl BoundedStreamTombstones {
    fn new() -> Self {
        Self {
            order: VecDeque::with_capacity(MAX_CLOSED_SUBSTREAM_TOMBSTONES),
        }
    }

    fn contains(&self, stream_id: u32) -> bool {
        self.order.contains(&stream_id)
    }

    fn insert(&mut self, stream_id: u32) {
        if self.contains(stream_id) {
            return;
        }
        if self.order.len() >= MAX_CLOSED_SUBSTREAM_TOMBSTONES {
            self.order.pop_front();
        }
        self.order.push_back(stream_id);
    }
}

pub(super) type SubstreamCloseHook = Arc<dyn Fn(u32) + Send + Sync>;

pub(super) struct WebRtcSubstreamBulkAdapter {
    pub(super) bridge: WebRtcHostBridge,
    pub(super) kind: BulkChannelKind,
    pub(super) stream_id: u32,
    pub(super) rx: AsyncMutex<mpsc::Receiver<BulkFrame>>,
    pub(super) overflowed: Arc<AtomicBool>,
    pub(super) on_close: SubstreamCloseHook,
}

impl nndesk_session_core::ports::transport::BulkStream for WebRtcSubstreamBulkAdapter {
    fn send_frame<'life0, 'life1, 'async_trait>(
        &'life0 self,
        frame: &'life1 BulkFrame,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), AppError>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if self
                .bridge
                .send_bulk_frame(self.kind, self.stream_id, frame)
                .await?
            {
                Ok(())
            } else {
                Err(AppError::Transport(
                    "WebRTC nndesk-bulk 通道未就绪或已回退".to_owned(),
                ))
            }
        })
    }

    fn recv_frame<'life0, 'async_trait>(
        &'life0 self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<BulkFrame>, AppError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            match self.rx.lock().await.recv().await {
                Some(frame) => Ok(Some(frame)),
                None if self.overflowed.load(Ordering::Acquire) => Err(AppError::Transport(
                    "bulk substream buffer overflow".to_owned(),
                )),
                None => Ok(None),
            }
        })
    }

    fn close<'life0, 'async_trait>(
        &'life0 self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), AppError>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            (self.on_close)(self.stream_id);
            Ok(())
        })
    }
}
