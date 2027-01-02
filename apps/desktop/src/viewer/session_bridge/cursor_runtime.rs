//! 进程级原生光标恢复协调器单例与生产运行环境适配器。
//! @author kongweiguang

use std::sync::{Arc, Mutex, OnceLock, atomic::Ordering};

use crossbeam_channel::Sender;
use tokio_util::sync::CancellationToken;

use super::{
    native_cursor::{
        DEFAULT_NATIVE_RESTORE_RETRY_INTERVAL, NativeCursorRestoreRuntime,
        SharedNativeCursorRestoreCoordinator, run_native_restore_retry_task,
    },
    os_state,
};
use crate::runtime::WindowCommand;

/// 最近一次由桌面桥接登记的生产窗口命令通道与 tokio 运行时句柄。
///
/// P2-02：进程级恢复协调器不持有具体桥接实例，通过本进程级绑定向 GPUI 主线程
/// 派发 `SyncSystemCursorVisibility` 并在仍存活的应用运行时上调度重试任务。
struct ProductionCursorBinding {
    window_cmd_tx: Option<Sender<WindowCommand>>,
    runtime: tokio::runtime::Handle,
}

/// 进程级生产光标运行环境绑定槽（由每个桥接构建时登记）。
static PRODUCTION_CURSOR_BINDING: Mutex<Option<ProductionCursorBinding>> = Mutex::new(None);

/// 登记当前桥接的生产光标运行环境：带窗口命令通道的桥接总是更新命令发送端
/// 与运行时句柄；仅无通道（无头）桥接在尚未登记时初始化。
pub(super) fn register_production_cursor_binding(
    window_cmd_tx: &Option<Sender<WindowCommand>>,
    runtime: &tokio::runtime::Handle,
) {
    let mut slot = PRODUCTION_CURSOR_BINDING
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    match slot.as_mut() {
        Some(binding) if window_cmd_tx.is_some() => {
            binding.window_cmd_tx = window_cmd_tx.clone();
            binding.runtime = runtime.clone();
        }
        Some(_) => {}
        None => {
            *slot = Some(ProductionCursorBinding {
                window_cmd_tx: window_cmd_tx.clone(),
                runtime: runtime.clone(),
            });
        }
    }
}

/// 进程级共享原生光标恢复协调器单例（首次构建桥接时初始化）。
///
/// P2-02：生命周期独立于任何单个 `DesktopSessionBridge`，最后关闭的窗口遗留的
/// 挂起恢复与重试任务继续由本协调器推进直至 OS 确认光标恢复可见。
static SHARED_NATIVE_CURSOR_RESTORE_COORDINATOR: OnceLock<
    Arc<SharedNativeCursorRestoreCoordinator>,
> = OnceLock::new();

/// 获取/初始化进程级共享原生光标恢复协调器。
pub(super) fn shared_native_cursor_restore_coordinator() -> Arc<SharedNativeCursorRestoreCoordinator>
{
    Arc::clone(SHARED_NATIVE_CURSOR_RESTORE_COORDINATOR.get_or_init(|| {
        SharedNativeCursorRestoreCoordinator::new(Arc::new(ProductionNativeCursorRuntime))
    }))
}

/// 生产原生光标可见性运行环境适配器（P2-01/P2-02）：将真实 OS 同步、进程级持有者计数、
/// 结果槽与 `WindowCommand::SyncSystemCursorVisibility` 派发接入共享状态机与协调器。
pub(super) struct ProductionNativeCursorRuntime;

impl NativeCursorRestoreRuntime for ProductionNativeCursorRuntime {
    /// 以已登记的 GPUI 主线程 ID 判断是否可直接同步执行。
    fn is_direct_thread(&self) -> bool {
        os_state::is_gui_thread()
    }

    /// 进程级隐藏持有者计数加一，返回递增前值（直接复用 OS 模块原子计数）。
    fn increment_owners(&self) -> usize {
        os_state::HIDDEN_CURSOR_OWNERS.fetch_add(1, Ordering::AcqRel)
    }

    /// 进程级隐藏持有者计数减一，返回递减前值（`1` 表示归零）。
    fn decrement_owners(&self) -> usize {
        os_state::decrement_hidden_cursor_owners()
    }

    /// 当前进程级隐藏持有者数量。
    fn owner_count(&self) -> usize {
        os_state::hidden_cursor_owner_count()
    }

    /// 最近一次原生隐藏是否已确认失败。
    fn hide_failed(&self) -> bool {
        os_state::native_hide_failed()
    }

    /// 在当前线程同步执行一次原生可见性同步（内部会分配序号并写入结果槽）。
    fn execute_sync_direct(&self) -> bool {
        os_state::sync_system_cursor_visibility()
    }

    /// 隐藏态拖拽/移动期间在 macOS GUI 主线程幂等重申透明 `NSCursor`（Windows/Linux 零开销空操作）。
    fn reassert_hidden_if_active(&self) {
        os_state::reassert_hidden_cursor_if_active();
    }

    /// 向 GUI 线程派发一次异步同步命令；读取进程级登记的窗口命令通道。
    fn dispatch_gui_sync(&self) -> bool {
        let tx = PRODUCTION_CURSOR_BINDING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|binding| binding.window_cmd_tx.clone());
        let Some(tx) = tx else {
            return false;
        };
        tx.send(WindowCommand::SyncSystemCursorVisibility).is_ok()
    }

    /// 读取最近一次原生可见性执行结果。
    fn last_result(&self) -> Option<(bool, bool, u64)> {
        os_state::last_native_cursor_visibility_result()
    }

    /// 分配下一个单调递增序号。
    fn next_sequence(&self) -> u64 {
        os_state::next_native_cursor_visibility_sequence()
    }

    /// 在进程级登记的 tokio 运行时上启动生产重试任务（定时循环 + RAII 槽位守卫），
    /// 任务持有共享协调器 `Arc`，不会因单个桥接销毁而中断。
    fn spawn_restore_retry(
        &self,
        coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
        generation: u64,
        cancel: CancellationToken,
        min_result_seq: u64,
    ) {
        let runtime = PRODUCTION_CURSOR_BINDING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|binding| binding.runtime.clone());
        let Some(runtime) = runtime else {
            return;
        };
        runtime.spawn(async move {
            run_native_restore_retry_task(
                coordinator,
                generation,
                cancel,
                min_result_seq,
                DEFAULT_NATIVE_RESTORE_RETRY_INTERVAL,
            )
            .await;
        });
    }
}
