//! 无头被控端 ABR 切屏确认、`Confirmed`/`Exhausted` 终态结算（`session_pumps_media` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::{ControlMessage, HostSessionOrchestrator};
use nndesk_domain::SessionId;
use nndesk_media::HostMediaRunner;
use nndesk_transport::IrohPeerTransport;
use tracing::debug;

use super::abr_types::{DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, settle_display_switch};
use crate::session_pumps::subordinate::SubordinateDisplayMap;

/// ABR `switch_to_confirm` 锁定执行依赖包，供主循环与回归测试复用同一套生产锁序。
pub(crate) struct AbrSwitchConfirmArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a HostSessionOrchestrator,
    pub(crate) session_id: SessionId,
    pub(crate) media_runner: &'a Mutex<Option<HostMediaRunner>>,
    pub(crate) streams: &'a SubordinateDisplayMap,
    pub(crate) webrtc_slot: &'a crate::host_ext_handlers::WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<IrohPeerTransport>,
}

/// 在持有 `runner_op_lock` 下复核目标有效性及运行期显示恢复代次围栏后执行 ABR 确认切屏。
///
/// 约束：
/// - 获取锁后若编排器目标已变更为其他屏、存在待消费恢复事件或 `runtime_recovery_generation`
///   已偏离 `observed_recovery_generation`，立即清理匹配的待办并跳过物理切屏；
/// - 调用 `confirm_primary_display_switch_with_recovery_fence` 将围栏下传到媒体线程入口，
///   阻断锁释放后、命令消费前并发发生的重编号恢复误切回旧数字 ID。
pub(crate) async fn run_locked_abr_display_switch_confirm(
    args: AbrSwitchConfirmArgs<'_>,
    target_display: u16,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
    observed_recovery_generation: u64,
) {
    let _runner_guard = args.runner_op_lock.lock().await;
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        if *pending_display_switch == Some(target_display) {
            *pending_display_switch = None;
            *display_switch_retries = 0;
        }
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            "无头被控端 ABR 切屏获得 runner_op_lock 前会话已结束，跳过物理切屏"
        );
        return;
    };
    if baseline.active_display_id != target_display {
        if *pending_display_switch == Some(target_display) {
            *pending_display_switch = None;
            *display_switch_retries = 0;
        }
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            active_display_id = baseline.active_display_id,
            "无头被控端 ABR 切屏获得 runner_op_lock 前已被取代，跳过物理切屏"
        );
        return;
    }
    if baseline.has_pending_explicit_selection {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            explicit_selection_revision = baseline.explicit_selection_revision,
            "无头被控端 ABR 切屏检测到排队中的显式切屏请求，让出物理运行器且不触碰 pending 围栏"
        );
        return;
    }
    let (current_runner_display, live_recovery_gen, has_pending_recovery) = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(runner) => {
                let (event, live_gen, live_active_display_id) =
                    runner.snapshot_runtime_display_recovery();
                (
                    Some(live_active_display_id),
                    Some(live_gen),
                    event.is_some(),
                )
            }
            None => (None, None, false),
        }
    };
    if has_pending_recovery || live_recovery_gen != Some(observed_recovery_generation) {
        if *pending_display_switch == Some(target_display) {
            *pending_display_switch = None;
            *display_switch_retries = 0;
        }
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_recovery_generation,
            live_recovery_gen = ?live_recovery_gen,
            has_pending_recovery,
            "无头被控端 ABR 切屏检测到运行期显示恢复事件或代次推进，跳过过期自动纠偏切屏"
        );
        return;
    }
    if current_runner_display == Some(target_display)
        && !args
            .streams
            .primary_cursor_route_needs_recovery(target_display)
    {
        settle_display_switch(
            DisplaySwitchAction::Confirmed,
            pending_display_switch,
            display_switch_retries,
        );
        if let Some(latest_neg) = args
            .orchestrator
            .confirm_abr_display_if_no_pending_explicit(
                args.session_id,
                target_display,
                target_display,
            )
        {
            let msg = ControlMessage::NegotiateStream(latest_neg);
            let _ = args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &msg)
                .await;
        }
        return;
    }
    *display_switch_retries = display_switch_retries.saturating_add(1);
    match args
        .streams
        .confirm_primary_display_switch_with_recovery_fence(
            target_display,
            "",
            Some(observed_recovery_generation),
        )
        .await
    {
        Ok(actual_display_id) => {
            settle_display_switch(
                DisplaySwitchAction::Confirmed,
                pending_display_switch,
                display_switch_retries,
            );
            if let Some(latest_neg) = args
                .orchestrator
                .confirm_abr_display_if_no_pending_explicit(
                    args.session_id,
                    target_display,
                    actual_display_id,
                )
            {
                let msg = ControlMessage::NegotiateStream(latest_neg);
                let _ = args
                    .webrtc_slot
                    .send_control_prefer_p2p(args.peer, &msg)
                    .await;
            }
        }
        Err(err) => tracing::warn!(
            session_id = %args.session_id,
            display_id = target_display,
            attempt = *display_switch_retries,
            max_retries = MAX_DISPLAY_SWITCH_RETRIES,
            "无头被控端确认切屏失败，保留待确认状态：{err}"
        ),
    }
}

