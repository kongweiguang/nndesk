//! 无头被控端运行期显示恢复重编号后的拓扑校验、同步与协商重发辅助（`session_pumps_media` 子模块）。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{ControlMessage, SessionTopologySyncState};
use nndesk_media::CaptureFactory;
use nndesk_protocol::DisplayDescriptor;

use super::{
    abr_types::descriptors_to_display_infos,
    recovery_reconcile::{
        PendingRecoveryNegotiation, RuntimeDisplayRecoveryReconcileArgs,
        runner_matches_recovery_event,
    },
};

/// 校验显示拓扑中是否已包含与恢复事件设备名及新显示 ID 同时匹配的条目。
pub(super) fn topology_matches_recovered_device(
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

/// 当运行器暂无新恢复事件时，重试之前因发送失败或身份暂不匹配而保留的恢复协商消息。
pub(super) async fn retry_pending_recovery_negotiation(
    args: &mut RuntimeDisplayRecoveryReconcileArgs<'_>,
    runner_info: Option<(u64, u16, &'static str, u64)>,
) {
    let Some(mut pending) = args.pending_recovery_negotiation.clone() else {
        return;
    };
    let Some((live_instance_id, live_active_display_id, _, live_gen)) = runner_info else {
        *args.pending_recovery_negotiation = None;
        return;
    };
    if (live_instance_id, live_gen, live_active_display_id)
        != (
            pending.runner_instance_id,
            pending.recovery_generation,
            pending.display_id,
        )
    {
        *args.pending_recovery_negotiation = None;
        return;
    }
    match args.orchestrator.validated_runtime_recovery_negotiation(
        args.session_id,
        pending.display_id,
        &pending.device_name,
        pending.explicit_selection_revision,
        pending.validated_topology_gen,
    ) {
        nndesk_application::RuntimeRecoveryNegotiationOutcome::Ready {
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
                        "无头被控端重试发送运行期显示恢复协商失败，保留待重试状态"
                    );
                }
            }
        }
        nndesk_application::RuntimeRecoveryNegotiationOutcome::DeferTopologyMismatch => {
            tracing::warn!(
                session_id = %args.session_id,
                runner_instance_id = pending.runner_instance_id,
                display_id = pending.display_id,
                device_name = %pending.device_name,
                recovery_generation = pending.recovery_generation,
                "无头被控端待重试恢复协商的目标显示 ID 当前绑定了其他设备身份，暂缓发送并保留待重试状态"
            );
        }
        nndesk_application::RuntimeRecoveryNegotiationOutcome::Superseded => {
            *args.pending_recovery_negotiation = None;
        }
    }
}

/// 在 `confirm_runtime_display_recovery` 之前刷新、校验并同步匹配恢复设备身份的最新拓扑代际。
pub(super) async fn refresh_and_sync_recovery_topology(
    args: &mut RuntimeDisplayRecoveryReconcileArgs<'_>,
    event: &nndesk_media::pipeline::RuntimeDisplayRecoveryEvent,
) -> Option<u64> {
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
        if args.cancel.is_cancelled() || !runner_matches_recovery_event(args.media_runner, event) {
            return None;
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
                    "无头被控端运行期显示恢复尚未获得匹配的刷新拓扑，保留事件等待下一拍重试"
                );
                return None;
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
                    "无头被控端运行期显示恢复提交拓扑发生代次冲突且最新缓存仍不匹配，保留事件等待下一拍重试"
                );
                return None;
            }
            validated_topology_gen = latest_gen;
        }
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
                    "无头被控端运行期显示恢复待投递拓扑代际与已校验代际不一致，保留事件等待下一拍重试"
                );
                return None;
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
                        "无头被控端运行期显示恢复同步输入注入器拓扑未完成，保留事件等待下一拍重试"
                    );
                    return None;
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
                        "无头被控端发送运行期显示恢复刷新拓扑失败，交由后续 ABR tick 重试"
                    ),
                }
            }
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
                "无头被控端无枚举器模式下缓存拓扑缺少与恢复事件匹配的 (id, device_name)，保留事件等待拓扑更新"
            );
            return None;
        }
        validated_topology_gen = cached_gen;
    }
    Some(validated_topology_gen)
}

/// 在运行期恢复原子提交后向观看端发布 `NegotiateStream`，失败或身份暂不匹配时登记待重试状态。
pub(super) async fn publish_recovery_negotiation(
    args: &mut RuntimeDisplayRecoveryReconcileArgs<'_>,
    event: &nndesk_media::pipeline::RuntimeDisplayRecoveryEvent,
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
        nndesk_application::RuntimeRecoveryNegotiationOutcome::Ready {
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
                        "无头被控端运行期按设备名透明恢复产生合法重编号，已对账拓扑、编排器、光标路由与观看端协商，避免误切回旧数字 ID"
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
                        "无头被控端运行期显示恢复发送 NegotiateStream 失败，已登记待重试协商"
                    );
                }
            }
        }
        nndesk_application::RuntimeRecoveryNegotiationOutcome::DeferTopologyMismatch => {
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
                "无头被控端运行期显示恢复发布协商前拓扑身份不再匹配，暂缓发送并保留待重试状态"
            );
        }
        nndesk_application::RuntimeRecoveryNegotiationOutcome::Superseded => {
            *args.pending_recovery_negotiation = None;
        }
    }
}
