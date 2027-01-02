//! 跨线程偏好事务栅栏与 unwind 保险守卫（`desktop_prefs` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Condvar, Mutex};

use nndesk_ui::UiExtraPreferences;

/// 偏好事务栅栏所处的生命周期阶段；`Writing` 期间取消请求等待落盘结束，
/// 提交后取消则携带快照进入回退，避免超时后的旧写入继续生效。
enum FencePhase {
    Active,
    Writing,
    Committed(FenceRollback),
    Finalized,
    Cancelled,
    Failed,
    RollingBack,
    RolledBack,
}

/// 偏好事务提交前捕获的完整回退快照：除内存偏好外还保留显式标记与磁盘旧字节，
/// 使延迟回退能精确还原到事务前状态，不污染其他偏好字段。
pub(super) struct FenceRollback {
    pub(super) previous_prefs: UiExtraPreferences,
    pub(super) previous_has_explicit_ui_prefs: bool,
    pub(super) previous_has_explicit_assist_auth_mode: bool,
    pub(super) previous_file_bytes: Option<Vec<u8>>,
    pub(super) committed_revision: u64,
}

/// 偏好事务取消后的处理决定。
pub(super) enum CancelDecision {
    NothingToRollback,
    Rollback(FenceRollback),
}

/// 跨线程偏好事务栅栏：调用方在持锁前登记事务，阻塞任务即使在别的线程排队，
/// 取消后也会在提交前检查栅栏并拒绝延后写盘；已提交则在版本未前进时按快照回滚。
pub struct PreferencesFence {
    phase: Mutex<FencePhase>,
    finished: Condvar,
}

/// 写盘阶段的 unwind 保险：正常提交/失败时显式解除武装，panic 展开时自动标记失败并唤醒取消方。
pub(super) struct FenceWriteGuard<'a> {
    fence: &'a PreferencesFence,
    armed: bool,
}

impl<'a> FenceWriteGuard<'a> {
    /// 在 `begin_write` 成功后立即武装，确保后续 mutator 或磁盘 I/O panic 都有清理路径。
    pub(super) fn new(fence: &'a PreferencesFence) -> Self {
        Self { fence, armed: true }
    }

    /// 在正常完成提交或失败清理后解除武装，避免 Drop 重复修改已经终态的栅栏。
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FenceWriteGuard<'_> {
    /// panic 展开时把 `Writing` 切为 `Failed`，防止取消方永久阻塞在 `Condvar::wait`。
    fn drop(&mut self) {
        if self.armed {
            self.fence.complete_failed();
        }
    }
}

impl PreferencesFence {
    /// 构造处于 `Active` 阶段的新栅栏，等待事务所有者提交或取消。
    pub(super) fn new() -> Self {
        Self {
            phase: Mutex::new(FencePhase::Active),
            finished: Condvar::new(),
        }
    }

    /// 在已持有 `prefs_mutation` 锁后把栅栏推进到 `Writing`；已取消的栅栏必须拒绝落盘，
    /// 根除超时后阻塞线程延迟获得锁再把旧模式写入磁盘的竞态。
    pub(super) fn begin_write(&self) -> Result<(), String> {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        match *phase {
            FencePhase::Active => {
                *phase = FencePhase::Writing;
                Ok(())
            }
            _ => Err("偏好事务已取消，拒绝延后落盘".to_owned()),
        }
    }

    /// 记录成功提交对应的回退快照并唤醒可能正在等待写入结束的取消方。
    pub(super) fn complete_committed(&self, rollback: FenceRollback) {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(*phase, FencePhase::Writing) {
            *phase = FencePhase::Committed(rollback);
        }
        self.finished.notify_all();
    }

    /// 标记本次写盘失败；释放任何等待中的取消方且不留下可回退快照。
    pub(super) fn complete_failed(&self) {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(*phase, FencePhase::Writing) {
            *phase = FencePhase::Failed;
        }
        self.finished.notify_all();
    }

    /// 正向事务已成功收尾后固化结果，此后取消方不得再回退已确认的偏好。
    pub(super) fn finalize(&self) {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(*phase, FencePhase::Committed(_)) {
            *phase = FencePhase::Finalized;
        }
        self.finished.notify_all();
    }

    /// 请求取消事务：未落盘立即原子切换到 `Cancelled`；正在落盘则等待其结束；
    /// 已落盘则取走回退快照交由管理器在偏好锁内精确撤销。
    pub(super) fn request_cancel(&self) -> CancelDecision {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            match *phase {
                FencePhase::Active => {
                    *phase = FencePhase::Cancelled;
                    return CancelDecision::NothingToRollback;
                }
                FencePhase::Writing => {
                    phase = self.finished.wait(phase).unwrap_or_else(|p| p.into_inner());
                }
                FencePhase::Committed(_) => {
                    let previous = std::mem::replace(&mut *phase, FencePhase::RollingBack);
                    if let FencePhase::Committed(rollback) = previous {
                        return CancelDecision::Rollback(rollback);
                    }
                    unreachable!("匹配分支后阶段必须仍为 Committed");
                }
                FencePhase::Finalized
                | FencePhase::Cancelled
                | FencePhase::Failed
                | FencePhase::RollingBack
                | FencePhase::RolledBack => return CancelDecision::NothingToRollback,
            }
        }
    }

    /// 标记回退流程已结束，避免同一栅栏被重复处理。
    pub(super) fn finish_rollback(&self) {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        *phase = FencePhase::RolledBack;
        self.finished.notify_all();
    }
}
