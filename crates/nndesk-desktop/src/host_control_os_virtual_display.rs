//! 桌面内嵌被控端多槽位虚拟屏创建、卸载、恢复与显示模式切换（拆离自 `host_control_os.rs`）。
//
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc, time::Duration};

use nndesk_proto::VirtualDisplayMode;
use nndesk_session_core::{
    ControlMessage, DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW, SystemControlKind,
    host::host_orchestrator::PendingDisplayAttach,
};
use tracing::warn;

use super::{
    VIRTUAL_DISPLAY_OP_TIMEOUT,
    elevation::{PHYSICAL_DISPLAY_FALLBACK_USER_HINT, is_physical_display_mode_mismatch},
    run_blocking_bounded, run_virtual_display_blocking_bounded,
    topology::{
        apply_runner_and_broadcast_topology, enumerate_displays_blocking,
        poll_dxgi_virtual_display, switch_runner_and_broadcast_topology,
    },
};
use crate::host_control::{ControlRxContext, restore_power_guard_bounded, send_system_control_ack};

/// 旧版请求与多槽请求共享设备身份校验，不再按分辨率猜测新屏归属。
pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlRxContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) {
    run_virtual_display_attach_task(
        ctx,
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        },
    );
}

/// 多槽位请求只通过控制消息传递尺寸，设备识别遵循挂载句柄。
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
        ControlMessage::AttachVirtualDisplay {
            slot,
            width,
            height,
            refresh_hz,
            mode,
        },
    );
}

/// 挂载只执行一次，枚举期间代际变化时仅对同一槽位和令牌重新探测，避免重复创建设备或发送回执。
///
/// 设计原因与约束：
/// - 供显式挂载虚拟屏（`SystemControlKind::VirtualDisplay`）与物理分辨率超上限自动回退超级屏（`SystemControlKind::DisplayMode`）复用同一闭环；
/// - 调用方必须已获取 `ctx.display_op_lock`，内部严禁再次获取该锁以免发生非重入异步互斥锁死锁；
/// - 最终未被系统确认时按挂载前快照定向回收本次新增句柄，避免驱动已建屏却持续探测不到目标时累积占槽。
async fn attach_virtual_display_locked(
    ctx: &Arc<ControlRxContext>,
    req_msg: ControlMessage,
    ack_kind: SystemControlKind,
) -> Result<(), String> {
    let requested_mode = match &req_msg {
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            ..
        } => Some((*width, *height, *refresh_hz)),
        ControlMessage::AttachVirtualDisplay {
            width,
            height,
            refresh_hz,
            ..
        } => Some((
            *width,
            *height,
            u16::try_from((*refresh_hz).clamp(1, u32::from(u16::MAX))).unwrap_or(60),
        )),
        _ => None,
    };
    let prev_names: HashSet<String> = ctx
        .orchestrator
        .displays()
        .into_iter()
        .map(|d| d.name)
        .collect();
    // 本次尝试的确认状态：提交成功后即使后续缺屏/送达失败也不再允许回滚。
    // 全生命周期持有受控显示拓扑围栏，防止并发漂移提交污染代际与注入器设备身份表。
    let _transition_guard = ctx.orchestrator.begin_controlled_topology_transition();
    let mut attempt = PendingDisplayAttach::begin(&ctx.orchestrator, ctx.session_id);

    let orch = Arc::clone(&ctx.orchestrator);
    let sid = ctx.session_id;
    let in_flight = Arc::clone(&ctx.virtual_display_op_in_flight);
    let orch_for_op = Arc::clone(&orch);
    let mut late_attempt = attempt.clone();
    let orch_for_rb = Arc::clone(&orch);
    run_virtual_display_blocking_bounded(
        "挂载虚拟显示器",
        VIRTUAL_DISPLAY_OP_TIMEOUT,
        in_flight,
        orch,
        move || orch_for_op.handle_virtual_display_control(sid, &req_msg),
        Some(move || async move {
            let _ = tokio::task::spawn_blocking(move || {
                late_attempt.observe_attached(&orch_for_rb, sid);
                let _ = late_attempt.rollback(&orch_for_rb, sid);
            })
            .await;
        }),
    )
    .await?;
    attempt.observe_attached(&ctx.orchestrator, ctx.session_id);

    if ctx.cancel_ctrl.is_cancelled() {
        ctx.orchestrator
            .mark_controlled_topology_reset_pending(DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW);
        return Ok(());
    }

    let expected_mode = attempt
        .is_in_place_resize()
        .then_some(requested_mode)
        .flatten();

    let Some((mut base_gen, mut handle)) = ctx.orchestrator.active_display_attachment(sid) else {
        rollback_attach_attempt(ctx, &attempt).await;
        return Err("未找到当前会话的虚拟屏".into());
    };
    attempt.observe_attachment(base_gen, handle.clone());
    for _ in 0..2 {
        let observed = tokio::select! {
            _ = ctx.cancel_ctrl.cancelled() => {
                ctx.orchestrator.mark_controlled_topology_reset_pending(
                    DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
                );
                return Ok(());
            }
            observed = poll_dxgi_virtual_display(&ctx.orchestrator, &prev_names, handle.device_name(), expected_mode) => observed,
        };

        if let Some((real_dxgi_id, refreshed)) = observed {
            let outcome = apply_runner_and_broadcast_topology(
                ctx,
                base_gen,
                ack_kind,
                refreshed,
                Some((&handle, real_dxgi_id)),
            )
            .await;
            if outcome.topology_visible {
                attempt.observe_topology_visibility(outcome.topology_generation);
            }
            attempt.observe_capture_binding(outcome.capture_bound);
            attempt.observe_peer_delivery(outcome.delivered);
            if outcome.delivered {
                send_system_control_ack(&ctx.peer_ctrl, &ctx.webrtc_slot, ack_kind, true, None)
                    .await;
                return Ok(());
            }
        }
        if ctx.cancel_ctrl.is_cancelled() || !ctx.orchestrator.is_session_active(sid) {
            ctx.orchestrator
                .mark_controlled_topology_reset_pending(DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW);
            return Ok(());
        }
        let Some((generation, current)) = ctx.orchestrator.active_display_attachment(sid) else {
            break;
        };
        if current.slot != handle.slot
            || current.token != handle.token
            || current.mode != handle.mode
        {
            break;
        }
        base_gen = generation;
        handle = current;
        attempt.observe_attachment(base_gen, handle.clone());
    }
    rollback_attach_attempt(ctx, &attempt).await;
    Err("虚拟屏尚未完成同步，请刷新显示器列表".into())
}

