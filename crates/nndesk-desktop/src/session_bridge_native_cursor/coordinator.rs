//! 进程级原生光标恢复协调器、代次守卫与重试任务主体。
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio_util::sync::CancellationToken;

use super::{
    DEFAULT_MAX_NATIVE_RESTORE_RETRY_TICKS, NativeCursorRestoreRuntime,
    NativeCursorVisibilityState, RestoreRetryStep,
};

/// 进程级（或测试注入实例）共享的原生光标恢复协调器。
///
/// 生命周期独立于任何单个 `DesktopSessionBridge`：当最后一个窗口桥接释放隐藏声明并
/// 遭遇 OS 恢复失败时，挂起恢复标志与有界重试任务归本协调器所有；桥接销毁绝不取消
/// 仍在进行的重试，直至 OS 确认光标恢复可见（或新的隐藏声明作废）。
pub struct SharedNativeCursorRestoreCoordinator {
    runtime: Arc<dyn NativeCursorRestoreRuntime>,
    pending_native_cursor_restore: AtomicBool,
    retry_cancel_slot: Mutex<Option<(u64, CancellationToken)>>,
    retry_generation: AtomicU64,
    max_retry_ticks: u32,
}

impl SharedNativeCursorRestoreCoordinator {
    /// 以默认重试上限构造共享协调器。
    pub fn new(runtime: Arc<dyn NativeCursorRestoreRuntime>) -> Arc<Self> {
        Self::with_max_retry_ticks(runtime, DEFAULT_MAX_NATIVE_RESTORE_RETRY_TICKS)
    }

