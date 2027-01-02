//! 桌面内嵌被控端运行期显示恢复拓扑转换、待投递同步与协商发布辅助（拆离自 `host_pumps_recovery.rs`）。
//!
//! @author kongweiguang

use super::*;
use nndesk_core::ports::media::DisplayInfo;
use nndesk_proto::DisplayDescriptor;

/// 将协议层 `DisplayDescriptor` 还原为注入器所需的 `DisplayInfo` 快照，供多会话同步输入边界。
pub(in crate::embedded_host::host_pumps::subordinate::aux) fn descriptors_to_display_infos(
    descriptors: &[DisplayDescriptor],
) -> Vec<DisplayInfo> {
    descriptors
        .iter()
        .map(|d| DisplayInfo {
            id: d.id,
            name: d.name.clone(),
            model_name: d.model_name.clone(),
            width: d.width,
            height: d.height,
            refresh_hz: d.refresh_hz,
            x: d.x,
            y: d.y,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual,
            scale_percent: d.scale_percent,
            dpi_scale_percent: d.dpi_scale_percent,
        })
        .collect()
}

/// 同一目标连续下发切屏命令的上限；达到上限后仍以实际采集 ID 为准，不再刷无效重试。
pub(in crate::embedded_host::host_pumps::subordinate::aux) const MAX_DISPLAY_SWITCH_RETRIES: u8 = 8;

/// 切屏待办的单步决策，将“已确认”“可重发”和“停止无效重试”显式分开。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::embedded_host::host_pumps::subordinate::aux) enum DisplaySwitchAction {
    Send,
    Confirmed,
    Exhausted,
}

/// 优先确认实际采集 ID；只有尚未达到目标且重试未耗尽时才允许继续下发命令。
pub(in crate::embedded_host::host_pumps::subordinate::aux) const fn display_switch_action(
    active_display_id: u16,
    target_display_id: u16,
    retries: u8,
) -> DisplaySwitchAction {
    if active_display_id == target_display_id {
        DisplaySwitchAction::Confirmed
    } else if retries >= MAX_DISPLAY_SWITCH_RETRIES {
        DisplaySwitchAction::Exhausted
    } else {
        DisplaySwitchAction::Send
    }
}

/// 收敛切屏决策：确认只清待办而不补满预算，真实帧纠偏可继续使用剩余额度；耗尽状态保持锁存。
pub(in crate::embedded_host::host_pumps::subordinate::aux) fn settle_display_switch(
    action: DisplaySwitchAction,
    pending_display_switch: &mut Option<u16>,
    _display_switch_retries: &mut u8,
) {
    if action != DisplaySwitchAction::Send {
        *pending_display_switch = None;
    }
}

/// 将 pending 切屏状态绑定到当前 runner 实例；新实例获得独立重试预算，同实例耗尽不会被重置。
/// runner 缺失时只清除待办，保留实例身份和耗尽锁存，避免同一实例短暂离开后重新获得预算。
pub(in crate::embedded_host::host_pumps::subordinate::aux) fn sync_runner_switch_state(
    last_runner_instance_id: &mut Option<u64>,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
    current_runner: Option<(u64, u16)>,
    desired_display_id: Option<u16>,
) {
    match current_runner {
        Some((instance_id, active_display_id)) if *last_runner_instance_id != Some(instance_id) => {
            *last_runner_instance_id = Some(instance_id);
            *display_switch_retries = 0;
            *pending_display_switch =
                desired_display_id.filter(|target| *target != active_display_id);
        }
        Some((_, active_display_id)) => {
            if *display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                && let Some(target) = desired_display_id
                && (active_display_id != target || pending_display_switch.is_some())
            {
                *pending_display_switch = Some(target);
            }
        }
        None => {
            *pending_display_switch = None;
        }
    }
}

/// 读取权威主屏 ID：有 runner 时只信采集线程确认值；fallback 惰性求值，仅无 runner 时读取编排器。
pub(in crate::embedded_host::host_pumps::subordinate::aux) fn effective_primary_display_id(
    runner: &Mutex<Option<HostMediaRunner>>,
    fallback: impl FnOnce() -> Option<u16>,
) -> u16 {
    runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or_else(
            || fallback().unwrap_or(0),
            HostMediaRunner::active_display_id,
        )
}

