//! 桌面内嵌被控端 Plane 0 系统控制与多槽位虚拟屏显示拓扑异步执行器：
//! - 将全部可能阻塞的 Win32/IddCx/OS 系统控制统一下沉至 `tokio::spawn` + 6 秒超时 + `spawn_blocking`；
//! - 支持多槽位 `AttachVirtualDisplay` / `DetachVirtualDisplay` / `RequestVirtualDisplay` / `RestoreDisplays`，
//!   轮询真实 DXGI 显示器清单对齐 `display_id` 并广播最新 `DisplayTopology`。
//!
//! @author kongweiguang

#[path = "host_control_topology.rs"]
mod topology;

use std::{collections::HashSet, sync::Arc, time::Duration};

use nndesk_application::{
    AppError, ControlMessage, SystemControlKind, ports::transport::PeerTransport,
};
use nndesk_domain::{PrivacyScreenMode, VirtualDisplayMode};
use tracing::warn;

use topology::{
    enumerate_displays_blocking, poll_dxgi_virtual_display, switch_runner_and_broadcast_topology,
};

use crate::host_control::{
    ControlRxContext, HostPowerSessionGuard, restore_power_guard_bounded, send_system_control_ack,
};

pub(crate) const OS_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// 在阻塞线程池中有界执行同步 OS 调用，统一收敛业务错误、任务异常与 6 秒超时。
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

/// 在独立后台任务中有界执行单项 OS 控制并在成功后更新守卫脏标记。
pub(crate) fn spawn_bounded_system_ack_op<F, M>(
    ctx: Arc<ControlRxContext>,
    kind: SystemControlKind,
    op_label: &'static str,
    op: F,
    on_success: M,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&HostPowerSessionGuard) + Send + 'static,
{
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                on_success(&ctx.power_guard);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone()).await;
                    return;
                }
                send_system_control_ack(&ctx.peer_ctrl, kind, true, None).await;
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                send_system_control_ack(&ctx.peer_ctrl, kind, false, Some(reason)).await;
            }
        }
    });
}

/// 异步派发 `SetPrivacyMode` 精细防窥模式控制。
pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlRxContext>, mode: PrivacyScreenMode) {
    let active = mode != PrivacyScreenMode::Off;
    let sys = Arc::clone(&ctx.system_control);
    spawn_bounded_system_ack_op(
        ctx,
        SystemControlKind::PrivacyScreen,
        "切换远端防窥模式",
        move || sys.set_privacy_mode(mode),
        move |guard| guard.mark_privacy_screen(active),
    );
}

/// 异步派发旧版 `RequestVirtualDisplay` 兼容请求。
pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlRxContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) {
    run_virtual_display_attach_task(
        ctx,
        width,
        height,
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        },
    );
}

/// 异步派发多槽位 `AttachVirtualDisplay`：挂载新虚拟屏、轮询真实 DXGI 编号并广播拓扑。
pub(crate) fn spawn_attach_virtual_display_op(
    ctx: Arc<ControlRxContext>,
    slot: u8,
    width: u32,
    height: u32,
    refresh_hz: u32,
    mode: VirtualDisplayMode,
) {
    run_virtual_display_attach_task(
        ctx,
        width,
        height,
        ControlMessage::AttachVirtualDisplay {
            slot,
            width,
            height,
            refresh_hz,
            mode,
        },
    );
}

fn run_virtual_display_attach_task(
    ctx: Arc<ControlRxContext>,
    width: u32,
    height: u32,
    req_msg: ControlMessage,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let prev_names: HashSet<String> = ctx
            .orchestrator
            .displays()
            .into_iter()
            .map(|d| d.name)
            .collect();

        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector_for_ctrl);
        let sid = ctx.session_id;
        if let Err(reason) = run_blocking_bounded("挂载虚拟显示器", move || {
            let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
            orch.handle_control_message(sid, &req_msg, &mut **inj_guard)
        })
        .await
        {
            warn!(session_id = %sid, "挂载虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let handle_display_id = ctx.orchestrator.active_display_id(sid).unwrap_or(0);
        let (real_dxgi_id, refreshed) =
            poll_dxgi_virtual_display(&prev_names, handle_display_id, width, height).await;

        if real_dxgi_id != handle_display_id {
            let mut inj_guard = ctx
                .injector_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let _ = ctx.orchestrator.handle_control_message(
                sid,
                &ControlMessage::SwitchDisplay {
                    display_id: real_dxgi_id,
                },
                &mut **inj_guard,
            );
        }

        switch_runner_and_broadcast_topology(
            &ctx,
            Some(real_dxgi_id),
            refreshed,
            SystemControlKind::VirtualDisplay,
        )
        .await;
    });
}

