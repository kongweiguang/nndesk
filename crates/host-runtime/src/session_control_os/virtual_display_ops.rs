//! 无头被控端多槽位虚拟显示器激活、回收与拓扑还原执行器（`session_control_os` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    ControlMessage, DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
    host::host_orchestrator::PendingDisplayAttach,
};
use nndesk_domain::VirtualDisplayMode;
use nndesk_protocol::SystemControlKind;
use tracing::warn;

use super::{
    VIRTUAL_DISPLAY_OP_TIMEOUT, run_blocking_bounded, run_virtual_display_blocking_bounded,
    topology::{
        apply_runner_and_broadcast_topology, enumerate_displays_or_override,
        poll_dxgi_virtual_display, switch_runner_and_broadcast_topology,
        synthesize_virtual_display_list,
    },
};
use crate::session_control::{ControlContext, send_system_control_ack};

pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) {
    run_attach_virtual_display_task(
        ctx,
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
    run_attach_virtual_display_task(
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

/// 在阻塞线程池中有界执行虚拟显示器控制消息，绝不持有 `input_injector` 锁。
async fn handle_virtual_display_blocking(
    ctx: &Arc<ControlContext>,
    op_label: &'static str,
    msg: ControlMessage,
    late_attach_rollback: Option<PendingDisplayAttach>,
) -> Result<(), String> {
    let orch = Arc::clone(&ctx.orchestrator);
    let sid = ctx.session_id;
    let in_flight = Arc::clone(&ctx.virtual_display_op_in_flight);
    let orch_for_op = Arc::clone(&orch);
    let on_late_ok = late_attach_rollback.map(|mut attempt| {
        let orch_for_rb = Arc::clone(&orch);
        move || async move {
            let _ = tokio::task::spawn_blocking(move || {
                attempt.observe_attached(&orch_for_rb, sid);
                let _ = attempt.rollback(&orch_for_rb, sid);
            })
            .await;
        }
    });
    run_virtual_display_blocking_bounded(
        op_label,
        VIRTUAL_DISPLAY_OP_TIMEOUT,
        in_flight,
        orch,
        move || orch_for_op.handle_virtual_display_control(sid, &msg),
        on_late_ok,
    )
    .await
}

/// 驱动只激活一次。若异步轮询被更新抢先提交，仅对同一槽位和令牌重新枚举，最终只回执一次。
///
/// 设计原因与约束：供显式虚拟屏请求与 `SetDisplayMode` 超物理屏上限自动回退超级屏复用，调用方必须已持有 `display_op_lock`；
/// 最终未被系统确认时按挂载前快照定向回收本次新增句柄，避免驱动已建屏却持续探测不到目标时累积占槽。
pub(super) async fn attach_virtual_display_locked(
    ctx: &Arc<ControlContext>,
    req_msg: ControlMessage,
    ack_kind: SystemControlKind,
) -> Result<(), String> {
    let (width, height, refresh_hz, make_primary) = match &req_msg {
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        } => (*width, *height, *refresh_hz, *make_primary),
        ControlMessage::AttachVirtualDisplay {
            width,
            height,
            refresh_hz,
            mode,
            ..
        } => (
            *width,
            *height,
            u16::try_from((*refresh_hz).clamp(1, u32::from(u16::MAX))).unwrap_or(60),
            *mode == VirtualDisplayMode::SuperScreenExclusive,
        ),
        _ => (1920, 1080, 60, false),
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

    handle_virtual_display_blocking(ctx, "激活虚拟显示器", req_msg, Some(attempt.clone())).await?;
    attempt.observe_attached(&ctx.orchestrator, ctx.session_id);
    if ctx.cancel.is_cancelled() {
        ctx.orchestrator
            .mark_controlled_topology_reset_pending(DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW);
        return Ok(());
    }

    let expected_mode = attempt
        .is_in_place_resize()
        .then_some((width, height, refresh_hz));

    let sid = ctx.session_id;
    let Some((mut base_gen, mut handle)) = ctx.orchestrator.active_display_attachment(sid) else {
        rollback_attach_attempt(ctx, &attempt).await;
        return Err("未找到当前会话的虚拟屏".into());
    };
    attempt.observe_attachment(base_gen, handle.clone());
    for _ in 0..2 {
        let handle_display_id = handle.display_id;
        let expected_device_name = handle.device_name();
        let observed = match &ctx.deps.displays_override {
            Some(base_displays) => {
                let mut list = synthesize_virtual_display_list(
                    base_displays,
                    handle_display_id,
                    width,
                    height,
                    refresh_hz,
                    make_primary,
                );
                if let Some(name) = expected_device_name
                    && let Some(display) = list.last_mut()
                {
                    display.name = name.to_owned();
                }
                Some((handle_display_id, list))
            }
            None => {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => {
                        ctx.orchestrator.mark_controlled_topology_reset_pending(
                            DEFAULT_CONTROLLED_TOPOLOGY_RESET_WINDOW,
                        );
                        return Ok(());
                    }
                    observed = poll_dxgi_virtual_display(&prev_names, expected_device_name, expected_mode) => observed,
                }
            }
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
            // 拓扑可见、采集绑定与对端送达分别记录；只有未绑定的挂载才允许精确回收。
            if outcome.topology_visible {
                attempt.observe_topology_visibility(outcome.topology_generation);
            }
            attempt.observe_capture_binding(outcome.capture_bound);
            attempt.observe_peer_delivery(outcome.delivered);
            if outcome.delivered {
                send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, ack_kind, true, None).await;
                return Ok(());
            }
        }
        if ctx.cancel.is_cancelled() || !ctx.orchestrator.is_session_active(sid) {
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
/// 被替换句柄与其他会话均不受影响；驱动卸载失败只记录告警并保留句柄，作为还原/断线清理的重试依据。
async fn rollback_attach_attempt(ctx: &Arc<ControlContext>, attempt: &PendingDisplayAttach) {
    let attempt = attempt.clone();
    let orchestrator = Arc::clone(&ctx.orchestrator);
    let sid = ctx.session_id;
    let result = run_blocking_bounded("回收未确认虚拟屏", move || {
        attempt.rollback(&orchestrator, sid)
    })
    .await;
    if let Err(error) = result {
        warn!(
            session_id = %sid,
            "未确认虚拟屏定向回收失败，已保留句柄等待还原重试：{error}"
        );
    }
}

fn run_attach_virtual_display_task(ctx: Arc<ControlContext>, req_msg: ControlMessage) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        if let Err(reason) =
            attach_virtual_display_locked(&ctx, req_msg, SystemControlKind::VirtualDisplay).await
        {
            warn!(session_id = %ctx.session_id, "激活虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer,
                &ctx.webrtc_slot,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
        }
    });
}

/// 关屏操作本身会推进代际，必须在卸载完成之后、枚举开始之前取得基线。
pub(crate) fn spawn_detach_virtual_display_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let _transition_guard = ctx.orchestrator.begin_controlled_topology_transition();
        ctx.subordinate_runners
            .unsubscribe_display(display_id)
            .await;
        if let Err(reason) = handle_virtual_display_blocking(
            &ctx,
            "卸载虚拟显示器",
            ControlMessage::DetachVirtualDisplay { display_id },
            None,
        )
        .await
        {
            let kind = SystemControlKind::DetachVirtualDisplay;
            send_system_control_ack(&ctx.peer, &ctx.webrtc_slot, kind, false, Some(reason)).await;
            return;
        }

        let base_gen = ctx.orchestrator.displays_with_generation().0;
        let refreshed = enumerate_displays_or_override(&ctx).await;
        switch_runner_and_broadcast_topology(
            &ctx,
            base_gen,
            refreshed,
            SystemControlKind::DetachVirtualDisplay,
        )
        .await;
    });
}