/// 运行期按设备名透明恢复产生合法重编号后，在 ABR 发纠偏切屏前完成拓扑、注入器、编排器、光标路由与观看端协商对账的参数包。
pub(crate) struct RuntimeDisplayRecoveryReconcileArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a HostSessionOrchestrator,
    pub(crate) session_id: SessionId,
    pub(crate) media_runner: &'a Mutex<Option<HostMediaRunner>>,
    pub(crate) streams: &'a crate::host_pumps::subordinate::SubordinateDisplayMap,
    pub(crate) webrtc_slot: &'a WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<IrohPeerTransport>,
    pub(crate) sync_state: &'a mut SessionTopologySyncState,
    pub(crate) injector: &'a Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) allow_live_enumerate: bool,
    pub(crate) cancel: &'a CancellationToken,
    pub(crate) pending_recovery_negotiation: &'a mut Option<PendingRecoveryNegotiation>,
}

/// 校验显示拓扑中是否已包含与恢复事件设备名及新显示 ID 同时匹配的条目。
pub(in crate::embedded_host::host_pumps::subordinate::aux) fn topology_matches_recovered_device(
    displays: &[DisplayDescriptor],
    recovered_display_id: u16,
    device_name: &str,
) -> bool {
    let expected = device_name.trim();
    if expected.is_empty() {
        return false;
    }
    displays
        .iter()
        .any(|d| d.id == recovered_display_id && d.name.trim().eq_ignore_ascii_case(expected))
}

/// 在短锁内按匹配代次清空待对账恢复事件，防止误删并发新到达的下一代恢复事件；
/// 返回 `true` 表示确实消费了 `expected_generation`。
pub(in crate::embedded_host::host_pumps::subordinate::aux) fn clear_recovery_event_if_generation(
    media_runner: &Mutex<Option<HostMediaRunner>>,
    expected_generation: u64,
) -> bool {
    let guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
    guard.as_ref().is_some_and(|runner| {
        runner.clear_runtime_display_recovery_if_generation(expected_generation)
    })
}

/// 在异步枚举、拓扑发送或副屏退订返回后复核运行器仍持有同一恢复代次与恢复目标 ID，
/// 避免迟到的旧协程误确认或误清后来推进的新恢复代次。
pub(in crate::embedded_host::host_pumps::subordinate::aux) fn runner_matches_recovery_event(
    media_runner: &Mutex<Option<HostMediaRunner>>,
    event: &nndesk_media::pipeline::RuntimeDisplayRecoveryEvent,
) -> bool {
    let guard = media_runner.lock().unwrap_or_else(|p| p.into_inner());
    let Some(runner) = guard.as_ref() else {
        return false;
    };
    let (live_event, live_gen, live_active_id) = runner.snapshot_runtime_display_recovery();
    runner.instance_id() == event.runner_instance_id
        && live_gen == event.recovery_generation
        && live_active_id == event.recovered_display_id
        && live_event
            .as_ref()
            .is_some_and(|e| e.recovery_generation == event.recovery_generation)
}

/// 在锁内向输入注入器与对端投递待决的运行期显示恢复拓扑变更；返回 `false` 表示需保留事件下拍重试。
pub(in crate::embedded_host::host_pumps::subordinate::aux) async fn deliver_pending_recovery_topology(
    args: &mut RuntimeDisplayRecoveryReconcileArgs<'_>,
    event: &nndesk_media::RuntimeDisplayRecoveryEvent,
    validated_topology_gen: u64,
) -> bool {
    if let Some(pending) = args
        .sync_state
        .pending_delivery(args.orchestrator, args.session_id)
    {
        let cur_gen = pending.generation;
        if cur_gen != validated_topology_gen {
            tracing::warn!(
                session_id = %args.session_id,
                pending_generation = cur_gen,
                validated_topology_gen,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "桌面被控端运行期显示恢复待投递拓扑代际与已校验代际不一致，保留事件等待下一拍重试"
            );
            return false;
        }
        let pending_displays = pending.displays;
        if pending.sync_injector {
            let mut applied_injector = false;
            {
                let mut injector = args.injector.lock().unwrap_or_else(|p| p.into_inner());
                if !args.cancel.is_cancelled()
                    && args
                        .orchestrator
                        .session_has_topology(args.session_id, cur_gen)
                {
                    let infos = descriptors_to_display_infos(&pending_displays);
                    if pending.reset_injector_topology {
                        injector.reset_display_topology(infos);
                    } else {
                        injector.update_displays(infos);
                    }
                    applied_injector = true;
                }
            }
            if !applied_injector {
                tracing::warn!(
                    session_id = %args.session_id,
                    generation = cur_gen,
                    recovered_display_id = event.recovered_display_id,
                    device_name = %event.device_name,
                    recovery_generation = event.recovery_generation,
                    "桌面被控端运行期显示恢复同步输入注入器拓扑未完成，保留事件等待下一拍重试"
                );
                return false;
            }
            if !args.cancel.is_cancelled()
                && args
                    .orchestrator
                    .session_has_topology(args.session_id, cur_gen)
            {
                args.sync_state.mark_injector_synced(cur_gen);
            }
        }
        if !args.cancel.is_cancelled()
            && args
                .orchestrator
                .session_has_topology(args.session_id, cur_gen)
        {
            let topo_msg = ControlMessage::DisplayTopology(pending_displays);
            match args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &topo_msg)
                .await
            {
                Ok(()) => args.sync_state.mark_delivered(cur_gen),
                Err(err) => tracing::warn!(
                    session_id = %args.session_id,
                    generation = cur_gen,
                    error = %err,
                    "桌面被控端发送运行期显示恢复刷新拓扑失败，交由后续 ABR tick 重试"
                ),
            }
        }
    }
    true
}

