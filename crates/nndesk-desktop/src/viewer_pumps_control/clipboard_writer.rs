//! 主控端剪贴板有界最新值写入器与粘贴前落盘屏障子模块。
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_application::{ClipboardPayload, ports::system::ClipboardPort};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;

/// 主控端 Plane 0 收到远端剪贴板时异步写入本机剪贴板的有界超时，避免阻塞控制流接收循环。
pub(super) const VIEWER_CLIPBOARD_WRITE_TIMEOUT: Duration = Duration::from_secs(6);

/// 单次粘贴前屏障的权威写盘结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClipboardWriteOutcome {
    /// 调用时刻之前没有待写载荷，或所有待写载荷已成功落盘。
    Applied,
    /// 待写载荷写入失败或超时，此时注入粘贴必然读到旧内容。
    Failed,
    /// 会话已取消/换代，调用方不得再注入任何输入。
    Cancelled,
}

/// 单会话有界“最新值覆盖”本机剪贴板写入器：
/// - 仅保留最新待写载荷，彻底杜绝并发多任务乱序覆盖旧剪贴板与多 MB 大图并发滞留内存；
/// - 绑定会话 `cancel`，断开后不再向本机剪贴板写入残留远端数据；
/// - 逐序列记录写盘结局，失败绝不被当成已应用（否则粘贴会把旧内幕密码/命令贴入目标应用）。
#[derive(Clone, Default)]
pub(crate) struct LatestClipboardWriter {
    latest: Arc<Mutex<Option<(u64, ClipboardPayload)>>>,
    notify: Arc<Notify>,
    submitted_seq: Arc<AtomicU64>,
    applied_seq: Arc<AtomicU64>,
    settled: Arc<Mutex<Option<(u64, bool)>>>,
    idle: Arc<Notify>,
}

impl LatestClipboardWriter {
    /// 非阻塞提交最新远端剪贴板载荷（覆盖尚未落盘的旧值）。
    pub(crate) fn submit(&self, payload: ClipboardPayload) {
        let seq = self.submitted_seq.fetch_add(1, Ordering::AcqRel) + 1;
        *self.latest.lock().unwrap_or_else(|p| p.into_inner()) = Some((seq, payload));
        self.notify.notify_one();
    }

    /// 等待调用时刻之前已提交的剪贴板写入完全落盘，供被控端在注入粘贴按键前消除
    /// “剪贴板更新已排队但异步写入尚未落盘”的竞态。
    ///
    /// 设计约束：
    /// - 会话取消必须立即返回 `Cancelled`，绝不能因等待超时把断开后的按键再注入进去；
    /// - 只有真正写入成功的序列才计入 `applied_seq`，失败/超时会以 `Failed` 如实上报。
    pub(crate) async fn wait_idle(&self, cancel: &CancellationToken) -> ClipboardWriteOutcome {
        let target = self.submitted_seq.load(Ordering::Acquire);
        loop {
            if cancel.is_cancelled() {
                return ClipboardWriteOutcome::Cancelled;
            }
            if self.applied_seq.load(Ordering::Acquire) >= target {
                return ClipboardWriteOutcome::Applied;
            }
            if self
                .settled
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some_and(|(seq, applied)| seq >= target && !applied)
            {
                return ClipboardWriteOutcome::Failed;
            }
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.applied_seq.load(Ordering::Acquire) >= target {
                return ClipboardWriteOutcome::Applied;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return ClipboardWriteOutcome::Cancelled,
                _ = notified => {}
            }
        }
    }

    /// 启动唯一受 `cancel` 约束的有界串行剪贴板写入协程。
    pub(crate) fn spawn_worker(
        &self,
        clip: Arc<dyn ClipboardPort>,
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
                        VIEWER_CLIPBOARD_WRITE_TIMEOUT,
                        clip.write_fenced(&payload, token.id()),
                    ) => result,
                };
                let applied_now = match outcome {
                    Ok(Ok(applied_now)) => applied_now,
                    Ok(Err(error)) => {
                        tracing::warn!(sequence = seq, %error, "写入系统剪贴板失败，粘贴将使用旧内容");
                        false
                    }
                    Err(_) => {
                        tracing::warn!(
                            sequence = seq,
                            timeout_ms = VIEWER_CLIPBOARD_WRITE_TIMEOUT.as_millis(),
                            "写入系统剪贴板超时，粘贴将使用旧内容"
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
                    // 本会话写盘令牌已被退役，继续写入只会覆盖新会话剪贴板。
                    break;
                }
            }
            idle.notify_waiters();
        })
    }
}

/// 注入粘贴前等待已提交剪贴板写入落盘，并在等待前后复核会话取消状态。
///
/// 返回 `false` 表示会话已取消，调用方必须立刻停止注入后续任何输入（含已排队的粘贴按键）。
pub(crate) async fn barrier_clipboard_before_paste(
    writer: &LatestClipboardWriter,
    cancel: &CancellationToken,
    budget: Duration,
    session: &str,
) -> bool {
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => ClipboardWriteOutcome::Cancelled,
        outcome = writer.wait_idle(cancel) => outcome,
        _ = tokio::time::sleep(budget) => {
            tracing::warn!(
                session,
                budget_ms = budget.as_millis(),
                "等待剪贴板写入落盘超时，继续注入粘贴按键"
            );
            ClipboardWriteOutcome::Failed
        }
    };
    match outcome {
        ClipboardWriteOutcome::Applied => !cancel.is_cancelled(),
        ClipboardWriteOutcome::Failed => {
            // 明确告知：写盘失败时注入粘贴会读到旧内容，不能静默当作已同步。
            tracing::warn!(session, "粘贴前剪贴板写入未成功，目标应用可能粘贴旧内容");
            !cancel.is_cancelled()
        }
        ClipboardWriteOutcome::Cancelled => false,
    }
}
