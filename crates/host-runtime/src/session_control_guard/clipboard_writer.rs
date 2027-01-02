//! 无头被控端单槽最新优先异步剪贴板写入器与粘贴前屏障（`session_control_guard` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_infrastructure::SystemClipboardPort;
use nndesk_protocol::ClipboardPayload;
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::session_control_os::OS_CONTROL_OP_TIMEOUT;

/// 无头被控端单槽最新优先异步剪贴板写入器：
/// - 串行落盘最新剪贴板载荷，避免突发更新乱序与无界 `tokio::spawn`；
/// - 绑定会话 `cancel` 与单次写入超时，会话断开后绝不写入残留远端数据；
/// - 逐序列记录写盘结局，失败/超时绝不冒充已应用（否则粘贴会读到旧内容）。
#[derive(Clone, Default)]
pub(crate) struct HostLatestClipboardWriter {
    latest: Arc<Mutex<Option<(u64, ClipboardPayload)>>>,
    notify: Arc<Notify>,
    submitted_seq: Arc<AtomicU64>,
    applied_seq: Arc<AtomicU64>,
    settled: Arc<Mutex<Option<(u64, bool)>>>,
    idle: Arc<Notify>,
}

/// 单次粘贴前屏障的权威写盘结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostClipboardWriteOutcome {
    /// 调用时刻之前没有待写载荷，或所有待写载荷已成功落盘。
    Applied,
    /// 待写载荷写入失败或超时，此时注入粘贴必然读到旧内容。
    Failed,
    /// 会话已取消/换代，调用方不得再注入任何输入。
    Cancelled,
}

impl HostLatestClipboardWriter {
    /// 非阻塞提交最新主控端剪贴板载荷（覆盖尚未写入的陈旧值）。
    pub(crate) fn submit(&self, payload: ClipboardPayload) {
        let seq = self.submitted_seq.fetch_add(1, Ordering::AcqRel) + 1;
        *self.latest.lock().unwrap_or_else(|p| p.into_inner()) = Some((seq, payload));
        self.notify.notify_one();
    }

    /// 等待调用时刻之前已提交的剪贴板写入完全落盘。
    ///
    /// 设计约束：取消必须立即返回 `Cancelled`，不得靠 300ms 超时兜底；等待结束后调用方还要
    /// 再复核一次取消状态，确保断开的会话不会被注入迟到按键。
    pub(crate) async fn wait_idle(&self, cancel: &CancellationToken) -> HostClipboardWriteOutcome {
        let target = self.submitted_seq.load(Ordering::Acquire);
        loop {
            if cancel.is_cancelled() {
                return HostClipboardWriteOutcome::Cancelled;
            }
            if self.applied_seq.load(Ordering::Acquire) >= target {
                return HostClipboardWriteOutcome::Applied;
            }
            if self
                .settled
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some_and(|(seq, applied)| seq >= target && !applied)
            {
                return HostClipboardWriteOutcome::Failed;
            }
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.applied_seq.load(Ordering::Acquire) >= target {
                return HostClipboardWriteOutcome::Applied;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return HostClipboardWriteOutcome::Cancelled,
                _ = notified => {}
            }
        }
    }

    /// 启动唯一受 `cancel` 约束的有界串行剪贴板写入协程。
    pub(crate) fn spawn_worker(
        &self,
        clip: Arc<SystemClipboardPort>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let latest = Arc::clone(&self.latest);
        let notify = Arc::clone(&self.notify);
        let applied = Arc::clone(&self.applied_seq);
        let settled = Arc::clone(&self.settled);
        let idle = Arc::clone(&self.idle);
        let token = nndesk_infrastructure::ClipboardWriteToken::acquire();
        tokio::spawn(async move {
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let item = latest.lock().unwrap_or_else(|p| p.into_inner()).take();
                let Some((seq, payload)) = item else {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                };
                if cancel.is_cancelled() {
                    break;
                }
                let outcome = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    result = tokio::time::timeout(
                        OS_CONTROL_OP_TIMEOUT,
                        clip.write_fenced(&payload, token.id()),
                    ) => result,
                };
                let applied_now = match outcome {
                    Ok(Ok(applied_now)) => applied_now,
                    Ok(Err(error)) => {
                        warn!(sequence = seq, %error, "写入被控端系统剪贴板失败，粘贴将使用旧内容");
                        false
                    }
                    Err(_) => {
                        warn!(
                            sequence = seq,
                            timeout_ms = OS_CONTROL_OP_TIMEOUT.as_millis(),
                            "写入被控端系统剪贴板超时，粘贴将使用旧内容"
                        );
                        false
                    }
                };
                if applied_now {
                    applied.fetch_max(seq, Ordering::AcqRel);
                }
                *settled.lock().unwrap_or_else(|p| p.into_inner()) = Some((seq, applied_now));
                idle.notify_waiters();
                if !applied_now
                    && !nndesk_infrastructure::clipboard_write_token_is_active(token.id())
                {
                    break;
                }
            }
            idle.notify_waiters();
        })
    }
}

/// 注入粘贴前等待已提交剪贴板写入落盘，并在等待后复核会话取消状态。
///
/// 返回 `false` 表示会话已取消，调用方必须停止注入后续任何输入（含已排队的粘贴按键）。
pub(crate) async fn barrier_host_clipboard_before_paste(
    writer: &HostLatestClipboardWriter,
    cancel: &CancellationToken,
    budget: Duration,
) -> bool {
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => HostClipboardWriteOutcome::Cancelled,
        outcome = writer.wait_idle(cancel) => outcome,
        _ = tokio::time::sleep(budget) => {
            warn!(budget_ms = budget.as_millis(), "等待剪贴板写入落盘超时，继续注入粘贴按键");
            HostClipboardWriteOutcome::Failed
        }
    };
    match outcome {
        HostClipboardWriteOutcome::Applied => !cancel.is_cancelled(),
        HostClipboardWriteOutcome::Failed => {
            warn!("粘贴前剪贴板写入未成功，目标应用可能粘贴旧内容");
            !cancel.is_cancelled()
        }
        HostClipboardWriteOutcome::Cancelled => false,
    }
}