/// 还原后才建立枚举基线，部分成功只更新有效拓扑，保留原操作的失败回执。
pub(crate) fn spawn_restore_displays_op(ctx: Arc<ControlContext>) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let _transition_guard = ctx.orchestrator.begin_controlled_topology_transition();
        ctx.subordinate_runners
            .shutdown_all(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ))
            .await;
        let virtual_res = handle_virtual_display_blocking(
            &ctx,
            "还原虚拟显示器",
            ControlMessage::RestoreDisplays,
            None,
        )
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

        let base_gen = ctx.orchestrator.displays_with_generation().0;
        let refreshed = enumerate_displays_or_override(&ctx).await;
        if errors.is_empty() {
            switch_runner_and_broadcast_topology(
                &ctx,
                base_gen,
                refreshed,
                SystemControlKind::RestoreDisplays,
            )
            .await;
            return;
        }
        if errors.len() < 2 {
            apply_runner_and_broadcast_topology(
                &ctx,
                base_gen,
                SystemControlKind::RestoreDisplays,
                refreshed,
                None,
            )
            .await;
        }
        send_system_control_ack(
            &ctx.peer,
            &ctx.webrtc_slot,
            SystemControlKind::RestoreDisplays,
            false,
            Some(errors.join("；")),
        )
        .await;
    });
}