    /// 以指定重试上限构造共享协调器（测试可缩短上限验证耗尽路径）。
    pub fn with_max_retry_ticks(
        runtime: Arc<dyn NativeCursorRestoreRuntime>,
        max_retry_ticks: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            pending_native_cursor_restore: AtomicBool::new(false),
            retry_cancel_slot: Mutex::new(None),
            retry_generation: AtomicU64::new(0),
            max_retry_ticks,
        })
    }

    /// 返回原生光标恢复是否仍有未确认的挂起标志。
    pub fn has_pending_native_cursor_restore(&self) -> bool {
        self.pending_native_cursor_restore.load(Ordering::Acquire)
    }

    /// 当前是否已安装重试任务槽位。
    pub fn has_active_retry_slot(&self) -> bool {
        self.retry_cancel_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// 返回本协调器的重试上限 ticks。
    pub fn max_retry_ticks(&self) -> u32 {
        self.max_retry_ticks
    }

    /// 当前重试槽位是否仍指向指定任务代次且未被取消。
    ///
    /// 新隐藏声明会清空槽位并取消旧令牌，使被超越的旧重试任务再也无法通过本校验。
    pub fn is_retry_generation_current(&self, generation: u64) -> bool {
        self.retry_cancel_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|(active_generation, cancel)| {
                *active_generation == generation && !cancel.is_cancelled()
            })
    }

    /// 显式作废当前挂起恢复与进行中的重试任务（任一桥接重新获取隐藏声明时调用）。
    ///
    /// 取消当前重试令牌并清空槽位，使旧代次任务被 generation 校验拒绝；
    /// 清除挂起恢复标志，避免旧重试在新隐藏声明之上意外还原光标。
    pub fn supersede_pending_restore(&self) {
        self.cancel_native_restore_retry();
        self.pending_native_cursor_restore
            .store(false, Ordering::Release);
    }

    /// 若槽位仍指向指定任务代次则清理（退役任务绝不清理更新任务的槽位）。
    pub fn clear_retry_slot_if_matches(&self, generation: u64) {
        let mut slot = self
            .retry_cancel_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().is_some_and(|(g, _)| *g == generation) {
            *slot = None;
        }
    }

    /// 取消正在进行的原生光标恢复重试任务（恢复成功或新隐藏接管时调用）。
    pub fn cancel_native_restore_retry(&self) {
        if let Some((_generation, cancel)) = self
            .retry_cancel_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            cancel.cancel();
        }
    }

    /// 挂起恢复期间再次请求恢复：直执线程先尝试一次真实同步；
    /// 仅当全局计数已归零且 OS 确认可见时才清除挂起并取消重试；
    /// 否则确保有界重试已调度，并返回 `false` 直到原生恢复真正成功。
    pub(super) fn attempt_pending_restore(self: &Arc<Self>) -> bool {
        if self.runtime.is_direct_thread() {
            let confirmed = self.runtime.execute_sync_direct();
            if confirmed && self.runtime.owner_count() == 0 {
                self.pending_native_cursor_restore
                    .store(false, Ordering::Release);
                self.cancel_native_restore_retry();
                return true;
            }
        }
        self.schedule_native_restore_retry();
        false
    }

    /// 在全局计数归零后执行一次原生恢复（直执同步或非 GUI 线程派发）。
    ///
    /// 只有全局计数归零且 OS 确认显示成功才清除挂起标志；失败则置位挂起
    /// 并调度有界重试（挂起与重试由本进程级协调器持有，不随桥接销毁取消）。
    pub(super) fn execute_native_restore(self: &Arc<Self>) -> bool {
        if self.runtime.is_direct_thread() {
            let confirmed = self.runtime.execute_sync_direct();
            if confirmed && self.runtime.owner_count() == 0 {
                self.pending_native_cursor_restore
                    .store(false, Ordering::Release);
                self.cancel_native_restore_retry();
                return true;
            }
            self.pending_native_cursor_restore
                .store(true, Ordering::Release);
            self.schedule_native_restore_retry();
            return false;
        }
        // 非 GUI 线程：派发命令到 GUI 线程，入队不等于确认。
        let dispatched = self.runtime.dispatch_gui_sync();
        if dispatched {
            self.pending_native_cursor_restore
                .store(true, Ordering::Release);
            self.schedule_native_restore_retry();
            return false;
        }
        // 派发失败（通道已关闭或无通道）：直接在当前线程尝试同步恢复。
        let confirmed = self.runtime.execute_sync_direct();
        if confirmed && self.runtime.owner_count() == 0 {
            self.pending_native_cursor_restore
                .store(false, Ordering::Release);
            return true;
        }
        self.pending_native_cursor_restore
            .store(true, Ordering::Release);
        self.schedule_native_restore_retry();
        false
    }

    /// 调度有界原生恢复重试任务（P2-01 Bug B）。
    ///
    /// 关键：在失败恢复之后、派发新的 GUI 重试命令之前捕获单调基线
    /// `min_result_seq = next_sequence()`。所有上一轮遗留结果（`seq <= min_result_seq`）
    /// 都无法满足本轮完成判定，杜绝旧成功结果假阳性清空本轮挂起标志。
    pub fn schedule_native_restore_retry(self: &Arc<Self>) {
        let generation = self.retry_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let cancel = {
            let mut slot = self
                .retry_cancel_slot
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if slot.is_some() {
                return;
            }
            let cancel = CancellationToken::new();
            *slot = Some((generation, cancel.clone()));
            cancel
        };
        let min_result_seq = self.runtime.next_sequence();
        self.runtime
            .spawn_restore_retry(Arc::clone(self), generation, cancel, min_result_seq);
    }

    /// 仅当全局计数归零且 `result.sequence > min_result_seq && !result.should_hide && result.succeeded`
    /// 时才清除挂起恢复标志（P2-01 的精确完成条件）。
    pub fn poll_restore_completion(&self, min_result_seq: u64) -> bool {
        if !self.pending_native_cursor_restore.load(Ordering::Acquire) {
            return false;
        }
        // 只有全局无任何隐藏持有者时才可能确认恢复可见。
        if self.runtime.owner_count() != 0 {
            return false;
        }
        let Some((should_hide, succeeded, sequence)) = self.runtime.last_result() else {
            return false;
        };
        if sequence > min_result_seq && !should_hide && succeeded {
            self.pending_native_cursor_restore
                .store(false, Ordering::Release);
            return true;
        }
        false
    }

    /// 重试任务单步推进：先校验取消/上限/**任务代次仍有效**/挂起，
    /// 再尝试接受新完成结果，必要时派发新的 GUI 同步。
    ///
    /// 被新的隐藏声明超越的旧任务代次在此立即 Stop，
    /// 绝不允许旧重试在新隐藏建立后执行恢复并揭开光标。
    pub fn retry_step(
        &self,
        min_result_seq: u64,
        generation: u64,
        cancel: &CancellationToken,
        tick: u32,
    ) -> RestoreRetryStep {
        if cancel.is_cancelled() || tick >= self.max_retry_ticks {
            return RestoreRetryStep::Stop;
        }
        if !self.is_retry_generation_current(generation) {
            return RestoreRetryStep::Stop;
        }
        if !self.pending_native_cursor_restore.load(Ordering::Acquire) {
            return RestoreRetryStep::Stop;
        }
        if self.poll_restore_completion(min_result_seq) {
            return RestoreRetryStep::Restored;
        }
        if !self.runtime.dispatch_gui_sync() {
            return RestoreRetryStep::Stop;
        }
        RestoreRetryStep::Dispatched
    }
}

