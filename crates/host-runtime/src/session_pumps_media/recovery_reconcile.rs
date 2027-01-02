//! 无头被控端运行期按设备名透明恢复重编号对账主入口（`session_pumps_media` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::{
    HostSessionOrchestrator, SessionTopologySyncState, ports::media::InputInjector,
};
use nndesk_domain::SessionId;
use nndesk_media::HostMediaRunner;
use nndesk_transport::IrohPeerTransport;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{
    abr_types::MAX_DISPLAY_SWITCH_RETRIES,
    recovery_topology::{
        publish_recovery_negotiation, refresh_and_sync_recovery_topology,
        retry_pending_recovery_negotiation,
    },
};
use crate::session_pumps::subordinate::SubordinateDisplayMap;

/// 待重试的运行期显示恢复协商状态：绑定运行器实例、恢复代次、设备身份、拓扑代际与显式切屏修订号，
/// 防止发送失败后拓扑将同一数字 ID 改绑他屏时误发错误几何参数。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingRecoveryNegotiation {
    pub(crate) runner_instance_id: u64,
    pub(crate) recovery_generation: u64,
    pub(crate) display_id: u16,
    pub(crate) device_name: String,
    pub(crate) validated_topology_gen: u64,
    pub(crate) explicit_selection_revision: u64,
}

/// 运行期按设备名透明恢复产生合法重编号后，在 ABR 发纠偏切屏前完成拓扑、注入器、编排器、光标路由与观看端协商对账的参数包。
pub(crate) struct RuntimeDisplayRecoveryReconcileArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a HostSessionOrchestrator,
    pub(crate) session_id: SessionId,
    pub(crate) media_runner: &'a Mutex<Option<HostMediaRunner>>,
    pub(crate) streams: &'a SubordinateDisplayMap,
    pub(crate) webrtc_slot: &'a crate::host_ext_handlers::WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<IrohPeerTransport>,
    pub(crate) sync_state: &'a mut SessionTopologySyncState,
    pub(crate) injector: &'a Arc<Mutex<Box<dyn InputInjector>>>,
    pub(crate) allow_live_enumerate: bool,
    pub(crate) cancel: &'a CancellationToken,
    pub(crate) pending_recovery_negotiation: &'a mut Option<PendingRecoveryNegotiation>,
}

/// 在短锁内按匹配代次清空待对账恢复事件，防止误删并发新到达的下一代恢复事件；
/// 返回 `true` 表示确实消费了 `expected_generation`。
fn clear_recovery_event_if_generation(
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
pub(super) fn runner_matches_recovery_event(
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
        retry_pending_recovery_negotiation(&mut args, runner_info).await;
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
            "无头被控端跳过过期的运行期显示恢复重编号事件（运行器实例已切换）"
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
                "无头被控端运行期显示恢复事件发布进行中（活跃显示 ID 仍处于前驱集合），保留事件等待下一拍对账"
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
            "无头被控端跳过过期的运行期显示恢复重编号事件"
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
            "无头被控端运行期显示恢复重编号事件已被更新显式切屏取代，保留当前目标"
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
            "无头被控端运行期显示恢复重编号事件已被更新显式切屏取代，保留当前目标"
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
    let Some(validated_topology_gen) = refresh_and_sync_recovery_topology(&mut args, &event).await
    else {
        return false;
    };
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
                "无头被控端运行期显示恢复在退订副屏前已被更新显式切屏取代，跳过退订"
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
                "无头被控端运行期显示恢复在退订副屏前拓扑已变更，保留事件等待下一拍重试"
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
        nndesk_application::RuntimeDisplayRecoveryConfirmOutcome::Confirmed(neg) => neg,
        nndesk_application::RuntimeDisplayRecoveryConfirmOutcome::Superseded => {
            clear_recovery_event_if_generation(args.media_runner, event.recovery_generation);
            debug!(
                session_id = %args.session_id,
                previous_display_id = event.previous_display_id,
                prior_display_ids = ?expected_prior_ids,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                expected_explicit_rev,
                "无头被控端运行期显示恢复在提交前已被更新显式切屏取代，保留当前目标"
            );
            return false;
        }
        nndesk_application::RuntimeDisplayRecoveryConfirmOutcome::StaleTopology => {
            tracing::warn!(
                session_id = %args.session_id,
                validated_topology_gen,
                recovered_display_id = event.recovered_display_id,
                device_name = %event.device_name,
                recovery_generation = event.recovery_generation,
                "无头被控端运行期显示恢复提交前拓扑代际或设备身份已变更，保留事件等待下一拍重试"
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
    publish_recovery_negotiation(
        &mut args,
        &event,
        expected_explicit_rev,
        validated_topology_gen,
        cursor_reconciled,
    )
    .await;
    true
}
