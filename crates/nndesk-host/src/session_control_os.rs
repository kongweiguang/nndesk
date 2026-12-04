//! 无头被控端 Plane 0 系统控制与多槽位虚拟屏显示拓扑异步执行器。
//!
//! @author kongweiguang

#[path = "session_control_topology.rs"]
mod topology;

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{AppError, ControlMessage, ports::transport::PeerTransport};
use nndesk_domain::{PrivacyScreenMode, VirtualDisplayMode};
use nndesk_protocol::SystemControlKind;
use tokio::sync::Mutex as AsyncMutex;
use tracing::warn;

use topology::{
    apply_runner_and_broadcast_topology, enumerate_displays_or_override, poll_dxgi_virtual_display,
    switch_runner_and_broadcast_topology, synthesize_virtual_display_list,
};

use crate::session_control::{ControlContext, send_system_control_ack};

pub(crate) const OS_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(6);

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
pub(crate) fn spawn_bounded_system_ack_op<F>(
    ctx: Arc<ControlContext>,
    kind: SystemControlKind,
    op_label: &'static str,
    flag_update_on_success: Option<(Arc<AtomicBool>, bool)>,
    op: F,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
{
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                if let Some((flag, value)) = flag_update_on_success {
                    flag.store(value, Ordering::SeqCst);
                }
                if ctx.cancel.is_cancelled() {
                    crate::session_control::restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                    )
                    .await;
                    return;
                }
                send_system_control_ack(&ctx.peer, kind, true, None).await;
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                send_system_control_ack(&ctx.peer, kind, false, Some(reason)).await;
            }
        }
    });
}

pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlContext>, mode: PrivacyScreenMode) {
    let target_active = mode != PrivacyScreenMode::Off;
    let flag_update = Some((
        Arc::clone(&ctx.control_state.privacy_screen_active),
        target_active,
    ));
    let control = Arc::clone(&ctx.system_control);
    spawn_bounded_system_ack_op(
        ctx,
        SystemControlKind::PrivacyScreen,
        "切换远端防窥模式",
        flag_update,
        move || control.set_privacy_mode(mode),
    );
}

pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) {
    run_attach_virtual_display_task(
        ctx,
        width,
        height,
        refresh_hz,
        make_primary,
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        },
    );
}

pub(crate) fn spawn_attach_virtual_display_op(
    ctx: Arc<ControlContext>,
    slot: u8,
    width: u32,
    height: u32,
    refresh_hz: u32,
    mode: VirtualDisplayMode,
) {
    let hz_u16 = u16::try_from(refresh_hz.clamp(1, u32::from(u16::MAX))).unwrap_or(60);
    run_attach_virtual_display_task(
        ctx,
        width,
        height,
        hz_u16,
        mode == VirtualDisplayMode::SuperScreenExclusive,
        ControlMessage::AttachVirtualDisplay {
            slot,
            width,
            height,
            refresh_hz,
            mode,
        },
    );
}