/// 生成代次感知的 RAII 槽位守卫：任务无论以何种方式退出（成功/取消/耗尽），
/// 都会清理共享协调器的 `retry_cancel_slot`；仅当代次匹配时清理，
/// 退役任务绝不清理更新任务的槽位。
pub struct NativeRestoreRetrySlotGuard {
    coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
    generation: u64,
}

impl NativeRestoreRetrySlotGuard {
    /// 绑定指定任务代次创建守卫（从单桥接状态解析其共享协调器）。
    pub fn new(state: Arc<NativeCursorVisibilityState>, generation: u64) -> Self {
        Self {
            coordinator: Arc::clone(state.coordinator()),
            generation,
        }
    }

    /// 绑定指定任务代次创建守卫（直接持有共享协调器）。
    pub fn from_coordinator(
        coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
        generation: u64,
    ) -> Self {
        Self {
            coordinator,
            generation,
        }
    }
}

impl Drop for NativeRestoreRetrySlotGuard {
    fn drop(&mut self) {
        self.coordinator
            .clear_retry_slot_if_matches(self.generation);
    }
}

/// 生产重试任务完整异步主体（P2-01/P2-02）：由运行时适配器在 tokio 上 spawn，
/// 持有进程级协调器 `Arc`，因此桥接销毁后仍继续执行直至成功或被新隐藏声明接管。
/// 测试可零等待手动驱动同一 `retry_step` 状态机逻辑。
pub async fn run_native_restore_retry_task(
    coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
    generation: u64,
    cancel: CancellationToken,
    min_result_seq: u64,
    interval: Duration,
) {
    // RAII 守卫：任务无论以何种方式退出都会清理本代次槽位。
    let _guard =
        NativeRestoreRetrySlotGuard::from_coordinator(Arc::clone(&coordinator), generation);
    let max_ticks = coordinator.max_retry_ticks();
    let mut tick = 0u32;
    loop {
        if tick >= max_ticks {
            break;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(interval) => {}
        }
        match coordinator.retry_step(min_result_seq, generation, &cancel, tick) {
            RestoreRetryStep::Restored => return,
            RestoreRetryStep::Stop => break,
            RestoreRetryStep::Dispatched => {}
        }
        tick += 1;
    }
    // 循环结束后再次检查结果槽：仅当本任务代次仍为当前有效代次且未被超越时，
    // 最后一次派发的 GUI 回报才允许清除挂起标志。
    if coordinator.is_retry_generation_current(generation) {
        let _ = coordinator.poll_restore_completion(min_result_seq);
    }
}
