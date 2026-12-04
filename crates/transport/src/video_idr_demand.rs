//! Plane 2 视频发送侧 GoP 参考链断裂拦截、150ms 节流合并 + 500ms 空队列催促 IDR 状态机
//! 与受控单帧时效写入守卫。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use nndesk_domain::TransportPathKind;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::video_queue::VideoFrameBacklog;

/// 发送侧断链触发 `on_idr_needed` 回调的最小节流合并窗口（150ms），防止突发连丢时毫秒级风暴刷爆编码器。
pub const IDR_CALLBACK_THROTTLE: Duration = Duration::from_millis(150);

/// `skip_deltas_until_idr` 持续等待关键帧超时自动催促间隔（500ms），防止单次请求被重建/忙状态吞没后死锁。
pub const IDR_STALL_REMINDER_INTERVAL: Duration = Duration::from_millis(500);

/// 无耦合 IDR 请求回调签名（保持 `nndesk-transport` 与 `nndesk-media` 严格零横向依赖）。
pub type IdrNeededCallback = Arc<dyn Fn() + Send + Sync>;

/// 按当前活跃链路路径与实时 RTT 计算 Plane 2 允许的最大并发在途流数与最大未出网字节水位。
pub fn in_flight_budget_for_link(path: TransportPathKind, rtt_ms: u32) -> (usize, usize) {
    match path {
        TransportPathKind::DirectLan => (6, 2_048 * 1024),
        TransportPathKind::DirectWan => (5, 768 * 1024),
        TransportPathKind::Relay | TransportPathKind::Connecting => {
            if rtt_ms >= 400 {
                (2, 192 * 1024)
            } else if rtt_ms >= 150 {
                (3, 256 * 1024)
            } else {
                (4, 384 * 1024)
            }
        }
    }
}

/// 发送端 GoP 参考链断裂拦截与 `150ms 节流 + 500ms 催促` 纯确定性状态机。
#[derive(Clone, Debug, Default)]
pub struct SenderIdrDemandState {
    skip_deltas_until_idr: bool,
    skip_since: Option<Instant>,
    last_callback_at: Option<Instant>,
    pending_throttled_fire: bool,
}

impl SenderIdrDemandState {
    /// 创建初始健康（不跳过 P 帧）的发送端 IDR 需求追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前是否因上一条 GoP 断裂而正在拦截丢弃孤立 P 帧、等待全新 IDR。
    pub fn is_skipping_deltas(&self) -> bool {
        self.skip_deltas_until_idr
    }

    /// 记录一次 GoP 参考链断裂事件（P 帧或关键帧超时 Reset、建流超时、或待发队列溢出/过期丢帧）：
    /// 立即置 `skip_deltas_until_idr = true`；若距上次回调已满 `150ms` 则返回 `true` 立即执行回调，
    /// 否则合并进当前 `150ms` 窗口尾沿触发。
    pub fn on_gop_broken(&mut self, now: Instant) -> bool {
        self.skip_deltas_until_idr = true;
        if self.skip_since.is_none() {
            self.skip_since = Some(now);
        }
        let throttle_ready = self
            .last_callback_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= IDR_CALLBACK_THROTTLE);
        if throttle_ready {
            self.last_callback_at = Some(now);
            self.pending_throttled_fire = false;
            true
        } else {
            self.pending_throttled_fire = true;
            false
        }
    }

    /// 当出队一帧新的 IDR 关键帧准备发送时调用：暂时解除 P 帧拦截，
    /// 但若该关键帧随后写出失败/超时 Reset，发送循环会再次调用 `on_gop_broken` 重新锁死拦截。
    pub fn on_keyframe_dequeued(&mut self) {
        self.skip_deltas_until_idr = false;
        self.pending_throttled_fire = false;
    }

    /// 当 IDR 关键帧真正完整写入 QUIC GoP 流后调用：彻底清除断链等待计时器。
    pub fn on_keyframe_sent(&mut self) {
        self.skip_deltas_until_idr = false;
        self.skip_since = None;
        self.pending_throttled_fire = false;
    }

    /// 轮询检查是否到达 `150ms` 节流合并尾沿或 `500ms` 持续未收到关键帧催促时刻。
    pub fn poll_scheduled_callback(&mut self, now: Instant) -> bool {
        if !self.skip_deltas_until_idr {
            return false;
        }
        if self.pending_throttled_fire
            && self
                .last_callback_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= IDR_CALLBACK_THROTTLE)
        {
            self.pending_throttled_fire = false;
            self.last_callback_at = Some(now);
            return true;
        }
        let anchor = self.last_callback_at.or(self.skip_since);
        if anchor
            .is_some_and(|prev| now.saturating_duration_since(prev) >= IDR_STALL_REMINDER_INTERVAL)
        {
            self.last_callback_at = Some(now);
            return true;
        }
        false
    }

    /// 计算在队列空闲时下一次需要唤醒执行节流尾沿或 `500ms` 催促的等待时长。
    pub fn next_wakeup_delay(&self, now: Instant) -> Option<Duration> {
        if !self.skip_deltas_until_idr {
            return None;
        }
        if self.pending_throttled_fire {
            let elapsed = self.last_callback_at.map_or(IDR_CALLBACK_THROTTLE, |prev| {
                now.saturating_duration_since(prev)
            });
            return Some(IDR_CALLBACK_THROTTLE.saturating_sub(elapsed));
        }
        let anchor = self.last_callback_at.or(self.skip_since)?;
        let elapsed = now.saturating_duration_since(anchor);
        Some(IDR_STALL_REMINDER_INTERVAL.saturating_sub(elapsed))
    }
}