fn run_attach_virtual_display_task(
    ctx: Arc<ControlContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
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
        let inj = Arc::clone(&ctx.injector);
        let sid = ctx.session_id;
        if let Err(reason) = run_blocking_bounded("激活虚拟显示器", move || {
            let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
            orch.handle_control_message(sid, &req_msg, &mut **inj_guard)
        })
        .await
        {
            warn!(session_id = %sid, "激活虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let handle_display_id = ctx.orchestrator.active_display_id(sid).unwrap_or(0);
        let (real_dxgi_id, refreshed) = match &ctx.deps.displays_override {
            Some(base_displays) => (
                handle_display_id,
                synthesize_virtual_display_list(
                    base_displays,
                    handle_display_id,
                    width,
                    height,
                    refresh_hz,
                    make_primary,
                ),
            ),
            None => poll_dxgi_virtual_display(&prev_names, handle_display_id, width, height).await,
        };

        if real_dxgi_id != handle_display_id {
            let mut inj_guard = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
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

pub(crate) fn spawn_detach_virtual_display_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector);
        let sid = ctx.session_id;
        if let Err(reason) = run_blocking_bounded("卸载虚拟显示器", move || {
            let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
            orch.handle_control_message(
                sid,
                &ControlMessage::DetachVirtualDisplay { display_id },
                &mut **inj_guard,
            )
        })
        .await
        {
            send_system_control_ack(
                &ctx.peer,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let refreshed = enumerate_displays_or_override(&ctx).await;
        let next_active = ctx
            .orchestrator
            .active_display_id(sid)
            .or_else(|| refreshed.first().map(|d| d.id));
        switch_runner_and_broadcast_topology(
            &ctx,
            next_active,
            refreshed,
            SystemControlKind::VirtualDisplay,
        )
        .await;
    });
}

pub(crate) fn spawn_restore_displays_op(ctx: Arc<ControlContext>) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        ctx.subordinate_runners
            .shutdown_all(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ))
            .await;
        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector);
        let sid = ctx.session_id;
        let virtual_res = run_blocking_bounded("还原虚拟显示器", move || {
            let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
            orch.handle_control_message(sid, &ControlMessage::RestoreDisplays, &mut **inj_guard)
        })
        .await;

        let control = Arc::clone(&ctx.system_control);
        let mode_res = run_blocking_bounded("还原物理分辨率与缩放设置", move || {
            control.restore_display_settings()
        })
        .await;

        let mut errors = Vec::new();
        if let Err(reason) = virtual_res {
            errors.push(reason);
        }
        if let Err(reason) = mode_res {
            errors.push(reason);
        } else {
            ctx.control_state
                .display_mode_modified
                .store(false, Ordering::SeqCst);
        }

        let refreshed = enumerate_displays_or_override(&ctx).await;
        let target_display = refreshed
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| refreshed.first())
            .map(|d| d.id)
            .unwrap_or_else(|| ctx.orchestrator.active_display_id(sid).unwrap_or(0));

        if errors.is_empty() {
            switch_runner_and_broadcast_topology(
                &ctx,
                Some(target_display),
                refreshed,
                SystemControlKind::RestoreDisplays,
            )
            .await;
            return;
        }
        if errors.len() < 2 {
            apply_runner_and_broadcast_topology(&ctx, Some(target_display), refreshed).await;
        }
        send_system_control_ack(
            &ctx.peer,
            SystemControlKind::RestoreDisplays,
            false,
            Some(errors.join("；")),
        )
        .await;
    });
}

pub(crate) fn spawn_list_display_modes_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        let control = Arc::clone(&ctx.system_control);
        let modes = run_blocking_bounded("枚举显示器分辨率档位", move || {
            control.list_display_modes(display_id)
        })
        .await
        .unwrap_or_default();
        let _ = ctx
            .peer
            .send_control(&ControlMessage::DisplayModesList { display_id, modes })
            .await;
    });
}

pub(crate) fn spawn_set_display_mode_op(
    ctx: Arc<ControlContext>,
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let control = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整分辨率", move || {
            control.set_display_mode(display_id, width, height, refresh_hz)
        })
        .await
        {
            Ok(()) => {
                ctx.control_state
                    .display_mode_modified
                    .store(true, Ordering::SeqCst);
                if ctx.cancel.is_cancelled() {
                    crate::session_control::restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                    )
                    .await;
                    return;
                }
                let mut refreshed = enumerate_displays_or_override(&ctx).await;
                if ctx.deps.displays_override.is_some()
                    && let Some(item) = refreshed.iter_mut().find(|d| d.id == display_id)
                {
                    item.width = width;
                    item.height = height;
                    item.refresh_hz = refresh_hz;
                }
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
                    &ctx.peer,
                    SystemControlKind::DisplayMode,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

pub(crate) fn spawn_set_display_scale_op(
    ctx: Arc<ControlContext>,
    display_id: u16,
    scale_percent: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let control = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整系统缩放", move || {
            control.set_display_scale(display_id, scale_percent)
        })
        .await
        {
            Ok(()) => {
                ctx.control_state
                    .display_mode_modified
                    .store(true, Ordering::SeqCst);
                if ctx.cancel.is_cancelled() {
                    crate::session_control::restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                    )
                    .await;
                    return;
                }
                let mut refreshed = enumerate_displays_or_override(&ctx).await;
                if ctx.deps.displays_override.is_some()
                    && let Some(item) = refreshed.iter_mut().find(|d| d.id == display_id)
                {
                    item.scale_percent = scale_percent;
                    item.dpi_scale_percent = scale_percent;
                }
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
                    &ctx.peer,
                    SystemControlKind::DisplayScale,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

pub(crate) fn spawn_list_installed_apps_op(ctx: Arc<ControlContext>) {
    tokio::spawn(async move {
        let control = Arc::clone(&ctx.system_control);
        let apps = run_blocking_bounded("枚举已安装应用", move || {
            control.list_installed_apps()
        })
        .await
        .unwrap_or_default();
        let _ = ctx
            .peer
            .send_control(&ControlMessage::InstalledAppsList { apps })
            .await;
    });
}

pub(crate) fn new_async_op_lock() -> AsyncMutex<()> {
    AsyncMutex::new(())
}
