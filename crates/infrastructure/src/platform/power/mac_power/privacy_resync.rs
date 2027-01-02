//! macOS 屏幕拓扑热插拔排除同步与有界指数退避重试协调器。
//!
//! 拆分自 `power/mac_power.rs`，隔离后台重试工作线程与 `layout_lock` 串行拓扑切换事件处理。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nndesk_domain::PrivacyScreenMode;

use crate::platform::{
    mac_privacy_curtain::{
        LayoutRollbackOutcome, MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS, MacLayoutResyncCanceller,
        MacLayoutResyncStateMachine, MacWindowExclusionSyncFn, commit_mac_privacy_layout,
        current_mac_privacy_layout_epoch, current_mac_privacy_mode, current_mac_privacy_window_ids,
        hide_mac_privacy_curtain, rollback_mac_privacy_layout, rollback_mac_privacy_layout_guarded,
        set_global_mac_privacy_mode_tag,
    },
    privacy_lifecycle::{PrivacyLifecycleController, notify_privacy_state_push_callbacks},
};

/// 供布局变更回调与有界重试线程共享的防窥同步运行时状态句柄集合。
#[derive(Clone)]
pub(super) struct MacPrivacySyncRuntime {
    pub(super) sync_fn: MacWindowExclusionSyncFn,
    pub(super) mode_slot: Arc<Mutex<PrivacyScreenMode>>,
    pub(super) lifecycle: Arc<Mutex<PrivacyLifecycleController>>,
    pub(super) failure: Arc<Mutex<Option<String>>>,
    pub(super) gamma_dark: Arc<AtomicBool>,
    pub(super) cursor_hidden: Arc<AtomicBool>,
    pub(super) layout_lock: Arc<Mutex<()>>,
}

struct MacLayoutResyncWorkerState {
    machine: MacLayoutResyncStateMachine,
    worker_running: bool,
    stopped: bool,
}

/// macOS 屏幕拓扑排除同步失败后的有界重试协调器。
///
/// 设计原因：热插拔扩展屏时若 `SCShareableContent` 瞬时超时或失败，必须在保留全屏黑幕遮罩的
/// 同时通过后台线程按指数退避有界重试同步排除列表，成功后清除 `RecoveryPending` 并主动推送主控端。
pub(super) struct MacLayoutResyncCoordinator {
    state: Mutex<MacLayoutResyncWorkerState>,
    wake: Arc<Condvar>,
}

impl Default for MacLayoutResyncCoordinator {
    fn default() -> Self {
        Self {
            state: Mutex::new(MacLayoutResyncWorkerState {
                machine: MacLayoutResyncStateMachine::new(
                    MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS,
                    std::time::Duration::from_millis(50),
                    std::time::Duration::from_secs(1),
                ),
                worker_running: false,
                stopped: false,
            }),
            wake: Arc::new(Condvar::new()),
        }
    }
}

impl MacLayoutResyncCoordinator {
    /// 安排或刷新指定代次的 SCK 排除有界重试，必要时按需拉起唯一后台恢复线程。
    fn schedule(
        self: &Arc<Self>,
        runtime: &MacPrivacySyncRuntime,
        epoch: u64,
        window_ids: Vec<u32>,
        reason: String,
    ) {
        let should_spawn = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.stopped || epoch == 0 {
                return;
            }
            guard.machine.schedule(epoch, window_ids, Some(reason));
            self.wake.notify_all();
            if guard.worker_running {
                false
            } else {
                guard.worker_running = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let coordinator = Arc::clone(self);
        let runtime = runtime.clone();
        if std::thread::Builder::new()
            .name("nndesk-mac-privacy-resync".to_owned())
            .spawn(move || run_layout_resync_worker(coordinator, runtime))
            .is_err()
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.worker_running = false;
            tracing::warn!("启动 macOS 防窥拓扑排除有界重试线程失败");
        }
    }

