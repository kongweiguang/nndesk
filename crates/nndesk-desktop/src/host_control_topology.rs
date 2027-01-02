//! 桌面内嵌被控端虚拟屏 DXGI 轮询识别与 `DisplayTopology` 热切换广播助手（`host_control_os` 子模块）。
//!
//! @author kongweiguang

use std::{collections::HashSet, time::Duration};

use nndesk_media::{CaptureFactory, capture::VirtualDisplaySettleTracker};
use nndesk_session_core::{
    AppError, ControlMessage, HostSessionOrchestrator, SessionTopologySyncState, SystemControlKind,
    ports::media::{DisplayInfo, VirtualDisplayHandle},
};

use crate::host_control::{ControlRxContext, send_system_control_ack};

const VIRTUAL_DISPLAY_POLL_STEP: Duration = Duration::from_millis(100);
const VIRTUAL_DISPLAY_POLL_MAX_STEPS: usize = 15;
const VIRTUAL_DISPLAY_SETTLE_STREAK: usize = 2;

/// 一次拓扑应用分别报告拓扑可见、采集绑定和对端送达，避免把 runner 绑定失败误记成已确认挂载。
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TopologyApply {
    pub topology_visible: bool,
    pub capture_bound: bool,
    pub delivered: bool,
    pub topology_generation: Option<u64>,
}

impl TopologyApply {
    /// 未提交：没有可回收之外的拓扑副作用。
    const fn rejected() -> Self {
        Self {
            topology_visible: false,
            capture_bound: false,
            delivered: false,
            topology_generation: None,
        }
    }

    /// 已提交但尚未绑定采集 runner，挂载方仍应按精确句柄尝试回滚。
    const fn visible(generation: u64) -> Self {
        Self {
            topology_visible: true,
            capture_bound: false,
            delivered: false,
            topology_generation: Some(generation),
        }
    }

    /// 采集绑定已成功；后续送达失败不能回滚仍在工作的屏幕。
    const fn bound(generation: u64, delivered: bool) -> Self {
        Self {
            topology_visible: true,
            capture_bound: true,
            delivered,
            topology_generation: Some(generation),
        }
    }
}

/// 只接受连续落稳的唯一候选，超时时禁止用临时编号替代真实身份。
/// 原地改分辨率时传入 `expected_mode`，防止设备名不变时对旧分辨率提前确认收敛。
///
/// 枚举统一走组合根注入的依赖：无桌面验收与真实 DXGI 必须共用同一控制闭环，否则测试替身创建的
/// 模拟设备在系统枚举里永远不可见，挂载一定被“尚未完成同步”拒绝。
pub(super) async fn poll_dxgi_virtual_display(
    orchestrator: &HostSessionOrchestrator,
    prev_names: &HashSet<String>,
    expected_device_name: Option<&str>,
    expected_mode: Option<(u32, u32, u16)>,
) -> Option<(u16, Vec<DisplayInfo>)> {
    let mut settle = VirtualDisplaySettleTracker::new(VIRTUAL_DISPLAY_SETTLE_STREAK);
    for step in 0..VIRTUAL_DISPLAY_POLL_MAX_STEPS {
        if step > 0 {
            tokio::time::sleep(VIRTUAL_DISPLAY_POLL_STEP).await;
        }
        let latest = enumerate_displays_blocking(orchestrator).await;
        let found =
            SessionTopologySyncState::attachment_target(&latest, prev_names, expected_device_name);
        if settle.observe_with_expected_mode(found, expected_mode)
            && let Some(settled) = found
        {
            return Some((settled.id, latest));
        }
    }
    None
}

/// 在阻塞线程池中枚举当前全部物理与虚拟显示器。
///
/// 注入依赖在测试/无头场景与虚拟屏端口共享同一份可见设备快照；未注入时保持生产 DXGI/SCK 枚举不变。
pub(super) async fn enumerate_displays_blocking(
    orchestrator: &HostSessionOrchestrator,
) -> Vec<DisplayInfo> {
    let injected = orchestrator.display_enumerator();
    tokio::task::spawn_blocking(move || match injected {
        Some(enumerate) => enumerate(),
        None => CaptureFactory::enumerate_displays().unwrap_or_default(),
    })
    .await
    .unwrap_or_default()
}