/// 将 `read_exact` 错误精确判定为正常流尾（`false`）或流重置/半截截断（`true`）。
pub fn is_read_exact_stream_reset(
    err: &iroh::endpoint::ReadExactError,
    at_frame_boundary: bool,
) -> bool {
    use iroh::endpoint::{ReadError, ReadExactError};
    match err {
        ReadExactError::FinishedEarly(0) if at_frame_boundary => false,
        ReadExactError::FinishedEarly(_) => true,
        ReadExactError::ReadError(ReadError::Reset(_)) => true,
        ReadExactError::ReadError(ReadError::ConnectionLost(_)) => false,
        ReadExactError::ReadError(_) => true,
    }
}

/// 等待可选延迟：为 `None` 时挂起等待，供 `tokio::select!` 条件分支安全复用。
pub(crate) async fn wait_optional_delay(delay: Option<Duration>) {
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// 单帧视频流发送阶段所需上下文，聚合抢占通知、时效预算与取消令牌避免过长参数列表。
pub struct VideoWriteGuard<'a> {
    pub budget: Duration,
    pub is_keyframe: bool,
    pub backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub preempt_notify: &'a Arc<Notify>,
    pub shutdown: &'a CancellationToken,
}

/// 单帧视频受控写入结果：用于驱动发送循环记录成功、`reset()` 弃旧或连接退出。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoWriteOutcome {
    Sent,
    Reset,
    ConnectionClosed,
}

/// 在单帧动态预算、队列抢占信号与取消令牌约束下执行任意异步视频写入 Future。
pub async fn execute_guarded_video_write<F, E>(
    write_fut: F,
    guard: VideoWriteGuard<'_>,
    is_connection_lost: impl Fn(&E) -> bool,
) -> VideoWriteOutcome
where
    F: std::future::Future<Output = Result<(), E>>,
{
    let deadline = tokio::time::sleep(guard.budget);
    tokio::pin!(deadline);
    tokio::pin!(write_fut);

    loop {
        let preempted = guard.preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();

        let already_preempted = guard
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_preempt_in_flight(guard.is_keyframe);
        if already_preempted {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = guard.shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            res = &mut write_fut => {
                return match res {
                    Ok(()) => VideoWriteOutcome::Sent,
                    Err(ref err) if is_connection_lost(err) => {
                        VideoWriteOutcome::ConnectionClosed
                    }
                    Err(_) => VideoWriteOutcome::Reset,
                };
            }
            _ = &mut deadline => return VideoWriteOutcome::Reset,
            _ = preempted => {
                let should_preempt = guard
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_in_flight(guard.is_keyframe);
                if should_preempt {
                    return VideoWriteOutcome::Reset;
                }
            }
        }
    }
}