    /// 检查给定代次是否仍为当前待重试任务。
    fn is_epoch_active(&self, epoch: u64) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        !guard.stopped && guard.machine.is_pending() && guard.machine.target_epoch() == epoch
    }

    /// 记录指定代次重试成功并清除待重同步状态。
    fn mark_succeeded(&self, epoch: u64) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.machine.mark_succeeded(epoch) {
            self.wake.notify_all();
        }
    }

    /// 记录指定代次单次重试失败，返回是否仍有剩余预算可继续重试。
    fn mark_failed(&self, epoch: u64, reason: String) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let more = guard.machine.mark_failed(epoch, reason);
        if !more {
            self.wake.notify_all();
        }
        more
    }

    /// 仅当目标代次匹配时清理待重试状态（用于被新拓扑代次接管后的收尾）。
    fn clear_if_epoch(&self, epoch: u64) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.machine.target_epoch() == epoch {
            guard.machine.cancel();
            self.wake.notify_all();
        }
    }

    /// 取消当前待重试任务并立即唤醒休眠中的重试线程。
    pub(super) fn cancel(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.machine.cancel();
        self.wake.notify_all();
    }

    /// 停止协调器（用于 `MacPowerControl::drop`），通知后台重试线程尽快退出。
    pub(super) fn stop(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.stopped = true;
        guard.machine.cancel();
        self.wake.notify_all();
    }

    /// 判断当前是否仍有正在排队的拓扑排除重试任务。
    pub(super) fn is_pending(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        !guard.stopped && guard.machine.is_pending()
    }
}

impl MacLayoutResyncCanceller for MacLayoutResyncCoordinator {
    /// 供 `⌃⌥P` 物理紧急退出直接取消拓扑重试状态机并唤醒工作线程。
    fn cancel_resync(&self) {
        self.cancel();
    }
}

/// 有界重试后台工作循环：在叶子锁 + 条件变量上退避等待，不占用 `layout_lock`。
fn run_layout_resync_worker(
    coordinator: Arc<MacLayoutResyncCoordinator>,
    runtime: MacPrivacySyncRuntime,
) {
    loop {
        let (epoch, window_ids) = {
            let mut guard = coordinator.state.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if guard.stopped || !guard.machine.is_pending() {
                    guard.worker_running = false;
                    return;
                }
                let wait = guard.machine.next_backoff();
                let (next_guard, wait_res) = coordinator
                    .wake
                    .wait_timeout(guard, wait)
                    .unwrap_or_else(|p| p.into_inner());
                guard = next_guard;
                if guard.stopped || !guard.machine.is_pending() {
                    guard.worker_running = false;
                    return;
                }
                if wait_res.timed_out() {
                    break (
                        guard.machine.target_epoch(),
                        guard.machine.window_ids().to_vec(),
                    );
                }
            }
        };
        attempt_layout_resync_once(&runtime, &coordinator, epoch, &window_ids);
    }
}