/// 挂载最终未被系统确认时，按本次新增句柄定向回收并交还原主流；已确认的尝试直接跳过。
///
/// 设计原因：驱动已建屏但枚举始终看不到目标时，临时号会持续占着会话主流与槽位，客户端重试会累积占槽。
/// 回收只覆盖“挂载前快照之外新增且仍未进入拓扑”的唯一屏幕，已确认设备（含被重排编号）、后来选中的屏、
/// 被替换句柄与其他会话均不受影响；驱动卸载失败只记录告警并保留句柄，作为还原/断线清理的重试依据，
/// 绝不把清理失败或本次送达失败升级成会话错误，也不把失败包装成成功。
async fn rollback_attach_attempt(ctx: &Arc<ControlRxContext>, attempt: &PendingDisplayAttach) {
    let attempt = attempt.clone();
    let orch = Arc::clone(&ctx.orchestrator);
    let sid = ctx.session_id;
    let result = run_blocking_bounded("回收未确认虚拟屏", move || {
        attempt.rollback(&orch, sid)
    })
    .await;
    if let Err(error) = result {
        warn!(
            session_id = %sid,
            "未确认虚拟屏定向回收失败，已保留句柄等待还原重试：{error}"
        );
    }
}

/// 保持挂载与轮询串行，只有整个操作失败才发一次失败回执。
fn run_virtual_display_attach_task(ctx: Arc<ControlRxContext>, req_msg: ControlMessage) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        if let Err(reason) =
            attach_virtual_display_locked(&ctx, req_msg, SystemControlKind::VirtualDisplay).await
        {
            warn!(session_id = %ctx.session_id, "挂载虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
        }
    });
}

/// 卸载本身会推进代际，因此在卸载之后、异步枚举之前取得基线。
pub(crate) fn spawn_detach_virtual_display_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let _transition_guard = ctx.orchestrator.begin_controlled_topology_transition();
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;

        let orch = Arc::clone(&ctx.orchestrator);
        let sid = ctx.session_id;
        let in_flight = Arc::clone(&ctx.virtual_display_op_in_flight);
        let orch_for_op = Arc::clone(&orch);
        if let Err(reason) = run_virtual_display_blocking_bounded(
            "卸载指定虚拟显示器",
            VIRTUAL_DISPLAY_OP_TIMEOUT,
            in_flight,
            orch,
            move || {
                orch_for_op.handle_virtual_display_control(
                    sid,
                    &ControlMessage::DetachVirtualDisplay { display_id },
                )
            },
            None::<fn() -> std::future::Ready<()>>,
        )
        .await
        {
            warn!(session_id = %sid, display_id, "卸载虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::DetachVirtualDisplay,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let base_gen = ctx.orchestrator.displays_with_generation().0;
        let refreshed = enumerate_displays_blocking(&ctx.orchestrator).await;
        switch_runner_and_broadcast_topology(
            &ctx,
            base_gen,
            refreshed,
            SystemControlKind::DetachVirtualDisplay,
        )
        .await;
    });
}