/// 在持有 `runner_op_lock` 下复核运行器实例、运行期恢复代次、无待消费恢复事件、
/// 实时采集显示 ID 与显式切屏围栏后，才发布 ABR `Confirmed` 终态结算。
///
/// 约束：获取锁后若运行器已替换、恢复事件待消费、恢复代次已推进、实时显示 ID 已偏离或编排器已出现
/// 显式切屏排队/目标切换，立即放弃结算且不触碰编排器、恢复事件或向观看端发送过期 `NegotiateStream`。
pub(crate) async fn run_locked_abr_display_switch_confirmed(
    args: AbrSwitchConfirmArgs<'_>,
    confirmed_display: u16,
    observed_runner_instance_id: u64,
    observed_recovery_generation: u64,
) -> bool {
    let _runner_guard = args.runner_op_lock.lock().await;
    let snapshot = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        guard.as_ref().map(|runner| {
            let (event, live_gen, live_active_id) = runner.snapshot_runtime_display_recovery();
            (
                runner.instance_id(),
                event.is_some(),
                live_gen,
                live_active_id,
            )
        })
    };
    let Some((live_instance_id, has_pending_recovery, live_gen, live_active_id)) = snapshot else {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            observed_runner_instance_id,
            observed_recovery_generation,
            "无头被控端 ABR Confirmed 终态结算获得 runner_op_lock 后运行器已缺失，跳过发布"
        );
        return false;
    };
    if live_instance_id != observed_runner_instance_id
        || has_pending_recovery
        || live_gen != observed_recovery_generation
        || live_active_id != confirmed_display
    {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            observed_runner_instance_id,
            live_instance_id,
            observed_recovery_generation,
            live_gen,
            has_pending_recovery,
            live_active_id,
            "无头被控端 ABR Confirmed 终态结算检测到运行器实例、恢复代次或实时显示 ID 变化，跳过发布"
        );
        return false;
    }
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            "无头被控端 ABR Confirmed 终态结算获得 runner_op_lock 前会话已结束，跳过发布"
        );
        return false;
    };
    if baseline.has_pending_explicit_selection || baseline.active_display_id != confirmed_display {
        debug!(
            session_id = %args.session_id,
            confirmed_display,
            active_display_id = baseline.active_display_id,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "无头被控端 ABR Confirmed 终态结算受显式切屏围栏或目标变更阻断，跳过发布"
        );
        return false;
    }
    if let Some(latest_neg) = args
        .orchestrator
        .confirm_abr_display_if_no_pending_explicit(
            args.session_id,
            confirmed_display,
            confirmed_display,
        )
    {
        let msg = ControlMessage::NegotiateStream(latest_neg);
        let _ = args
            .webrtc_slot
            .send_control_prefer_p2p(args.peer, &msg)
            .await;
        true
    } else {
        false
    }
}

/// ABR `Exhausted` 终态回退结算结果：区分已完成回退、因同运行器并发恢复需延后继续、
/// 以及因运行器替换/显式切屏/会话结束已无需继续。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AbrExhaustedSettlement {
    Settled,
    DeferredForRecovery,
    SupersededOrReplaced,
}

/// 当 `Exhausted` 终态回退因同运行器并发恢复被延后时，重新保留待收敛目标而不补充重试预算，
/// 让下一拍在恢复对账或再次 `Exhausted` 时完成逻辑收敛。
pub(crate) fn apply_abr_exhausted_settlement(
    settlement: AbrExhaustedSettlement,
    target_display: u16,
    pending_display_switch: &mut Option<u16>,
) {
    if settlement == AbrExhaustedSettlement::DeferredForRecovery && pending_display_switch.is_none()
    {
        *pending_display_switch = Some(target_display);
    }
}

