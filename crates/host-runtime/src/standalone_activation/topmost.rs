//! 窗口 Z 序往返与残留置顶有界退避后台主动恢复协调器（`standalone_activation` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use super::ActivationWindowInstance;

/// 普通 Z 序顶/非置顶往返所需的可替换平台操作，测试用假后端验证提升、降级、实例校验与主动恢复。
pub(super) trait ZOrderBackend {
    /// 对目标执行同步或异步置顶/降级并返回系统调用结果。
    fn set_topmost(&mut self, handle: u64, topmost: bool, async_window_pos: bool) -> bool;
    /// 查询目标当前是否仍带 `WS_EX_TOPMOST`，用于核对降级是否真正生效。
    fn is_topmost(&self, handle: u64) -> bool;
    /// 核对窗口仍存活且实例身份一致，防止 HWND 复用造成误操作。
    fn window_alive_and_same_instance(&self, instance: ActivationWindowInstance) -> bool;
    /// 同步+异步降级均失败后，将绑定完整窗口实例身份的唯一清理责任移交给后端主动恢复器。
    fn defer_cleanup(&mut self, instance: ActivationWindowInstance, original_topmost: bool);
    /// 查询指定窗口实例是否存在尚未确认清理的残留，避免将其误认为原始置顶属性。
    fn cleanup_pending(&self, instance: ActivationWindowInstance) -> bool;
    /// 延迟确认并主动尝试一次 `HWND_NOTOPMOST` 恢复；窗口已销毁或实例身份变化时直接淘汰记录。
    fn confirm_cleanup(&mut self, instance: ActivationWindowInstance) -> bool;
}

/// 残留置顶后台主动恢复的有界退避间隔；覆盖异步消息泵阻塞恢复窗口而不形成无限轮询。
pub(super) const TOPMOST_RECOVERY_BACKOFFS: [Duration; 4] = [
    Duration::from_millis(25),
    Duration::from_millis(75),
    Duration::from_millis(200),
    Duration::from_millis(500),
];

/// 残留置顶后台恢复所需的可替换平台操作边界。
pub(super) trait TopmostRecoveryOps: Send + Sync + 'static {
    /// 核对目标句柄仍存活且所属进程身份与登记实例一致，防止 HWND 复用误伤新窗口。
    fn is_same_alive_instance(&self, instance: ActivationWindowInstance) -> bool;
    /// 查询当前是否仍带有 `WS_EX_TOPMOST`。
    fn is_topmost(&self, handle: u64) -> bool;
    /// 主动尝试执行一次 `SetWindowPos(HWND_NOTOPMOST)`。
    fn try_clear_topmost(&self, handle: u64) -> bool;
}

/// 残留置顶的单个受追踪窗口条目，绑定完整实例身份与退避进度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TopmostResidueEntry {
    instance: ActivationWindowInstance,
    attempts: usize,
    next_retry_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TopmostCleanupStep {
    Cleared,
    StillTopmost,
    WindowGoneOrChanged,
}

pub(super) struct TopmostRecoveryShared {
    entries: Mutex<BTreeMap<u64, TopmostResidueEntry>>,
    wake: Condvar,
    pub(super) worker_running: AtomicBool,
    backoffs: Vec<Duration>,
    ops: Arc<dyn TopmostRecoveryOps>,
}

/// 绑定完整窗口实例身份的残留置顶主动恢复协调器：
/// 首次降级失败后立即调度有界退避后台任务主动执行 `HWND_NOTOPMOST`，
/// 并在 `confirm_cleanup` 与会话/窗口清理入口先验身份再主动恢复或淘汰失效记录。
pub(super) struct TopmostRecoveryCoordinator {
    pub(super) shared: Arc<TopmostRecoveryShared>,
}

impl TopmostRecoveryCoordinator {
    /// 使用默认有界退避序列构造协调器。
    pub(super) fn new(ops: Arc<dyn TopmostRecoveryOps>) -> Self {
        Self::with_backoffs(ops, TOPMOST_RECOVERY_BACKOFFS.to_vec())
    }