/// 枚举结果须先通过代际和会话检查，等待清理与输入锁后再次核对，避免旧映射覆盖新会话。
pub(super) async fn apply_runner_and_broadcast_topology(
    ctx: &ControlRxContext,
    base_gen: u64,
    action: SystemControlKind,
    mut refreshed: Vec<DisplayInfo>,
    attachment: Option<(&VirtualDisplayHandle, u16)>,
) -> TopologyApply {
    if ctx.cancel_ctrl.is_cancelled() {
        return TopologyApply::rejected();
    }
    let mut descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
    // 与无头宿主对齐：仅显式虚拟屏/独占超级屏切换或还原物理屏在提交代际时原子推进重置代际，
    // 普通分辨率/缩放调整仍保留注入器设备名冲突隔离。
    let allow_topology_reset = matches!(
        action,
        SystemControlKind::VirtualDisplay
            | SystemControlKind::DetachVirtualDisplay
            | SystemControlKind::RestoreDisplays
    ) || (action == SystemControlKind::DisplayMode
        && attachment.is_some());
    let Some(mut generation) = ctx.orchestrator.try_commit_control_displays_with_reset(
        ctx.session_id,
        base_gen,
        descriptors.clone(),
        attachment,
        allow_topology_reset,
    ) else {
        return TopologyApply::rejected();
    };
    let switch_to_display = match action {
        SystemControlKind::DetachVirtualDisplay => {
            let Some(active) = ctx
                .orchestrator
                .control_switch_target(ctx.session_id, generation)
            else {
                return TopologyApply::visible(generation);
            };
            Some(active)
        }
        SystemControlKind::RestoreDisplays => refreshed
            .iter()
            .find(|display| display.is_primary)
            .or_else(|| refreshed.first())
            .map(|display| display.id),
        _ => attachment.map(|(_, target)| target),
    };
    let requested_active =
        switch_to_display.filter(|_| action != SystemControlKind::RestoreDisplays);
    let is_current = |generation, target| {
        !ctx.cancel_ctrl.is_cancelled()
            && ctx
                .orchestrator
                .control_target_current(ctx.session_id, generation, target)
    };
    let active_ids: HashSet<u16> = refreshed.iter().map(|display| display.id).collect();
    ctx.subordinate_runners
        .prune_removed_displays(&active_ids)
        .await;

    let mut capture_bound = switch_to_display.is_none();
    let mut negotiation_to_publish = None;
    let mut confirmed_active = requested_active;
    if let Some(display_id) = switch_to_display {
        if !active_ids.contains(&display_id) {
            return TopologyApply::visible(generation);
        }
        let Some(device_name) = attachment
            .and_then(|(handle, _)| handle.device_name())
            .map(str::to_owned)
            .or_else(|| {
                refreshed
                    .iter()
                    .find(|display| display.id == display_id)
                    .map(|display| display.name.clone())
            })
        else {
            return TopologyApply::visible(generation);
        };
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if !is_current(generation, requested_active) {
            return TopologyApply::visible(generation);
        }
        let actual_display_id = match ctx
            .subordinate_runners
            .confirm_primary_display_switch(display_id, ctx.capture_backend)
            .await
        {
            Ok(actual_display_id) => actual_display_id,
            Err(error) => {
                tracing::debug!(%error, "确认拓扑切屏失败，保留旧绑定");
                return TopologyApply::visible(generation);
            }
        };
        if actual_display_id != display_id {
            let latest = enumerate_displays_blocking(&ctx.orchestrator).await;
            let identity_count = latest
                .iter()
                .filter(|display| display.name.trim().eq_ignore_ascii_case(&device_name))
                .count();
            if identity_count != 1
                || !latest.iter().any(|display| {
                    display.id == actual_display_id
                        && display.name.trim().eq_ignore_ascii_case(&device_name)
                })
            {
                return TopologyApply::visible(generation);
            }
            let validated_handle = if let Some((expected_handle, _)) = attachment {
                let Some((attachment_generation, current_handle)) =
                    ctx.orchestrator.active_display_attachment(ctx.session_id)
                else {
                    return TopologyApply::visible(generation);
                };
                if attachment_generation != generation
                    || current_handle.slot != expected_handle.slot
                    || current_handle.token != expected_handle.token
                    || current_handle.mode != expected_handle.mode
                {
                    return TopologyApply::visible(generation);
                }
                Some(current_handle)
            } else {
                None
            };
            let latest_descriptors = SessionTopologySyncState::probe_descriptors(&latest);
            let latest_attachment = validated_handle
                .as_ref()
                .map(|handle| (handle, actual_display_id));
            let Some(next_generation) = ctx.orchestrator.try_commit_control_displays_with_reset(
                ctx.session_id,
                generation,
                latest_descriptors.clone(),
                latest_attachment,
                allow_topology_reset,
            ) else {
                return TopologyApply::visible(generation);
            };
            generation = next_generation;
            refreshed = latest;
            descriptors = latest_descriptors;
        }
        let expected_active_after_confirmation =
            (action != SystemControlKind::RestoreDisplays).then_some(actual_display_id);
        let Some(negotiation) = ctx.orchestrator.confirm_topology_display_switch(
            ctx.session_id,
            generation,
            expected_active_after_confirmation,
            display_id,
            actual_display_id,
            &device_name,
        ) else {
            tracing::debug!(
                requested_display_id = display_id,
                actual_display_id,
                generation,
                "采集 runner 返回的显示器编号与设备身份或拓扑代际不匹配"
            );
            return TopologyApply::visible(generation);
        };
        capture_bound = true;
        confirmed_active =
            (action != SystemControlKind::RestoreDisplays).then_some(actual_display_id);
        negotiation_to_publish = Some(negotiation);
    }

    // 注入器与对端只接受同一代际下已确认的采集目标；runner 已绑定时保留该屏等待后续送达重试。
    if !is_current(generation, confirmed_active) {
        return if capture_bound {
            TopologyApply::bound(generation, false)
        } else {
            TopologyApply::visible(generation)
        };
    }
    {
        let mut injector = ctx
            .injector_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !is_current(generation, confirmed_active) {
            return if capture_bound {
                TopologyApply::bound(generation, false)
            } else {
                TopologyApply::visible(generation)
            };
        }
        if allow_topology_reset {
            injector.reset_display_topology(refreshed);
        } else {
            injector.update_displays(refreshed);
        }
    }
    let message = ControlMessage::DisplayTopology(descriptors);
    let result = SessionTopologySyncState::publish_control(
        || is_current(generation, confirmed_active),
        || {
            let guard = ctx
                .runner_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !is_current(generation, confirmed_active) {
                return Err(AppError::Cancelled("等待切屏时拓扑已变化".into()));
            }
            if let Some(runner) = guard.as_ref() {
                runner.request_idr();
            }
            Ok(())
        },
        async move {
            if let Some(negotiation) = negotiation_to_publish {
                let message = ControlMessage::NegotiateStream(negotiation);
                ctx.webrtc_slot
                    .send_control_prefer_p2p(&ctx.peer_ctrl, &message)
                    .await?;
            }
            ctx.webrtc_slot
                .send_control_prefer_p2p(&ctx.peer_ctrl, &message)
                .await
        },
    )
    .await;
    if let Err(error) = &result {
        tracing::debug!(%error, "显示器切换或拓扑发送未完成");
    }
    if capture_bound {
        TopologyApply::bound(generation, result.is_ok())
    } else {
        TopologyApply {
            topology_visible: true,
            capture_bound: false,
            delivered: result.is_ok(),
            topology_generation: Some(generation),
        }
    }
}

/// 直接操作只在当前会话发送一次回执，取消或断线时不再发送成功消息。
pub(super) async fn switch_runner_and_broadcast_topology(
    ctx: &ControlRxContext,
    base_gen: u64,
    refreshed: Vec<DisplayInfo>,
    ack_kind: SystemControlKind,
) {
    let applied = apply_runner_and_broadcast_topology(ctx, base_gen, ack_kind, refreshed, None)
        .await
        .delivered;
    if !ctx.cancel_ctrl.is_cancelled() && ctx.orchestrator.is_session_active(ctx.session_id) {
        send_system_control_ack(
            &ctx.peer_ctrl,
            &ctx.webrtc_slot,
            ack_kind,
            applied,
            (!applied).then(|| "显示器状态已变化，请刷新后重试".to_owned()),
        )
        .await;
    }
}

#[cfg(test)]
#[path = "../tests/units/host_control_topology.rs"]
mod tests;