/// 在持有 `runner_op_lock` 下复核运行器实例、显式切屏围栏、运行期恢复代次与无待消费恢复事件后，
/// 才执行 ABR `Exhausted` 逻辑回退，避免覆盖并发推进的恢复事件。
///
/// 约束：获取锁后先核验运行器实例 ID，再先于恢复代次检查编排器基线（显式切屏排队或目标变更立即返回
/// `SupersededOrReplaced`，绝不重新武装过期回退），仅在同实例且目标仍有效而恢复推进中时返回
/// `DeferredForRecovery` 并保留恢复事件 intact。
pub(crate) async fn run_locked_abr_display_switch_exhausted(
    args: AbrSwitchConfirmArgs<'_>,
    target_display: u16,
    observed_runner_instance_id: u64,
    observed_recovery_generation: u64,
) -> AbrExhaustedSettlement {
    let _runner_guard = args.runner_op_lock.lock().await;
    let snapshot = {
        let guard = args.media_runner.lock().unwrap_or_else(|p| p.into_inner());
        guard.as_ref().map(|runner| {
            let (event, live_gen, live_active_id) = runner.snapshot_runtime_display_recovery();
            (
                runner.instance_id(),
                event.is_some(),
                live_gen,
                live_active_id,
            )
        })
    };
    let Some((live_instance_id, has_pending_recovery, live_gen, live_active_id)) = snapshot else {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_runner_instance_id,
            observed_recovery_generation,
            "无头被控端 ABR Exhausted 终态回退获得 runner_op_lock 后运行器已缺失，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    };
    if live_instance_id != observed_runner_instance_id {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_runner_instance_id,
            live_instance_id,
            observed_recovery_generation,
            live_gen,
            has_pending_recovery,
            live_active_id,
            "无头被控端 ABR Exhausted 终态回退检测到运行器实例已替换，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    }
    let Some(baseline) = args.orchestrator.runtime_recovery_baseline(args.session_id) else {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            "无头被控端 ABR Exhausted 终态回退获得 runner_op_lock 前会话已结束，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    };
    if baseline.has_pending_explicit_selection || baseline.active_display_id != target_display {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            active_display_id = baseline.active_display_id,
            has_pending_explicit_selection = baseline.has_pending_explicit_selection,
            "无头被控端 ABR Exhausted 终态回退受显式切屏围栏或目标变更阻断，跳过回退"
        );
        return AbrExhaustedSettlement::SupersededOrReplaced;
    }
    if has_pending_recovery || live_gen != observed_recovery_generation {
        debug!(
            session_id = %args.session_id,
            display_id = target_display,
            observed_runner_instance_id,
            live_instance_id,
            observed_recovery_generation,
            live_gen,
            has_pending_recovery,
            live_active_id,
            "无头被控端 ABR Exhausted 终态回退检测到同运行器并发恢复，延后至下一拍对账收敛"
        );
        return AbrExhaustedSettlement::DeferredForRecovery;
    }
    if let Some(restored_neg) = args
        .orchestrator
        .reconcile_abr_display_if_no_pending_explicit(
            args.session_id,
            target_display,
            live_active_id,
        )
    {
        if args
            .orchestrator
            .runtime_recovery_baseline(args.session_id)
            .is_some_and(|b| {
                !b.has_pending_explicit_selection && b.active_display_id == restored_neg.display_id
            })
            && let Some(latest_neg) = args
                .orchestrator
                .session_negotiated_if_active_display(args.session_id, restored_neg.display_id)
        {
            let msg = ControlMessage::NegotiateStream(latest_neg);
            let _ = args
                .webrtc_slot
                .send_control_prefer_p2p(args.peer, &msg)
                .await;
        }
        tracing::warn!(
            session_id = %args.session_id,
            display_id = target_display,
            actual_display_id = live_active_id,
            max_retries = MAX_DISPLAY_SWITCH_RETRIES,
            "无头被控端切屏重试耗尽仍未确认，已回退逻辑目标至实际主屏并停止重发"
        );
        AbrExhaustedSettlement::Settled
    } else {
        tracing::warn!(
            session_id = %args.session_id,
            display_id = target_display,
            actual_display_id = live_active_id,
            max_retries = MAX_DISPLAY_SWITCH_RETRIES,
            "无头被控端切屏重试耗尽仍未确认，跳过回退（可能已被更新切屏取代）"
        );
        if target_display == live_active_id {
            AbrExhaustedSettlement::Settled
        } else {
            AbrExhaustedSettlement::SupersededOrReplaced
        }
    }
}
