//! `webrtc-host` 有序可靠 DataChannel（`nndesk-ctrl` / `nndesk-bulk`）基于 `ChannelBufferedAmountLow`
//! 的无损异步背压发送队列与无损入站事件缓冲器。
//!
//! 设计原因与关键不变量：
//! - **严禁静默丢弃可靠分片**：当 `str0m` 4 MiB SCTP 发送窗口写满（`ch.write() -> Ok(false)`）时，
//!   未写出的分片必须原位保留在队首，待 `Event::ChannelBufferedAmountLow` 或入站 SCTP SACK 释放空间后按严格 FIFO 续写；
//! - **端到端异步背压流控**：当单通道 `buffered_amount > WEBRTC_RELIABLE_HIGH_WATER_BYTES (1 MiB)` 或仍有待写分片时，
//!   `send_bulk_frame().await` / `send_control().await` 的 `oneshot` 完成凭证将挂起，直至水位回落至低水位阈值后唤醒，
//!   即使传输数十 GiB 大文件也能将内存严格收敛在 ~1 MiB 量级；
//! - **入站可靠事件零 `try_send` 丢包**：`Control` / `Bulk` / `FallbackToRelay` 与 Plane 0 信令在下游 `mpsc::Sender`
//!   瞬时满载时自动进入保序待投递队列，并在事件循环 `reserve()` 就绪时无损排空。
//!
//! @author kongweiguang

use std::{collections::VecDeque, time::Duration};

use nndesk_session_core::AppError;
use str0m::{Rtc, channel::ChannelId};
use tokio::sync::{mpsc, oneshot};

/// 可靠 DataChannel（`nndesk-ctrl` / `nndesk-bulk`）触发异步背压挂起的高水位阈值（1 MiB）。
pub const WEBRTC_RELIABLE_HIGH_WATER_BYTES: usize = 1024 * 1024;
/// 配置给 `str0m::Channel::set_buffered_amount_low_threshold` 的唤醒低水位阈值（256 KiB）。
pub const WEBRTC_RELIABLE_LOW_WATER_BYTES: usize = 256 * 1024;
/// 非阻塞 `try_send_*` 路径允许在应用层暂存的未刷入 SCTP 字节硬上限（16 MiB，防无 `.await` 调用方无限堆积内存）。
pub const WEBRTC_RELIABLE_QUEUE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// 入站可靠事件队列安全上限（防止极端死锁消费者导致无界内存增长）。
const MAX_PENDING_RELIABLE_INBOUND_ITEMS: usize = 8192;

pub(crate) type ReliableWriteAck = oneshot::Sender<Result<(), AppError>>;

struct QueuedReliableMessage {
    chunks: VecDeque<Vec<u8>>,
    remaining_bytes: usize,
    ack: Option<ReliableWriteAck>,
}

/// 单条有序可靠 DataChannel 的无损分片刷写与 `ChannelBufferedAmountLow` 背压唤醒队列。
#[derive(Default)]
pub(crate) struct ReliableChannelTxQueue {
    entries: VecDeque<QueuedReliableMessage>,
    queued_bytes: usize,
    high_water_tripped: bool,
    low_water_waiters: VecDeque<ReliableWriteAck>,
}

impl ReliableChannelTxQueue {
    /// 在 `Event::ChannelOpen` 到达时挂载 `buffered_amount_low_threshold` 并立即刷写可能已预入队的分片。
    pub(crate) fn on_channel_open(&mut self, rtc: &mut Rtc, cid: ChannelId) {
        if let Some(mut ch) = rtc.channel(cid) {
            ch.set_buffered_amount_low_threshold(WEBRTC_RELIABLE_LOW_WATER_BYTES);
        }
        self.flush(rtc, Some(cid));
    }

    /// 在 `Event::ChannelBufferedAmountLow` 触发时继续刷写挂起分片并唤醒背压等待者。
    pub(crate) fn on_buffered_amount_low(&mut self, rtc: &mut Rtc, cid: Option<ChannelId>) {
        self.flush(rtc, cid);
    }

    /// 返回当前是否仍有尚未写进 `str0m` SCTP 缓冲区的挂起分片或待唤醒的背压调用方。
    pub(crate) fn has_pending(&self) -> bool {
        !self.entries.is_empty() || !self.low_water_waiters.is_empty()
    }

    /// 将已拆分为 `<= 15KiB` 的可靠消息分片序列排入发送队列并尝试立即刷入 `str0m` SCTP。
    pub(crate) fn enqueue(
        &mut self,
        chunks: Vec<Vec<u8>>,
        ack: Option<ReliableWriteAck>,
        rtc: &mut Rtc,
        cid: Option<ChannelId>,
    ) {
        let Some(active_cid) = cid else {
            if let Some(tx) = ack {
                let _ = tx.send(Err(AppError::Transport(
                    "WebRTC 可靠 DataChannel 尚未就绪或已关闭".to_owned(),
                )));
            }
            return;
        };

        let msg_bytes: usize = chunks.iter().map(Vec::len).sum();
        if self.queued_bytes.saturating_add(msg_bytes) > WEBRTC_RELIABLE_QUEUE_MAX_BYTES {
            if let Some(tx) = ack {
                let _ = tx.send(Err(AppError::Transport(
                    "WebRTC 可靠 DataChannel 待发队列超过 16MiB 安全上限".to_owned(),
                )));
            }
            return;
        }

        self.queued_bytes = self.queued_bytes.saturating_add(msg_bytes);
        self.entries.push_back(QueuedReliableMessage {
            chunks: VecDeque::from(chunks),
            remaining_bytes: msg_bytes,
            ack,
        });
        self.flush(rtc, Some(active_cid));
    }