    /// 允许测试注入短退避序列，在不引入睡眠的前提下确定性验证有界后台恢复。
    pub(super) fn with_backoffs(ops: Arc<dyn TopmostRecoveryOps>, backoffs: Vec<Duration>) -> Self {
        Self {
            shared: Arc::new(TopmostRecoveryShared {
                entries: Mutex::new(BTreeMap::new()),
                wake: Condvar::new(),
                worker_running: AtomicBool::new(false),
                backoffs,
                ops,
            }),
        }
    }

    /// 登记需要清理的残留置顶实例并唤醒（或按需拉起）有界后台主动恢复任务；原本已置顶的窗口绝不入表。
    pub(super) fn defer_cleanup(&self, instance: ActivationWindowInstance, original_topmost: bool) {
        if original_topmost
            || instance.handle == 0
            || instance.pid == 0
            || instance.process_create_time_100ns == 0
        {
            return;
        }
        let first_delay = self
            .shared
            .backoffs
            .first()
            .copied()
            .unwrap_or(Duration::from_millis(25));
        let next_retry_at = Instant::now() + first_delay;
        {
            let mut entries = self
                .shared
                .entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            match entries.get_mut(&instance.handle) {
                Some(existing) if existing.instance == instance => {
                    existing.attempts = 0;
                    existing.next_retry_at = next_retry_at;
                }
                _ => {
                    entries.insert(
                        instance.handle,
                        TopmostResidueEntry {
                            instance,
                            attempts: 0,
                            next_retry_at,
                        },
                    );
                }
            }
        }
        self.shared.wake.notify_all();
        if self
            .shared
            .worker_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let shared = Arc::clone(&self.shared);
            if thread::Builder::new()
                .name("topmost-recovery".into())
                .spawn(move || Self::worker_loop(shared))
                .is_err()
            {
                self.shared.worker_running.store(false, Ordering::Release);
            }
        }
    }

    /// 仅当登记表持有完全匹配该实例的残留记录时返回 `true`；HWND 被新实例复用视为无残留。
    pub(super) fn cleanup_pending(&self, instance: ActivationWindowInstance) -> bool {
        self.shared
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&instance.handle)
            .is_some_and(|entry| entry.instance == instance)
    }

    /// 先验证窗口仍存活且实例身份一致，再主动执行一次 `HWND_NOTOPMOST` 并核对清除结果；
    /// 窗口已销毁或实例身份已变化时直接淘汰记录并放行。
    pub(super) fn confirm_cleanup(&self, instance: ActivationWindowInstance) -> bool {
        let tracked = {
            let mut entries = self
                .shared
                .entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let Some(existing) = entries.get(&instance.handle).copied() else {
                return true;
            };
            if existing.instance != instance {
                // 旧句柄记录与当前请求实例不匹配：若原实例已失效则直接淘汰，绝不误操作新窗口。
                if !self.shared.ops.is_same_alive_instance(existing.instance) {
                    entries.remove(&instance.handle);
                    self.shared.wake.notify_all();
                }
                return true;
            }
            existing
        };
        match Self::attempt_cleanup(self.shared.ops.as_ref(), tracked.instance) {
            TopmostCleanupStep::Cleared | TopmostCleanupStep::WindowGoneOrChanged => {
                let mut entries = self
                    .shared
                    .entries
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if entries
                    .get(&tracked.instance.handle)
                    .is_some_and(|entry| entry.instance == tracked.instance)
                {
                    entries.remove(&tracked.instance.handle);
                    self.shared.wake.notify_all();
                }
                true
            }
            TopmostCleanupStep::StillTopmost => false,
        }
    }

    /// 会话/窗口清理入口：通过 `WindowInstanceToken` 验证身份并主动尝试清理或淘汰失效记录。
    pub(super) fn cleanup_window_token(
        &self,
        token: &nndesk_session_core::WindowInstanceToken,
    ) -> bool {
        if let Some(instance) = ActivationWindowInstance::from_token(token) {
            return self.confirm_cleanup(instance);
        }
        let handle = token.handle.0;
        if handle == 0 {
            return true;
        }
        let tracked = self
            .shared
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&handle)
            .copied();
        if let Some(entry) = tracked {
            return self.confirm_cleanup(entry.instance);
        }
        true
    }

    /// 无锁执行单次身份验证与 `HWND_NOTOPMOST` 降级检查，避免持表锁调用 Win32。
    pub(super) fn attempt_cleanup(
        ops: &dyn TopmostRecoveryOps,
        instance: ActivationWindowInstance,
    ) -> TopmostCleanupStep {
        if !ops.is_same_alive_instance(instance) {
            return TopmostCleanupStep::WindowGoneOrChanged;
        }
        if !ops.is_topmost(instance.handle) {
            return TopmostCleanupStep::Cleared;
        }
        let _ = ops.try_clear_topmost(instance.handle);
        if !ops.is_same_alive_instance(instance) {
            return TopmostCleanupStep::WindowGoneOrChanged;
        }
        if !ops.is_topmost(instance.handle) {
            TopmostCleanupStep::Cleared
        } else {
            TopmostCleanupStep::StillTopmost
        }
    }

    /// 有界退避后台清理线程：仅存在未超上限的条目时存活，全部清除/淘汰或达重试上限即退出。
    pub(super) fn worker_loop(shared: Arc<TopmostRecoveryShared>) {
        loop {
            let due_instances: Vec<ActivationWindowInstance> = {
                let mut entries = shared
                    .entries
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                loop {
                    let now = Instant::now();
                    let next_due = entries
                        .values()
                        .filter(|entry| entry.attempts < shared.backoffs.len())
                        .map(|entry| entry.next_retry_at)
                        .min();
                    let Some(next_due) = next_due else {
                        shared.worker_running.store(false, Ordering::Release);
                        return;
                    };
                    if next_due <= now {
                        break entries
                            .values()
                            .filter(|entry| {
                                entry.attempts < shared.backoffs.len() && entry.next_retry_at <= now
                            })
                            .map(|entry| entry.instance)
                            .collect();
                    }
                    let (guard, _) = shared
                        .wake
                        .wait_timeout(entries, next_due.saturating_duration_since(now))
                        .unwrap_or_else(|poison| poison.into_inner());
                    entries = guard;
                }
            };

            let mut outcomes = Vec::with_capacity(due_instances.len());
            for instance in due_instances {
                outcomes.push((
                    instance,
                    Self::attempt_cleanup(shared.ops.as_ref(), instance),
                ));
            }

            let mut entries = shared
                .entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let now = Instant::now();
            for (instance, step) in outcomes {
                let Some(existing) = entries.get_mut(&instance.handle) else {
                    continue;
                };
                if existing.instance != instance {
                    continue;
                }
                match step {
                    TopmostCleanupStep::Cleared | TopmostCleanupStep::WindowGoneOrChanged => {
                        tracing::debug!(
                            handle = instance.handle,
                            pid = instance.pid,
                            ?step,
                            "后台主动恢复已清理或淘汰置顶残留"
                        );
                        entries.remove(&instance.handle);
                    }
                    TopmostCleanupStep::StillTopmost => {
                        existing.attempts += 1;
                        if let Some(delay) = shared.backoffs.get(existing.attempts).copied() {
                            existing.next_retry_at = now + delay;
                        } else {
                            tracing::warn!(
                                handle = instance.handle,
                                pid = instance.pid,
                                attempts = existing.attempts,
                                "置顶残留后台有界重试达到上限，保留登记待确认清理"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// 普通 Z 序往返结果；已置顶目标不参与提升，回滚失败必须显式返回失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ZOrderOutcome {
    SkippedAlreadyTopmost,
    Restored,
    Failed,
    CleanupRequired,
}

/// 已提升目标的 RAII 回滚守卫，正常恢复后解除武装，异常提前离开仍尝试撤销置顶。
pub(super) struct TopmostRollback<'a, B: ZOrderBackend> {
    instance: ActivationWindowInstance,
    backend: &'a mut B,
    armed: bool,
    original_topmost: bool,
}

impl<B: ZOrderBackend> TopmostRollback<'_, B> {
    /// 检查立即降级结果并核对 `WS_EX_TOPMOST`，失败时仅重试一次异步降级。
    ///
    /// P1-04 单一回滚责任：无论成功与否，调用后立即解除武装（armed=false），
    /// 确保 `Drop` 绝不再重复执行降级补偿，严格遵守"一次动作、一次确认、
    /// 一次补偿"的唯一责任边界（design.md:157），最多执行一次异步降级。
    pub(super) fn restore(&mut self) -> bool {
        if !self.armed {
            return true;
        }
        // 无论结果如何都先解除武装，防止 Drop 重复补偿。
        self.armed = false;
        restore_non_topmost(self.instance, self.backend, self.original_topmost)
    }
}

impl<B: ZOrderBackend> Drop for TopmostRollback<'_, B> {
    /// 仅在从未调用过 `restore()` 的异常路径（如提前 panic）执行有界回收；
    /// 显式 `restore()` 已尝试过同步+异步降级后武装已解除，Drop 不再重复。
    fn drop(&mut self) {
        if self.armed && !restore_non_topmost(self.instance, self.backend, self.original_topmost) {
            tracing::error!(
                handle = self.instance.handle,
                pid = self.instance.pid,
                "窗口 Z 序回滚失败，目标仍残留置顶状态"
            );
        }
    }
}

/// 撤销普通置顶：先同步降级再做一次异步降级；失败时向后端移交绑定实例身份的清理责任。
pub(super) fn restore_non_topmost<B: ZOrderBackend>(
    instance: ActivationWindowInstance,
    backend: &mut B,
    original_topmost: bool,
) -> bool {
    let _ = backend.set_topmost(instance.handle, false, false);
    if !backend.is_topmost(instance.handle) {
        return true;
    }
    let _ = backend.set_topmost(instance.handle, false, true);
    if !backend.is_topmost(instance.handle) {
        return true;
    }
    backend.defer_cleanup(instance, original_topmost);
    false
}

/// 仅对非置顶目标执行 `HWND_TOPMOST → HWND_NOTOPMOST` 往返，并核对每一阶段系统结果。
pub(super) fn z_order_round_trip<B: ZOrderBackend>(
    instance: ActivationWindowInstance,
    backend: &mut B,
) -> ZOrderOutcome {
    if backend.cleanup_pending(instance) && !backend.confirm_cleanup(instance) {
        return ZOrderOutcome::CleanupRequired;
    }
    if !backend.window_alive_and_same_instance(instance) {
        return ZOrderOutcome::Failed;
    }
    let original_topmost = backend.is_topmost(instance.handle);
    if original_topmost {
        return ZOrderOutcome::SkippedAlreadyTopmost;
    }
    if !backend.set_topmost(instance.handle, true, false) {
        if backend.is_topmost(instance.handle) {
            let mut guard = TopmostRollback {
                instance,
                backend,
                armed: true,
                original_topmost,
            };
            if !guard.restore() {
                tracing::error!(
                    handle = instance.handle,
                    pid = instance.pid,
                    "窗口提升失败后回滚置顶状态失败"
                );
            }
        }
        return ZOrderOutcome::Failed;
    }
    let mut guard = TopmostRollback {
        instance,
        backend,
        armed: true,
        original_topmost,
    };
    if guard.restore() {
        ZOrderOutcome::Restored
    } else {
        ZOrderOutcome::Failed
    }
}