/// 执行单次拓扑排除重同步尝试；成功后提交布局、清除 `RecoveryPending` 并主动推送主控端。
fn attempt_layout_resync_once(
    runtime: &MacPrivacySyncRuntime,
    coordinator: &MacLayoutResyncCoordinator,
    target_epoch: u64,
    fallback_window_ids: &[u32],
) {
    let Ok(_serial) = runtime.layout_lock.lock() else {
        coordinator.cancel();
        return;
    };
    if target_epoch == 0
        || target_epoch != current_mac_privacy_layout_epoch()
        || !coordinator.is_epoch_active(target_epoch)
    {
        coordinator.clear_if_epoch(target_epoch);
        return;
    }
    let before = runtime
        .mode_slot
        .lock()
        .map(|g| *g)
        .unwrap_or(PrivacyScreenMode::Off);
    let commit_allowed = runtime
        .lifecycle
        .lock()
        .map(|g| g.layout_commit_allowed())
        .unwrap_or(false);
    if before == PrivacyScreenMode::Off
        || current_mac_privacy_mode() == PrivacyScreenMode::Off
        || !commit_allowed
    {
        coordinator.cancel();
        return;
    }
    let latest_ids = current_mac_privacy_window_ids(fallback_window_ids);
    if let Err(err) = (runtime.sync_fn)(&latest_ids) {
        if target_epoch != current_mac_privacy_layout_epoch() {
            coordinator.clear_if_epoch(target_epoch);
            return;
        }
        let reason = format!("macOS 屏幕拓扑排除重试同步失败：{err}");
        if let Ok(mut f) = runtime.failure.lock() {
            *f = Some(reason.clone());
        }
        if let Ok(mut lc) = runtime.lifecycle.lock()
            && lc.layout_commit_allowed()
        {
            lc.note_layout_failure(reason.clone(), std::time::Instant::now());
        }
        if !coordinator.mark_failed(target_epoch, reason) {
            tracing::warn!(
                target_epoch,
                "macOS 屏幕拓扑排除有界重试已耗尽预算，继续保留全屏防窥遮罩与待恢复标记"
            );
        }
        return;
    }
    let after = runtime
        .mode_slot
        .lock()
        .map(|g| *g)
        .unwrap_or(PrivacyScreenMode::Off);
    let still_allowed = runtime
        .lifecycle
        .lock()
        .map(|g| g.layout_commit_allowed())
        .unwrap_or(false);
    if after == PrivacyScreenMode::Off
        || current_mac_privacy_mode() == PrivacyScreenMode::Off
        || !still_allowed
    {
        coordinator.cancel();
        return;
    }
    if let Err(err) = commit_mac_privacy_layout(target_epoch) {
        if target_epoch != current_mac_privacy_layout_epoch() {
            return;
        }
        let reason = format!("macOS 防窥幕布重同步后确认可见性失败：{err}");
        if let Ok(mut f) = runtime.failure.lock() {
            *f = Some(reason.clone());
        }
        if let Ok(mut lc) = runtime.lifecycle.lock()
            && lc.layout_commit_allowed()
        {
            lc.note_layout_failure(reason.clone(), std::time::Instant::now());
        }
        let _ = coordinator.mark_failed(target_epoch, reason);
        return;
    }
    let actual = if after == PrivacyScreenMode::MonitorPowerOff
        && !runtime.gamma_dark.load(Ordering::Acquire)
    {
        PrivacyScreenMode::BlackoutCurtain
    } else {
        after
    };
    if actual != after
        && let Ok(mut g) = runtime.mode_slot.lock()
    {
        *g = actual;
    }
    if let Ok(mut f) = runtime.failure.lock() {
        *f = None;
    }
    if let Ok(mut lc) = runtime.lifecycle.lock() {
        lc.note_layout_committed(actual, std::time::Instant::now());
    }
    set_global_mac_privacy_mode_tag(actual);
    coordinator.mark_succeeded(target_epoch);
    drop(_serial);
    // 重试同步恢复成功后立即向已连接主控端推送最新权威状态（清除 recovery_pending）。
    notify_privacy_state_push_callbacks();
}