/// 还原完成才取得代际，避免旧枚举反向覆盖其他会话的更新。
pub(crate) fn spawn_restore_displays_op(ctx: Arc<ControlRxContext>) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let _transition_guard = ctx.orchestrator.begin_controlled_topology_transition();
        ctx.subordinate_runners
            .shutdown_all(nndesk_session_core::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ))
            .await;
        let orch = Arc::clone(&ctx.orchestrator);
        let power_guard = ctx.power_guard.clone();
        let sid = ctx.session_id;
        let in_flight = Arc::clone(&ctx.virtual_display_op_in_flight);
        let orch_for_op = Arc::clone(&orch);
        let restore_res = run_virtual_display_blocking_bounded(
            "还原远端显示器拓扑与分辨率缩放",
            VIRTUAL_DISPLAY_OP_TIMEOUT,
            in_flight,
            orch,
            move || {
                let mut errors = Vec::new();
                if let Err(err) = orch_for_op
                    .handle_virtual_display_control(sid, &ControlMessage::RestoreDisplays)
                {
                    errors.push(err.to_string());
                }
                if let Err(err) = power_guard.restore_display_settings_now() {
                    errors.push(err.to_string());
                }
                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(nndesk_session_core::AppError::Internal(format!(
                        "partial={}: {}",
                        errors.len(),
                        errors.join("；")
                    )))
                }
            },
            None::<fn() -> std::future::Ready<()>>,
        )
        .await;
        if let Err(reason) = restore_res {
            warn!(session_id = %sid, "还原远端显示器存在失败：{reason}");
            // 部分失败（errors.len() < 2）时仍须重枚举并切回存活物理屏、广播拓扑，防止运行器卡在已卸载虚拟屏（P3-3）。
            if !reason.starts_with("partial=2:") {
                let base_gen = ctx.orchestrator.displays_with_generation().0;
                let refreshed = enumerate_displays_blocking(&ctx.orchestrator).await;
                switch_runner_and_broadcast_topology(
                    &ctx,
                    base_gen,
                    refreshed,
                    SystemControlKind::RestoreDisplays,
                )
                .await;
            }
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::RestoreDisplays,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let base_gen = ctx.orchestrator.displays_with_generation().0;
        let refreshed = enumerate_displays_blocking(&ctx.orchestrator).await;
        switch_runner_and_broadcast_topology(
            &ctx,
            base_gen,
            refreshed,
            SystemControlKind::RestoreDisplays,
        )
        .await;
    });
}

/// 模式变更成功后才确定异步枚举的代际，拒绝其间已失效的显示器快照。
/// - 物理屏支持目标模式时直接切换并标记 `power_guard` 以便断开时复原；
/// - 遇到物理屏上限/任意尺寸不匹配（`physical_display_mode_mismatch`）时，自动无感回退挂载独占超级屏承载目标分辨率；
/// - 若被控端尚未安装虚拟屏驱动导致超级屏回退亦失败，返回干净人性化的中文引导，绝不向用户裸露 `physical_display_mode_mismatch` 内部码。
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
                    restore_power_guard_bounded(ctx.power_guard.clone(), true).await;
                    return;
                }
                let base_gen = ctx.orchestrator.displays_with_generation().0;
                let refreshed = enumerate_displays_blocking(&ctx.orchestrator).await;
                switch_runner_and_broadcast_topology(
                    &ctx,
                    base_gen,
                    refreshed,
                    SystemControlKind::DisplayMode,
                )
                .await;
            }
            Err(reason) if is_physical_display_mode_mismatch(&reason) => {
                // 若当前目标本身已是虚拟屏/超级屏，严禁触发 `make_primary: true` 覆盖式回退以免拆毁扩展虚拟屏或造成物理屏反复闪烁。
                let target_is_virtual = ctx
                    .orchestrator
                    .displays()
                    .into_iter()
                    .find(|d| d.id == display_id)
                    .is_some_and(|d| d.is_virtual);
                if target_is_virtual {
                    send_system_control_ack(
                        &ctx.peer_ctrl,
                        &ctx.webrtc_slot,
                        SystemControlKind::DisplayMode,
                        false,
                        Some(format!(
                            "当前虚拟显示器暂不支持 {width}×{height}，请在虚拟屏支持的分辨率档位中选择"
                        )),
                    )
                    .await;
                    return;
                }
                let fallback_msg = ControlMessage::RequestVirtualDisplay {
                    width,
                    height,
                    refresh_hz: if refresh_hz == 0 { 60 } else { refresh_hz },
                    make_primary: true,
                };
                if let Err(fallback_err) = attach_virtual_display_locked(
                    &ctx,
                    fallback_msg,
                    SystemControlKind::DisplayMode,
                )
                .await
                {
                    warn!(
                        session_id = %ctx.session_id,
                        display_id,
                        width,
                        height,
                        refresh_hz,
                        "物理屏不支持请求分辨率且自动回退独占超级屏不可用：{fallback_err}"
                    );
                    let detail = if fallback_err.contains("正在使用虚拟屏")
                        || fallback_err.contains("冲突")
                    {
                        fallback_err
                    } else {
                        PHYSICAL_DISPLAY_FALLBACK_USER_HINT.to_owned()
                    };
                    send_system_control_ack(
                        &ctx.peer_ctrl,
                        &ctx.webrtc_slot,
                        SystemControlKind::DisplayMode,
                        false,
                        Some(detail),
                    )
                    .await;
                }
            }
            Err(reason) => {
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::DisplayMode,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}
