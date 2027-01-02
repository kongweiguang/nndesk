//! 桌面内嵌被控端运行期显示恢复重编号对账与拓扑同步（拆离自 `host_pumps_aux.rs`）。
//!
//! @author kongweiguang

#[path = "host_pumps_recovery_helpers.rs"]
mod helpers;
pub(crate) use helpers::RuntimeDisplayRecoveryReconcileArgs;
pub(super) use helpers::{
    DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, clear_recovery_event_if_generation,
    deliver_pending_recovery_topology, descriptors_to_display_infos, display_switch_action,
    effective_primary_display_id, publish_runtime_recovery_negotiation,
    runner_matches_recovery_event, settle_display_switch, sync_runner_switch_state,
    topology_matches_recovered_device,
};

use super::*;

/// 在 `sync_runner_switch_state` 之前消费待对账的运行期按设备名恢复重编号事件，
/// 并在发送失败时于后续 ABR tick 自动重试 `NegotiateStream`。
///
/// 设计约束：
/// - 快速路径仅短锁 peek，无事件且无待重试协商时不争用 `runner_op_lock`；
/// - 持锁后以 `snapshot_runtime_display_recovery` 单锁一致读取 `(event, recovery_generation, active_display_id)`：
///   先判定实例一致性，再在 `live_active_display_id != event.recovered_display_id` 时用
///   `accepts_previous_display_id` 区分发布进行中（保留）与过期（清理），以兼容 `0 → 1 → 0` 回弹；
/// - 必须在 `confirm_runtime_display_recovery` 前刷新、校验并记录匹配设备身份的最新拓扑代际、
///   同步注入器并完成同槽位副屏退订；
/// - 任何 `.await` 返回后必须复核 `runner_matches_recovery_event`，并只在最后一次 `.await` 之后
///   以 `confirm_runtime_display_recovery` 与 `clear_recovery_event_if_generation` 无 await 原子收口，
///   才允许更新光标路由与发送 `NegotiateStream`；
/// - 不持有任何 `std::sync::MutexGuard` 跨越 `.await`。
pub(crate) async fn run_locked_runtime_display_recovery_reconcile(
    mut args: RuntimeDisplayRecoveryReconcileArgs<'_>,
    last_active_display: &mut Option<u16>,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
) -> bool {
    let has_event = args
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(HostMediaRunner::peek_runtime_display_recovery)
        .is_some();
    if !has_event && args.pending_recovery_negotiation.is_none() {
        return false;
    }
    let _runner_guard = args.runner_op_lock.lock().await;
    let (event, runner_info) = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(runner) => {
                let (event, live_recovery_gen, live_active_display_id) =
                    runner.snapshot_runtime_display_recovery();
                let runner_info = (
                    runner.instance_id(),
                    live_active_display_id,
                    runner.capture_backend_label().unwrap_or(""),
                    live_recovery_gen,
                );
                (event, Some(runner_info))
            }
            None => (None, None),
        }
    };
    let Some(event) = event else {
        if let Some(mut pending) = args.pending_recovery_negotiation.clone() {
            let Some((live_instance_id, live_active_display_id, _, live_gen)) = runner_info else {
                *args.pending_recovery_negotiation = None;
                return false;
            };
            if (live_instance_id, live_gen, live_active_display_id)
                != (
                    pending.runner_instance_id,
                    pending.recovery_generation,
                    pending.display_id,
                )
            {
                *args.pending_recovery_negotiation = None;
                return false;
            }
            match args.orchestrator.validated_runtime_recovery_negotiation(
                args.session_id,
                pending.display_id,
                &pending.device_name,
                pending.explicit_selection_revision,
                pending.validated_topology_gen,
            ) {
                nndesk_session_core::RuntimeRecoveryNegotiationOutcome::Ready {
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
                        }
                        Err(err) => {
                            pending.validated_topology_gen = topology_generation;
                            *args.pending_recovery_negotiation = Some(pending.clone());
                            tracing::warn!(
                                session_id = %args.session_id,
                                runner_instance_id = pending.runner_instance_id,
                                display_id = pending.display_id,
                                device_name = %pending.device_name,
                                recovery_generation = pending.recovery_generation,
                                topology_generation,
                                error = %err,
                                "桌面被控端重试发送运行期显示恢复协商失败，保留待重试状态"
                            );
                        }
                    }
                }
                nndesk_session_core::RuntimeRecoveryNegotiationOutcome::DeferTopologyMismatch => {
                    tracing::warn!(
                        session_id = %args.session_id,
                        runner_instance_id = pending.runner_instance_id,
                        display_id = pending.display_id,
                        device_name = %pending.device_name,
                        recovery_generation = pending.recovery_generation,
                        "桌面被控端待重试恢复协商的目标显示 ID 当前绑定了其他设备身份，暂缓发送并保留待重试状态"
                    );
                }
                nndesk_session_core::RuntimeRecoveryNegotiationOutcome::Superseded => {
                    *args.pending_recovery_negotiation = None;
                }
            }
        }
        return false;
    };
    let Some((runner_instance_id, live_active_display_id, backend_label, _live_recovery_gen)) =
        runner_info
    else {
        return false;
    };
    if runner_instance_id != event.runner_instance_id {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            event_instance_id = event.runner_instance_id,
            live_instance_id = runner_instance_id,
            event_recovered_id = event.recovered_display_id,
            live_active_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            "桌面被控端跳过过期的运行期显示恢复重编号事件（运行器实例已切换）"
        );
        return false;
    }
    if live_active_display_id != event.recovered_display_id {
        if event.accepts_previous_display_id(live_active_display_id) {
            debug!(
                session_id = %args.session_id,
                runner_instance_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?event.prior_display_ids,
                live_active_display_id,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "桌面被控端运行期显示恢复事件发布进行中（活跃显示 ID 仍处于前驱集合），保留事件等待下一拍对账"
            );
            return false;
        }
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            event_instance_id = event.runner_instance_id,
            live_instance_id = runner_instance_id,
            event_recovered_id = event.recovered_display_id,
            live_active_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            "桌面被控端跳过过期的运行期显示恢复重编号事件"
        );
        return false;
    }
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        return false;
    };
    if baseline.has_pending_explicit_selection {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            previous_display_id = event.previous_display_id,
            prior_display_ids = ?event.prior_display_ids,
            recovered_display_id = event.recovered_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            explicit_selection_revision = baseline.explicit_selection_revision,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "桌面被控端运行期显示恢复重编号事件已被更新显式切屏取代，保留当前目标"
        );
        return false;
    }
    let exhausted_fallback_target = pending_display_switch.filter(|&id| {
        *display_switch_retries >= MAX_DISPLAY_SWITCH_RETRIES && id == baseline.active_display_id
    });
    if !event.accepts_previous_display_id(baseline.active_display_id)
        && exhausted_fallback_target.is_none()
    {
        clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
        debug!(
            session_id = %args.session_id,
            previous_display_id = event.previous_display_id,
            prior_display_ids = ?event.prior_display_ids,
            recovered_display_id = event.recovered_display_id,
            device_name = %event.device_name,
            recovery_generation = event.recovery_generation,
            explicit_selection_revision = baseline.explicit_selection_revision,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "桌面被控端运行期显示恢复重编号事件已被更新显式切屏取代，保留当前目标"
        );
        return false;
    }
    let mut expected_prior_ids = event.prior_display_ids.clone();
    if let Some(exhausted_id) = exhausted_fallback_target
        && !expected_prior_ids.contains(&exhausted_id)
    {
        expected_prior_ids.push(exhausted_id);
    }
    let expected_explicit_rev = baseline.explicit_selection_revision;
    if args.cancel.is_cancelled() {
        return false;
    }
    // 在 confirm_runtime_display_recovery 之前刷新、校验并记录匹配设备身份的拓扑代际，
    // 确保重新计算出的 NegotiateStream、注入器映射与原子提交引用同一拓扑快照。
    let has_enumerator =
        args.orchestrator.display_enumerator().is_some() || args.allow_live_enumerate;
    let validated_topology_gen: u64;
    if has_enumerator {
        let (base_gen, _) = args.orchestrator.displays_with_generation();
        let refreshed = if let Some(enumerate) = args.orchestrator.display_enumerator() {
            tokio::task::spawn_blocking(move || enumerate())
                .await
                .unwrap_or_default()
        } else {
            tokio::task::spawn_blocking(|| CaptureFactory::enumerate_displays().unwrap_or_default())
                .await
                .unwrap_or_default()
        };
        if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, &event) {
            return false;
        }
        let descriptors = SessionTopologySyncState::probe_descriptors(&refreshed);
        if descriptors.is_empty()
            || !topology_matches_recovered_device(
                &descriptors,
                event.recovered_display_id,
                &event.device_name,
            )
        {
            let (latest_gen, latest_cached) = args.orchestrator.displays_with_generation();
            if !topology_matches_recovered_device(
                &latest_cached,
                event.recovered_display_id,
                &event.device_name,
            ) {
                tracing::warn!(
                    session_id = %args.session_id,
                    recovered_display_id = event.recovered_display_id,
                    device_name = %event.device_name,
                    recovery_generation = event.recovery_generation,
                    "桌面被控端运行期显示恢复尚未获得匹配的刷新拓扑，保留事件等待下一拍重试"
                );
                return false;
            }
            validated_topology_gen = latest_gen;
        } else if let Some(committed_gen) =
            args.sync_state
                .commit_probe(args.orchestrator, args.session_id, base_gen, descriptors)
        {
            validated_topology_gen = committed_gen;
        } else {
            let (latest_gen, latest_cached) = args.orchestrator.displays_with_generation();
            if !topology_matches_recovered_device(
                &latest_cached,
                event.recovered_display_id,
                &event.device_name,
            ) {
                tracing::warn!(
                    session_id = %args.session_id,
                    recovered_display_id = event.recovered_display_id,
                    device_name = %event.device_name,
                    recovery_generation = event.recovery_generation,
                    "桌面被控端运行期显示恢复提交拓扑发生代次冲突且最新缓存仍不匹配，保留事件等待下一拍重试"
                );
                return false;
            }
            validated_topology_gen = latest_gen;
        }
        if !deliver_pending_recovery_topology(&mut args, &event, validated_topology_gen).await {
            return false;
        }
    } else {
        let (cached_gen, cached_displays) = args.orchestrator.displays_with_generation();
        if !topology_matches_recovered_device(
            &cached_displays,
            event.recovered_display_id,
            &event.device_name,
        ) {
            tracing::warn!(
                session_id = %args.session_id,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "桌面被控端无枚举器模式下缓存拓扑缺少与恢复事件匹配的 (id, device_name)，保留事件等待拓扑更新"
            );
            return false;
        }
        validated_topology_gen = cached_gen;
    }
    // 副屏退订包含异步关闭窗口，必须在最终原子确认前完成，避免确认后拓扑/显式切屏变化导致状态污染。
    if args
        .streams
        .contains_subordinate(event.recovered_display_id)
    {
        if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, &event) {
            return false;
        }
        let Some(pre_teardown_baseline) =
            args.orchestrator.runtime_recovery_baseline(args.session_id)
        else {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            return false;
        };
        if pre_teardown_baseline.has_pending_explicit_selection
            || pre_teardown_baseline.explicit_selection_revision != expected_explicit_rev
            || !expected_prior_ids.contains(&pre_teardown_baseline.active_display_id)
        {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            debug!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?expected_prior_ids,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                explicit_selection_revision = pre_teardown_baseline.explicit_selection_revision,
                expected_explicit_rev,
                has_pending_explicit_selection = pre_teardown_baseline.has_pending_explicit_selection,
                "桌面被控端运行期显示恢复在退订副屏前已被更新显式切屏取代，跳过退订"
            );
            return false;
        }
        if !args
            .orchestrator
            .session_has_topology(args.session_id, validated_topology_gen)
        {
            tracing::warn!(
                session_id = %args.session_id,
                validated_topology_gen,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "桌面被控端运行期显示恢复在退订副屏前拓扑已变更，保留事件等待下一拍重试"
            );
            return false;
        }
        args.streams
            .unsubscribe_display(event.recovered_display_id)
            .await;
    }
    if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, &event) {
        return false;
    }
    let _current_neg = match args.orchestrator.confirm_runtime_display_recovery(
        args.session_id,
        &expected_prior_ids,
        expected_explicit_rev,
        event.recovered_display_id,
        &event.device_name,
        validated_topology_gen,
    ) {
        nndesk_session_core::RuntimeDisplayRecoveryConfirmOutcome::Confirmed(neg) => neg,
        nndesk_session_core::RuntimeDisplayRecoveryConfirmOutcome::Superseded => {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            debug!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?expected_prior_ids,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                expected_explicit_rev,
                "桌面被控端运行期显示恢复在提交前已被更新显式切屏取代，保留当前目标"
            );
            return false;
        }
        nndesk_session_core::RuntimeDisplayRecoveryConfirmOutcome::StaleTopology => {
            tracing::warn!(
                session_id = %args.session_id,
                validated_topology_gen,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "桌面被控端运行期显示恢复提交前拓扑代际或设备身份已变更，保留事件等待下一拍重试"
            );
            return false;
        }
    };
    *last_active_display = Some(event.recovered_display_id);
    if pending_display_switch
        .is_some_and(|id| id == event.recovered_display_id || expected_prior_ids.contains(&id))
    {
        *pending_display_switch = None;
        // 仅在未耗尽且非延后耗尽兜底时复位重试计数，严格保持“同运行器实例耗尽锁存”不变量。
        if exhausted_fallback_target.is_none()
            && *display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
        {
            *display_switch_retries = 0;
        }
    }
    if !clear_recovery_event_if_generation(args.media_runner, event.recovery_generation) {
        return false;
    }
    let cursor_reconciled = args
        .streams
        .reconcile_primary_display_after_runtime_recovery(
            event.recovered_display_id,
            event.runner_instance_id,
            backend_label,
        );
    publish_runtime_recovery_negotiation(
        &mut args,
        &event,
        expected_explicit_rev,
        validated_topology_gen,
        cursor_reconciled,
    )
    .await;
    true
}
