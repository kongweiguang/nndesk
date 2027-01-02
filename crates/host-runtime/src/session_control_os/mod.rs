//! 无头被控端 Plane 0 系统控制与多槽位虚拟屏显示拓扑异步执行器。
//!
//! @author kongweiguang

#[path = "../session_control_display_ops.rs"]
mod display_ops;
#[path = "../session_control_topology.rs"]
mod topology;

mod security_ops;
mod virtual_display_ops;

pub(crate) use display_ops::{
    spawn_list_display_modes_op, spawn_list_installed_apps_op, spawn_set_display_mode_op,
    spawn_set_display_scale_op,
};
pub(crate) use security_ops::{
    spawn_lock_remote_input_op, spawn_privacy_mode_op, spawn_privacy_screen_op,
    spawn_tracked_lock_remote_input_op, spawn_tracked_privacy_mode_op,
};
use security_ops::spawn_system_ack_op_inner;
pub(crate) use virtual_display_ops::{
    spawn_attach_virtual_display_op, spawn_detach_virtual_display_op, spawn_restore_displays_op,
    spawn_virtual_display_op,
};
use virtual_display_ops::attach_virtual_display_locked;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{AppError, DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW};
use nndesk_protocol::SystemControlKind;
use tokio::sync::Mutex as AsyncMutex;

use crate::session_control::{ControlContext, SessionControlState};

pub(crate) const OS_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// 虚拟显示器驱动创建/切换/卸载独立超时预算（20s），覆盖真实 Windows IddCx/CCD 热插拔与模式协商耗时。
pub const VIRTUAL_DISPLAY_OP_TIMEOUT: Duration = Duration::from_secs(20);

/// 在途标志 RAII 释放守卫：无论正常返回、超时交接后台 watcher 还是 panic，均可可靠复位标记。
struct InFlightFlagGuard(Arc<AtomicBool>);

impl Drop for InFlightFlagGuard {
    /// 释放会话级虚拟屏在途标记，允许后续操作继续进入。
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 在独立超时预算下执行虚拟屏阻塞操作，并用会话级 `in_flight` 守卫防止超时后反复堆积驱动线程。
///
/// 设计原因：Windows IddCx 驱动握手或 CCD 提交偶发超过 6s；直接放弃原任务并允许重试会造成阻塞线程雪崩。
/// 超时后保持 `in_flight = true` 并由后台 watcher 等待原阻塞线程结束（若为迟到成功的 attach 则同步触发回收），
/// 最终由 RAII 守卫自动复位标记使会话自愈。
pub async fn run_virtual_display_blocking_bounded<F, W, Fut>(
    op_label: &'static str,
    timeout: Duration,
    in_flight: Arc<AtomicBool>,
    orchestrator: Arc<nndesk_application::HostSessionOrchestrator>,
    op: F,
    on_late_ok: Option<W>,
) -> Result<(), String>
where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    W: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    if in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("上一次虚拟屏操作仍在执行中，请稍候重试".to_owned());
    }
    let guard = InFlightFlagGuard(in_flight);
    let mut handle = tokio::task::spawn_blocking(op);
    match tokio::time::timeout(timeout, &mut handle).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(err))) => Err(err.to_string()),
        Ok(Err(err)) => Err(format!("{op_label}任务执行异常：{err}")),
        Err(_) => {
            orchestrator
                .mark_controlled_topology_reset_pending(DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW);
            tokio::spawn(async move {
                let _guard = guard;
                if let Ok(Ok(())) = handle.await
                    && let Some(cleanup) = on_late_ok
                {
                    cleanup().await;
                }
            });
            Err(format!("{op_label}执行超时（{}s）", timeout.as_secs()))
        }
    }
}

/// 物理屏分辨率超限且未启用虚拟屏驱动时返回给主控端的人性化中文引导（严禁裸露内部英文标识）。
pub(super) const PHYSICAL_DISPLAY_FALLBACK_USER_HINT: &str =
    "被控端物理屏不支持该分辨率，请在被控端「设置 → 驱动」启用虚拟屏驱动后使用超高分或窗口自适应";

/// 在阻塞线程池中有界执行同步 OS 操作。
pub(crate) async fn run_blocking_bounded<T, F>(op_label: &'static str, op: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AppError> + Send + 'static,
{
    match tokio::time::timeout(OS_CONTROL_OP_TIMEOUT, tokio::task::spawn_blocking(op)).await {
        Ok(Ok(Ok(val))) => Ok(val),
        Ok(Ok(Err(err))) => Err(err.to_string()),
        Ok(Err(err)) => Err(format!("{op_label}任务执行异常：{err}")),
        Err(_) => Err(format!("{op_label}执行超时（6s）")),
    }
}

/// 在独立后台任务中有界执行单项宿主机 OS 控制动作并回发 `SystemControlAck`。
pub(crate) fn spawn_bounded_system_ack_op<F, M>(
    ctx: Arc<ControlContext>,
    kind: SystemControlKind,
    op_label: &'static str,
    on_success: M,
    op: F,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&SessionControlState) + Send + 'static,
{
    spawn_system_ack_op_inner(ctx, kind, None, op_label, on_success, op);
}

pub(crate) fn new_async_op_lock() -> AsyncMutex<()> {
    AsyncMutex::new(())
}