/// 发布运行期显示恢复后的 `NegotiateStream`，发送失败或拓扑暂不匹配时登记待重试状态。
pub(in crate::embedded_host::host_pumps::subordinate::aux) async fn publish_runtime_recovery_negotiation(
    args: &mut RuntimeDisplayRecoveryReconcileArgs<'_>,
    event: &nndesk_media::RuntimeDisplayRecoveryEvent,
    expected_explicit_rev: u64,
    validated_topology_gen: u64,
    cursor_reconciled: bool,
) {
    match args.orchestrator.validated_runtime_recovery_negotiation(
        args.session_id,
        event.recovered_display_id,
        &event.device_name,
        expected_explicit_rev,
        validated_topology_gen,
    ) {
        nndesk_core::RuntimeRecoveryNegotiationOutcome::Ready {
            topology_generation,
            negotiation,
        } => {
            let msg = ControlMessage::NegotiateStream(negotiation);
            match args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &msg)
                .await
            {
                Ok(()) => {
                    *args.pending_recovery_negotiation = None;
                    tracing::warn!(
                        session_id = %args.session_id,
                        previous_display_id = event.previous_display_id,
                        recovered_display_id = event.recovered_display_id,
                        device_name = %event.device_name,
                        recovery_generation = event.recovery_generation,
                        cursor_reconciled,
                        "桌面被控端运行期按设备名透明恢复产生合法重编号，已对账拓扑、编排器、光标路由与观看端协商，避免误切回旧数字 ID"
                    );
                }
                Err(err) => {
                    *args.pending_recovery_negotiation = Some(PendingRecoveryNegotiation {
                        runner_instance_id: event.runner_instance_id,
                        recovery_generation: event.recovery_generation,
                        display_id: event.recovered_display_id,
                        device_name: event.device_name.clone(),
                        validated_topology_gen: topology_generation,
                        explicit_selection_revision: expected_explicit_rev,
                    });
                    tracing::warn!(
                        session_id = %args.session_id,
                        previous_display_id = event.previous_display_id,
                        recovered_display_id = event.recovered_display_id,
                        device_name = %event.device_name,
                        recovery_generation = event.recovery_generation,
                        cursor_reconciled,
                        error = %err,
                        "桌面被控端运行期显示恢复发送 NegotiateStream 失败，已登记待重试协商"
                    );
                }
            }
        }
        nndesk_core::RuntimeRecoveryNegotiationOutcome::DeferTopologyMismatch => {
            *args.pending_recovery_negotiation = Some(PendingRecoveryNegotiation {
                runner_instance_id: event.runner_instance_id,
                recovery_generation: event.recovery_generation,
                display_id: event.recovered_display_id,
                device_name: event.device_name.clone(),
                validated_topology_gen,
                explicit_selection_revision: expected_explicit_rev,
            });
            tracing::warn!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                cursor_reconciled,
                "桌面被控端运行期显示恢复发布协商前拓扑身份不再匹配，暂缓发送并保留待重试状态"
            );
        }
        nndesk_core::RuntimeRecoveryNegotiationOutcome::Superseded => {
            *args.pending_recovery_negotiation = None;
        }
    }
}