    /// 尽可能多地将队首分片按序写入 `str0m` SCTP；一旦 SCTP 空间不足（`Ok(false)`）立即原位停住不丢片，
    /// 并在 SCTP 缓冲水位处于安全区间时唤醒已完成分片入队的异步发送方。
    pub(crate) fn flush(&mut self, rtc: &mut Rtc, cid: Option<ChannelId>) {
        let Some(active_cid) = cid else {
            return;
        };
        let Some(mut ch) = rtc.channel(active_cid) else {
            self.fail_all("WebRTC 可靠 DataChannel 已断开");
            return;
        };
        ch.set_buffered_amount_low_threshold(WEBRTC_RELIABLE_LOW_WATER_BYTES);

        while let Some(front) = self.entries.front_mut() {
            while let Some(chunk) = front.chunks.front() {
                match ch.write(true, chunk) {
                    Ok(true) => {
                        let written_len = chunk.len();
                        front.chunks.pop_front();
                        front.remaining_bytes = front.remaining_bytes.saturating_sub(written_len);
                        self.queued_bytes = self.queued_bytes.saturating_sub(written_len);
                    }
                    Ok(false) => {
                        ch.set_buffered_amount_low_threshold(WEBRTC_RELIABLE_LOW_WATER_BYTES);
                        return;
                    }
                    Err(err) => {
                        self.fail_all(&format!("写入 WebRTC 可靠 DataChannel 失败：{err}"));
                        return;
                    }
                }
            }

            let Some(completed) = self.entries.pop_front() else {
                break;
            };
            if let Some(ack_tx) = completed.ack {
                self.low_water_waiters.push_back(ack_tx);
            }
        }

        let buffered = ch.buffered_amount();
        if buffered > WEBRTC_RELIABLE_HIGH_WATER_BYTES {
            self.high_water_tripped = true;
        } else if buffered <= WEBRTC_RELIABLE_LOW_WATER_BYTES {
            self.high_water_tripped = false;
        }

        if self.entries.is_empty() && !self.high_water_tripped {
            while let Some(waiter) = self.low_water_waiters.pop_front() {
                let _ = waiter.send(Ok(()));
            }
        }
    }

    /// 在通道关闭、ICE 断开回退或桥关闭时，以明确传输错误唤醒所有挂起的异步发送者，杜绝协程永久挂死。
    pub(crate) fn fail_all(&mut self, reason: &str) {
        self.queued_bytes = 0;
        self.high_water_tripped = false;
        while let Some(entry) = self.entries.pop_front() {
            if let Some(tx) = entry.ack {
                let _ = tx.send(Err(AppError::Transport(reason.to_owned())));
            }
        }
        while let Some(waiter) = self.low_water_waiters.pop_front() {
            let _ = waiter.send(Err(AppError::Transport(reason.to_owned())));
        }
    }
}

/// 面向下游 `mpsc::Sender<T>` 的保序无损缓冲器：快路无积压时直接 `try_send`，满载时暂存并在 `select!` 中异步排空。
pub(crate) struct LosslessMpscOutbox<T> {
    tx: mpsc::Sender<T>,
    pending: VecDeque<T>,
}

impl<T> LosslessMpscOutbox<T> {
    pub(crate) fn new(tx: mpsc::Sender<T>) -> Self {
        Self {
            tx,
            pending: VecDeque::new(),
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// 保序入队一条可靠消息或控制信令，绝不因 `mpsc` 瞬时满载而静默丢弃。
    pub(crate) fn push_lossless(&mut self, item: T) -> bool {
        if self.pending.is_empty() {
            match self.tx.try_send(item) {
                Ok(()) => return true,
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    self.pending.push_back(returned);
                    return true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return false,
            }
        }
        if self.pending.len() >= MAX_PENDING_RELIABLE_INBOUND_ITEMS {
            return false;
        }
        self.pending.push_back(item);
        true
    }

    /// 供不可靠实时媒体（视频/音频 Datagram）在不干扰可靠队列的前提下执行非阻塞最佳努力投递。
    pub(crate) fn try_send_best_effort(&self, item: T) -> bool {
        self.tx.try_send(item).is_ok()
    }

    /// 在下游接收端已关闭时清空全部挂起项，避免 `select!` 反复命中 `Err` 形成忙轮询。
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }

    /// 预约独立所有权的下游通道槽位（`'static` 生命周期，专为 `tokio::select!` 无借用冲突设计）。
    pub(crate) async fn reserve_owned(
        &self,
    ) -> Result<mpsc::OwnedPermit<T>, mpsc::error::SendError<()>> {
        self.tx.clone().reserve_owned().await
    }

    /// 使用已获取的 `OwnedPermit` 弹出并投递队首挂起项，同时顺带非阻塞排空后续可写入项。
    pub(crate) fn commit_permit(&mut self, permit: mpsc::OwnedPermit<T>) {
        if let Some(first) = self.pending.pop_front() {
            permit.send(first);
        }
        while let Some(front) = self.pending.pop_front() {
            match self.tx.try_send(front) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    self.pending.push_front(returned);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.pending.clear();
                    break;
                }
            }
        }
    }

    /// 事件循环退出前在有界预算内排空残余可靠事件（确保 `FallbackRelay` / 末块 `Complete` 必达上层）。
    pub(crate) async fn drain_bounded(&mut self, budget: Duration) {
        if self.pending.is_empty() {
            return;
        }
        let _ = tokio::time::timeout(budget, async {
            while let Some(item) = self.pending.pop_front() {
                if self.tx.send(item).await.is_err() {
                    self.pending.clear();
                    break;
                }
            }
        })
        .await;
    }
}