/// 处理一次 macOS 屏幕拓扑热插拔通知：执行排除同步，失败时以覆盖守卫禁止缩回旧集合，
/// 进入 `RecoveryPending`、立即推送 `recovery_pending = true` 并调度有界重试自愈。
pub(super) fn handle_layout_change_event(
    runtime: &MacPrivacySyncRuntime,
    coordinator: &Arc<MacLayoutResyncCoordinator>,
    layout_epoch: u64,
    combined_ids: Vec<u32>,
) {
    let mut should_push = false;
    {
        let Ok(_serial) = runtime.layout_lock.lock() else {
            return;
        };
        if layout_epoch == 0 || layout_epoch != current_mac_privacy_layout_epoch() {
            return;
        }
        let before = runtime
            .mode_slot
            .lock()
            .map(|g| *g)
            .unwrap_or(PrivacyScreenMode::Off);
        if before == PrivacyScreenMode::Off
            || !runtime
                .lifecycle
                .lock()
                .map(|g| g.layout_commit_allowed())
                .unwrap_or(false)
        {
            rollback_mac_privacy_layout(layout_epoch);
            if hide_mac_privacy_curtain().is_ok() {
                runtime.gamma_dark.store(false, Ordering::Release);
                runtime.cursor_hidden.store(false, Ordering::Release);
            }
            coordinator.cancel();
            return;
        }
        if let Err(err) = (runtime.sync_fn)(&combined_ids) {
            // 异步排除等待期间若拓扑代次已推进，旧回调不得回滚或污染新代次生命周期。
            if layout_epoch != current_mac_privacy_layout_epoch() {
                return;
            }
            let rollback_outcome = rollback_mac_privacy_layout_guarded(layout_epoch);
            if rollback_outcome == LayoutRollbackOutcome::StaleEpoch {
                return;
            }
            let resync_epoch = current_mac_privacy_layout_epoch();
            let resync_ids = current_mac_privacy_window_ids(&combined_ids);
            let reason = match rollback_outcome {
                LayoutRollbackOutcome::PreservedFullCoverage => {
                    format!(
                        "macOS 屏幕拓扑新增显示器后刷新采集排除失败，已保留全屏防窥遮罩等待重试：{err}"
                    )
                }
                LayoutRollbackOutcome::RolledBackToPrevious | LayoutRollbackOutcome::StaleEpoch => {
                    format!("macOS 屏幕拓扑变化后刷新采集排除失败：{err}")
                }
            };
            if let Ok(mut f) = runtime.failure.lock() {
                *f = Some(reason.clone());
            }
            let active_target = runtime
                .lifecycle
                .lock()
                .map(|mut lc| {
                    if lc.layout_commit_allowed() {
                        lc.note_layout_failure(reason.clone(), std::time::Instant::now());
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if active_target {
                coordinator.schedule(runtime, resync_epoch, resync_ids, reason);
                should_push = true;
            }
        } else {
            let after = runtime
                .mode_slot
                .lock()
                .map(|g| *g)
                .unwrap_or(PrivacyScreenMode::Off);
            if after == PrivacyScreenMode::Off
                || current_mac_privacy_mode() == PrivacyScreenMode::Off
            {
                rollback_mac_privacy_layout(layout_epoch);
                if hide_mac_privacy_curtain().is_ok() {
                    runtime.gamma_dark.store(false, Ordering::Release);
                    runtime.cursor_hidden.store(false, Ordering::Release);
                }
                coordinator.cancel();
                return;
            }
            if let Err(err) = commit_mac_privacy_layout(layout_epoch) {
                if layout_epoch != current_mac_privacy_layout_epoch() {
                    return;
                }
                if rollback_mac_privacy_layout_guarded(layout_epoch)
                    == LayoutRollbackOutcome::StaleEpoch
                {
                    return;
                }
                let resync_epoch = current_mac_privacy_layout_epoch();
                let resync_ids = current_mac_privacy_window_ids(&combined_ids);
                let reason = format!("macOS 防窥幕布遮挡维持失败：{err}");
                if let Ok(mut f) = runtime.failure.lock() {
                    *f = Some(reason.clone());
                }
                let active_target = runtime
                    .lifecycle
                    .lock()
                    .map(|mut lc| {
                        if lc.layout_commit_allowed() {
                            lc.note_layout_failure(reason.clone(), std::time::Instant::now());
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if active_target {
                    coordinator.schedule(runtime, resync_epoch, resync_ids, reason);
                    should_push = true;
                }
            } else {
                let actual = if after == PrivacyScreenMode::MonitorPowerOff
                    && !runtime.gamma_dark.load(Ordering::Acquire)
                {
                    PrivacyScreenMode::BlackoutCurtain
                } else {
                    after
                };
                if actual != after
                    && let Ok(mut g) = runtime.mode_slot.lock()
                {
                    *g = actual;
                }
                if let Ok(mut f) = runtime.failure.lock() {
                    *f = None;
                }
                let was_recovery_pending = runtime
                    .lifecycle
                    .lock()
                    .map(|mut lc| {
                        let pending = lc.recovery_pending();
                        lc.note_layout_committed(actual, std::time::Instant::now());
                        pending
                    })
                    .unwrap_or(false);
                set_global_mac_privacy_mode_tag(actual);
                coordinator.cancel();
                should_push = was_recovery_pending || actual != after;
            }
        }
    }
    if should_push {
        notify_privacy_state_push_callbacks();
    }
}
