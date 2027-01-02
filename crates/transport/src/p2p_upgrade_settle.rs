//! 升级轮次收尾结算、许可撤销、事务性回退与有界抖动退避辅助。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::AppError;
use nndesk_protocol::P2pUpgradeMessage as Signal;
use tokio::{sync::watch, time::Instant};

use crate::{
    multiplexer_sidecar::SidecarMux,
    negotiated_traversal::{NegotiatedTraversalState, RoundPermit, RoundRevokeReason},
    oob_quic_sidecar::DirectQuicSidecar,
    p2p_upgrade_exec::restore_primary,
    p2p_upgrade_path::{
        CONTROL_WRITE_BUDGET, OobUpgradeTimingConfig, RoundCompletion, Stage, State,
        UpgradePolicy, jittered_retry_delay, revoke_pending_cutover, settle_round_result,
    },
    p2p_upgrade_round::signal,
};

/// 升级轮次收尾结算所需的共享上下文。
pub(crate) struct RoundFinalizeCtx<'a> {
    pub(crate) session: &'a Arc<SidecarMux>,
    pub(crate) actor: &'a Arc<State>,
    pub(crate) traversal: &'a Arc<NegotiatedTraversalState>,
    pub(crate) policy_tx: &'a watch::Sender<UpgradePolicy>,
    pub(crate) policy_rx: &'a watch::Receiver<UpgradePolicy>,
    pub(crate) round_permit: RoundPermit,
    pub(crate) id: u64,
    pub(crate) rounds: u64,
    pub(crate) initiator: bool,
    pub(crate) network_changed: bool,
    pub(crate) timing: &'a OobUpgradeTimingConfig,
}

/// 在轮次结束或中断后原子撤销许可、退役 nonce、执行事务性控制流回退并计算下次重试延迟。
/// 返回 `None` 表示主控制流回退失败需退出维护循环。
pub(crate) async fn finalize_round(
    result: Result<RoundCompletion, AppError>,
    failures: &mut usize,
    trigger: &mut &'static str,
    owned_sidecar: &mut Option<Arc<DirectQuicSidecar>>,
    ctx: RoundFinalizeCtx<'_>,
) -> Option<Instant> {
    let RoundFinalizeCtx {
        session,
        actor,
        traversal,
        policy_tx,
        policy_rx,
        round_permit,
        id,
        rounds,
        initiator,
        network_changed,
        timing,
    } = ctx;
    round_permit.revoke();
    if matches!(&result, Ok(RoundCompletion::NativeDirect)) {
        traversal.revoke_active_round(RoundRevokeReason::NativeTakeover);
        revoke_pending_cutover(policy_tx);
    } else if let Err(ref err) = result
        && !network_changed
    {
        let reason = match err {
            AppError::Timeout(_) => RoundRevokeReason::Timeout,
            AppError::Cancelled(_) => RoundRevokeReason::Cancel,
            _ => RoundRevokeReason::Error,
        };
        traversal.revoke_active_round(reason);
    }
    session.ingress.retire_direct_nonce(id).await;
    *actor.active_nonce.lock() = None;
    restore_primary(session, owned_sidecar.as_deref());
    *actor.stage.lock() = Stage::Cooldown;
    match tokio::time::timeout(
        CONTROL_WRITE_BUDGET,
        session
            .writer
            .submit(crate::control_writer::WriteOp::Failback(id)),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(%err, "无法恢复主控制流");
            return None;
        }
        Err(_) => {
            tracing::warn!("恢复主控制流超出预算，控制写端已背压，停止自动升级等待会话重建");
            return None;
        }
    }
    let policy_enabled = policy_rx.borrow().enabled() && !network_changed;
    let settlement = settle_round_result(result, failures, policy_enabled);
    if settlement.send_abort {
        let _ = tokio::time::timeout(
            CONTROL_WRITE_BUDGET,
            signal(
                session,
                Signal::Abort {
                    session_nonce: id,
                    reason: "升级轮次结束".into(),
                },
            ),
        )
        .await;
    }
    if settlement.reset_trigger {
        *trigger = "自动首试";
    }
    let (reason, started_direct) = (settlement.reason, settlement.started_direct);
    if let Some(sidecar) = owned_sidecar.as_ref() {
        sidecar.close(b"failback").await;
    }
    *owned_sidecar = None;
    let raw_delay = if started_direct {
        timing.backoff[0].min(Duration::from_secs(3))
    } else if *failures == 0 {
        timing.initial_delay.min(Duration::from_secs(1))
    } else {
        timing
            .backoff
            .get(failures.saturating_sub(1))
            .copied()
            .unwrap_or(timing.maintenance_interval)
    };
    let delay = jittered_retry_delay(raw_delay, id ^ rounds);
    let retry = if policy_rx.borrow().enabled() {
        if !initiator {
            "等待对端发起".to_owned()
        } else if delay >= Duration::from_secs(1) {
            format!("{}秒后继续维护复查，地址变化可提前", delay.as_secs())
        } else {
            format!("{}毫秒后继续重试", delay.as_millis())
        }
    } else {
        "策略已撤销自动升级".to_owned()
    };
    let summary = format!("第{rounds}轮 {reason}；{retry}");
    tracing::info!(%summary, "直连路径状态");
    *actor.diagnostic.lock() = format!("{reason}；{retry}");
    Some(Instant::now() + delay)
}

/// 升级演员任务退出时清理活跃轮次遥测、恢复主路由并排空残留直连侧车。
pub(crate) async fn cleanup_actor_exit(
    session: &Arc<SidecarMux>,
    actor: &Arc<State>,
    owned_sidecar: Option<Arc<DirectQuicSidecar>>,
) {
    if actor.active_nonce.lock().is_some()
        && let Some(telemetry) = actor.last_telemetry.lock().as_mut()
    {
        telemetry.outcome = "cancelled";
    }
    *actor.active_nonce.lock() = None;
    *actor.stage.lock() = Stage::Idle;
    restore_primary(session, owned_sidecar.as_deref());
    if let Some(sidecar) = owned_sidecar {
        sidecar.close(b"session closed").await;
    }
}