/// 异步派发 `DetachVirtualDisplay`：先回收该屏从属编码器，再卸载指定虚拟屏并刷新拓扑。
pub(crate) fn spawn_detach_virtual_display_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;

        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector_for_ctrl);
        let sid = ctx.session_id;
        if let Err(reason) = run_blocking_bounded("卸载指定虚拟显示器", move || {
            let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
            orch.handle_control_message(
                sid,
                &ControlMessage::DetachVirtualDisplay { display_id },
                &mut **inj_guard,
            )
        })
        .await
        {
            warn!(session_id = %sid, display_id, "卸载虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let refreshed = enumerate_displays_blocking().await;
        let next_active = ctx
            .orchestrator
            .active_display_id(sid)
            .filter(|id| refreshed.is_empty() || refreshed.iter().any(|d| d.id == *id))
            .or_else(|| {
                refreshed
                    .iter()
                    .find(|d| d.is_primary)
                    .or_else(|| refreshed.first())
                    .map(|d| d.id)
            });

        switch_runner_and_broadcast_topology(
            &ctx,
            next_active,
            refreshed,
            SystemControlKind::VirtualDisplay,
        )
        .await;
    });
}

/// 异步派发 `RestoreDisplays`：还原全部虚拟显示器与物理分辨率/DPI 缩放并广播拓扑。
pub(crate) fn spawn_restore_displays_op(ctx: Arc<ControlRxContext>) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        ctx.subordinate_runners
            .shutdown_all(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ))
            .await;
        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector_for_ctrl);
        let power_guard = ctx.power_guard.clone();
        let sid = ctx.session_id;
        if let Err(reason) =
            run_blocking_bounded("还原远端显示器拓扑与分辨率缩放", move || {
                let vdisp_res = {
                    let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
                    orch.handle_control_message(
                        sid,
                        &ControlMessage::RestoreDisplays,
                        &mut **inj_guard,
                    )
                };
                let phys_res = power_guard.restore_display_settings_now();
                vdisp_res.and(phys_res)
            })
            .await
        {
            warn!(session_id = %sid, "还原远端显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::RestoreDisplays,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let refreshed = enumerate_displays_blocking().await;
        let target_display = refreshed
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| refreshed.first())
            .map(|d| d.id)
            .unwrap_or_else(|| ctx.orchestrator.active_display_id(sid).unwrap_or(0));

        switch_runner_and_broadcast_topology(
            &ctx,
            Some(target_display),
            refreshed,
            SystemControlKind::RestoreDisplays,
        )
        .await;
    });
}

/// 异步派发 `ListDisplayModes`。
pub(crate) fn spawn_list_display_modes_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        let sys = Arc::clone(&ctx.system_control);
        let modes = match run_blocking_bounded("枚举显示器分辨率档位", move || {
            sys.list_display_modes(display_id)
        })
        .await
        {
            Ok(list) => list,
            Err(reason) => {
                warn!(session_id = %ctx.session_id, display_id, "{reason}");
                Vec::new()
            }
        };
        let _ = ctx
            .peer_ctrl
            .send_control(&ControlMessage::DisplayModesList { display_id, modes })
            .await;
    });
}

/// 异步派发 `SetDisplayMode`。
pub(crate) fn spawn_set_display_mode_op(
    ctx: Arc<ControlRxContext>,
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let sys = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整显示器分辨率", move || {
            sys.set_display_mode(display_id, width, height, refresh_hz)
        })
        .await
        {
            Ok(()) => {
                ctx.power_guard.mark_display_mode_modified(true);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone()).await;
                    return;
                }
                let refreshed = enumerate_displays_blocking().await;
                switch_runner_and_broadcast_topology(
                    &ctx,
                    None,
                    refreshed,
                    SystemControlKind::DisplayMode,
                )
                .await;
            }
            Err(reason) => {
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::DisplayMode,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步派发 `SetDisplayScale` / `SetDisplayDpiScale`。
pub(crate) fn spawn_set_display_scale_op(
    ctx: Arc<ControlRxContext>,
    display_id: u16,
    scale_percent: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let sys = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整系统 DPI 缩放", move || {
            sys.set_display_scale(display_id, scale_percent)
        })
        .await
        {
            Ok(()) => {
                ctx.power_guard.mark_display_mode_modified(true);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone()).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
                let refreshed = enumerate_displays_blocking().await;
                switch_runner_and_broadcast_topology(
                    &ctx,
                    None,
                    refreshed,
                    SystemControlKind::DisplayScale,
                )
                .await;
            }
            Err(reason) => {
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::DisplayScale,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步派发 `ListInstalledApps`。
pub(crate) fn spawn_list_installed_apps_op(ctx: Arc<ControlRxContext>) {
    tokio::spawn(async move {
        let sys = Arc::clone(&ctx.system_control);
        let apps =
            match run_blocking_bounded("枚举已安装应用", move || sys.list_installed_apps()).await
            {
                Ok(list) => list,
                Err(reason) => {
                    warn!(session_id = %ctx.session_id, "{reason}");
                    Vec::new()
                }
            };
        let _ = ctx
            .peer_ctrl
            .send_control(&ControlMessage::InstalledAppsList { apps })
            .await;
    });
}
