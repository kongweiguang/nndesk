//! 单会话升级状态机主循环：持续自适应维护重试，网络变化/手动请求可提前唤醒。
//!
//! @author kongweiguang

use std::{collections::VecDeque, sync::Arc, time::Duration};

use iroh::Watcher as _;
use nndesk_application::AppError;
use nndesk_domain::TraversalResourceLimit;
use tokio::{sync::mpsc, time::Instant};

use crate::{
    multiplexer_sidecar::SidecarMux,
    negotiated_traversal::{NegotiatedTraversalState, RoundRevokeReason},
    p2p_upgrade_exec::{
        ActivateSidecarCtx, activate, native_direct_unless_sticky_oob, wait_for_abort_nonce,
        wait_for_revocation, wait_for_round_permit_revoked,
    },
    p2p_upgrade_path::{
        ActivePathClass, ROUND_BUDGET, RoundCompletion, Stage, Start, State, UpgradePolicy,
        WaitingPathOutcome, WaitingPathTracker, WaitingRetryBudget, address_signature,
        classify_active_path, classify_path_event, is_relayed_now, network_change_allowed,
        next_path_event, reconcile_waiting_path, update_waiting_path_diagnostic,
        waiting_path_reconcile_interval,
    },
    p2p_upgrade_round::{RoundContext, V3RoundTelemetry, nonce, offer_matches},
    sync::FastMutex as Mutex,
};

pub use crate::p2p_upgrade_path::OobUpgradeTimingConfig;
pub(crate) use crate::p2p_upgrade_path::{CutoverPermit, P2pUpgradeController};

impl P2pUpgradeController {
    /// 兼容既有构造签名；自动绑定 `mux.writer.traversal_state()` 与桌面默认资源上限。
    pub(crate) fn start(
        mux: Arc<SidecarMux>,
        ctx: RoundContext,
        initiator: bool,
        force: bool,
        timing: OobUpgradeTimingConfig,
    ) -> Self {
        let traversal = mux.writer.traversal_state();
        Self::start_with_options(
            mux,
            ctx,
            initiator,
            force,
            timing,
            traversal,
            TraversalResourceLimit::DESKTOP_DEFAULT,
        )
    }

    /// 供 Wave 3 组合根显式注入 `NegotiatedTraversalState` 与 Desktop/Mobile `TraversalResourceLimit`。
    pub(crate) fn start_with_options(
        mux: Arc<SidecarMux>,
        ctx: RoundContext,
        initiator: bool,
        force: bool,
        timing: OobUpgradeTimingConfig,
        traversal: Arc<NegotiatedTraversalState>,
        resource_limit: TraversalResourceLimit,
    ) -> Self {
        if force {
            traversal.lock_immutable_force_relay();
        }
        let (start, mut starts) = mpsc::channel(1);
        let (signals, mut rx) = mpsc::channel(32);
        let (abort_tx, mut abort_rx) = tokio::sync::watch::channel(None::<u64>);
        let (policy, mut policy_rx) = tokio::sync::watch::channel(UpgradePolicy {
            local_force_relay: force,
            remote_force_relay: false,
            remote_bits: 0,
            revocation: 0,
        });
        let state = Arc::new(State {
            stage: Mutex::new(Stage::Idle),
            diagnostic: Mutex::new(String::new()),
            active_nonce: Mutex::new(None),
            last_telemetry: Mutex::new(None),
            resource_limit: Mutex::new(resource_limit.clamped_to_protocol_max()),
        });
        let actor = state.clone();
        let session = mux.clone();
        let exercise_relay = timing.exercise_loopback_relay;
        let policy_in_task = policy.clone();
        let traversal_in_task = Arc::clone(&traversal);
        let task = tokio::spawn(async move {
            let mut owned_sidecar: Option<Arc<crate::oob_quic_sidecar::DirectQuicSidecar>> = None;
            let run = async {
                let mut failures = 0usize;
                let mut rounds = 0u64;
                let mut trigger: &'static str = "首次自动";
                let mut next = Instant::now() + timing.initial_delay;
                let mut previous_policy = *policy_rx.borrow();
                let mut recent: VecDeque<u64> = VecDeque::new();
                let mut addresses = ctx
                    .endpoint
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .endpoint
                    .watch_addr();
                // 先消费初始快照，避免未初始化 watcher 的 updated/changed 立即就绪导致空转。
                let mut seen_address_signature = address_signature(&addresses.get());
                let mut last_network_change: Option<Instant> = None;
                let mut network_generation = ctx
                    .endpoint
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .stun
                    .generation();
                let _ = network_generation.borrow_and_update();
                let mut watching = true;
                let mut watching_generation = true;
                let mut waiting_paths = WaitingPathTracker::default();
                let mut wait_reconcile = waiting_path_reconcile_interval();
                let mut path_events = Box::pin(session.primary.path_events());
                let mut watching_paths = true;
                loop {
                    let current_policy = *policy_rx.borrow_and_update();
                    if current_policy.enabled()
                        && (!previous_policy.enabled()
                            || current_policy.revocation != previous_policy.revocation)
                    {
                        // 能力刚协商完成或策略恢复：不等待完整首轮延迟，快速发起一次。
                        let fast = timing.initial_delay.min(Duration::from_millis(400));
                        next = next.min(Instant::now() + fast);
                        if current_policy.revocation != previous_policy.revocation {
                            failures = 0;
                            trigger = "策略恢复";
                        }
                    }
                    previous_policy = current_policy;

                    let (offer, reserved_revocation, requested_trigger) = tokio::select! {
                        changed = addresses.updated(), if watching && initiator && !force => {
                            watching = changed.is_ok();
                            let signature = address_signature(&addresses.get());
                            let effective = signature != seen_address_signature;
                            if effective {
                                seen_address_signature = signature;
                            }
                            if watching
                                && effective
                                && rounds > 0
                                && network_change_allowed(last_network_change, Instant::now())
                            {
                                traversal_in_task.revoke_active_round(RoundRevokeReason::NetworkChange);
                                last_network_change = Some(Instant::now());
                                next = Instant::now();
                                trigger = "网络地址变化";
                            }
                            continue;
                        }
                        changed = network_generation.changed(), if initiator && watching_generation => {
                            watching_generation = changed.is_ok();
                            if watching_generation
                                && rounds > 0
                                && network_change_allowed(last_network_change, Instant::now())
                            {
                                traversal_in_task.revoke_active_round(RoundRevokeReason::NetworkChange);
                                last_network_change = Some(Instant::now());
                                next = Instant::now();
                                trigger = "网络观测变化";
                            }
                            continue;
                        }
                        changed = policy_rx.changed() => {
                            if changed.is_err() { break; }
                            continue;
                        }
                        request = starts.recv() => match request {
                            Some((Start::Manual, revocation)) => {
                                failures = 0;
                                (None, Some(revocation), Some("手动重试"))
                            }
                            Some((Start::Offer(msg), revocation)) => (Some(msg), Some(revocation), Some("对端发起")),
                            None => break,
                        },
                        _ = wait_reconcile.tick(), if policy_rx.borrow().enabled() => {
                            let stage = *actor.stage.lock();
                            let active = classify_active_path(&session, exercise_relay);
                            let now = Instant::now();
                            let outcome = reconcile_waiting_path(
                                stage,
                                &mut waiting_paths,
                                active,
                                WaitingRetryBudget {
                                    failures: &mut failures,
                                    trigger: &mut trigger,
                                    next: &mut next,
                                },
                                now,
                                timing.initial_delay,
                            );
                            update_waiting_path_diagnostic(&actor.diagnostic, outcome);
                            continue;
                        }
                        event = next_path_event(&mut path_events), if watching_paths && policy_rx.borrow().enabled() => {
                            let Some(event) = event else {
                                watching_paths = false;
                                continue;
                            };
                            let stage = *actor.stage.lock();
                            let active = classify_path_event(&event, &session, exercise_relay);
                            let now = Instant::now();
                            let outcome = reconcile_waiting_path(
                                stage,
                                &mut waiting_paths,
                                active,
                                WaitingRetryBudget {
                                    failures: &mut failures,
                                    trigger: &mut trigger,
                                    next: &mut next,
                                },
                                now,
                                timing.initial_delay,
                            );
                            update_waiting_path_diagnostic(&actor.diagnostic, outcome);
                            continue;
                        }
                        _ = tokio::time::sleep_until(next), if initiator && policy_rx.borrow().enabled() => {
                            let now = Instant::now();
                            let mut stage = actor.stage.lock();
                            let active = classify_active_path(&session, exercise_relay);
                            let outcome = reconcile_waiting_path(
                                *stage,
                                &mut waiting_paths,
                                active,
                                WaitingRetryBudget {
                                    failures: &mut failures,
                                    trigger: &mut trigger,
                                    next: &mut next,
                                },
                                now,
                                timing.initial_delay,
                            );
                            if !matches!(outcome, WaitingPathOutcome::Unchanged) {
                                drop(stage);
                                update_waiting_path_diagnostic(&actor.diagnostic, outcome);
                                continue;
                            }
                            if !policy_rx.borrow().enabled()
                                || !session.writer.negotiated_traversal().is_enabled()
                                || session.writer.is_primary_poisoned()
                                || !matches!(*stage, Stage::Idle | Stage::Cooldown)
                                || active != ActivePathClass::Relay
                            {
                                drop(stage);
                                next = now + Duration::from_millis(250);
                                continue;
                            }
                            *stage = Stage::Probing;
                            waiting_paths.reset();
                            (None, None, Some(if failures == 0 { "自动首试" } else { "维护重试" }))
                        }
                    };

                    let id = offer
                        .as_ref()
                        .map(nonce)
                        .unwrap_or_else(|| uuid::Uuid::new_v4().as_u128() as u64);
                    let policy_snapshot = *policy_rx.borrow_and_update();
                    if !policy_snapshot.enabled()
                        || !session.writer.negotiated_traversal().is_enabled()
                        || session.writer.is_primary_poisoned()
                        || reserved_revocation
                            .is_some_and(|generation| generation != policy_snapshot.revocation)
                        || !is_relayed_now(&session, exercise_relay)
                        || recent.contains(&id)
                    {
                        *actor.stage.lock() = Stage::Cooldown;
                        let stage = *actor.stage.lock();
                        let active = classify_active_path(&session, exercise_relay);
                        let now = Instant::now();
                        let outcome = reconcile_waiting_path(
                            stage,
                            &mut waiting_paths,
                            active,
                            WaitingRetryBudget {
                                failures: &mut failures,
                                trigger: &mut trigger,
                                next: &mut next,
                            },
                            now,
                            timing.initial_delay,
                        );
                        if matches!(outcome, WaitingPathOutcome::Unchanged) {
                            next = now + Duration::from_millis(250);
                        }
                        update_waiting_path_diagnostic(&actor.diagnostic, outcome);
                        continue;
                    }
                    // 本轮只响应签发之后的新网络变化；等待期已发生的变化属于初始环境。
                    seen_address_signature = address_signature(&addresses.get());
                    let _ = network_generation.borrow_and_update();
                    // 必须在绑定任何打洞套接字前取得双边协商许可。
                    let Some(round_permit) = traversal_in_task.issue_round_permit(id) else {
                        *actor.stage.lock() = Stage::Cooldown;
                        next = Instant::now() + Duration::from_millis(250);
                        continue;
                    };
                    if !round_permit.is_valid()
                        || offer.as_ref().is_some_and(|msg| {
                            nonce(msg) != round_permit.session_nonce()
                                || !offer_matches(round_permit.negotiated(), msg)
                        })
                    {
                        round_permit.revoke();
                        *actor.stage.lock() = Stage::Cooldown;
                        next = Instant::now() + Duration::from_millis(250);
                        continue;
                    }
                    if let Some(reason) = requested_trigger {
                        trigger = reason;
                    }
                    if recent.len() == 32 {
                        recent.pop_front();
                    }
                    recent.push_back(id);
                    rounds += 1;
                    *actor.active_nonce.lock() = Some(id);
                    *actor.diagnostic.lock() = format!("第{rounds}轮 {trigger} 探测中");
                    let permit = CutoverPermit {
                        policy: policy_rx.clone(),
                        revocation: policy_snapshot.revocation,
                    };
                    let resource_limit = *actor.resource_limit.lock();
                    let round_started = Instant::now();
                    let version = match round_permit.negotiated() {
                        crate::negotiated_traversal::NegotiatedTraversal::V3 => "v3",
                        crate::negotiated_traversal::NegotiatedTraversal::V2 => "v2",
                        crate::negotiated_traversal::NegotiatedTraversal::LegacyV1 => "v1",
                        crate::negotiated_traversal::NegotiatedTraversal::Disabled => {
                            unreachable!()
                        }
                    };
                    *actor.last_telemetry.lock() = Some(V3RoundTelemetry {
                        session_nonce: id,
                        protocol_version: version,
                        attempt_tier: failures.min(u8::MAX as usize) as u8,
                        outcome: "in_progress",
                        ..Default::default()
                    });
                    session.ingress.set_expected_direct_nonce(Some(id)).await;
                    let mut network_changed = false;
                    let result = {
                        let round = async {
                            let (direct, send, recv, telemetry) = tokio::time::timeout(
                                ROUND_BUDGET,
                                ctx.establish(
                                    &session,
                                    &mut rx,
                                    crate::p2p_upgrade_round::EstablishParams {
                                        id,
                                        failures,
                                        offer,
                                        resource_limit,
                                        round_permit: round_permit.clone(),
                                    },
                                    || {
                                        *actor.stage.lock() = Stage::Handshaking;
                                    },
                                ),
                            )
                            .await
                            .map_err(|_| AppError::Timeout("升级探测与握手超出总预算".into()))??;
                            tracing::info!(
                                session_nonce = telemetry.session_nonce,
                                version = telemetry.protocol_version,
                                strategy = ?telemetry.strategy,
                                attempt_tier = telemetry.attempt_tier,
                                initiator_reserved_sockets = telemetry.initiator_reserved_sockets,
                                responder_actual_sockets = telemetry.responder_actual_sockets,
                                effective_sockets = telemetry.effective_sockets,
                                downgraded = telemetry.downgraded,
                                downgrade_reason = ?telemetry.downgrade_reason,
                                duration_ms = telemetry.duration_ms,
                                outcome = telemetry.outcome,
                                "NAT 穿透轮次协商完成"
                            );
                            *actor.last_telemetry.lock() = Some(telemetry);
                            owned_sidecar = Some(direct.clone());
                            activate(ActivateSidecarCtx {
                                session: &session,
                                state: &actor,
                                rx: &mut rx,
                                id,
                                initiator,
                                sidecar: (direct, send, recv),
                                timing: &timing,
                                permit,
                                round_permit: round_permit.clone(),
                            })
                            .await
                        };
                        tokio::pin!(round);
                        loop {
                            tokio::select! {
                                biased;
                                changed = addresses.updated(), if watching => {
                                    watching = changed.is_ok();
                                    if !watching { continue; }
                                    let signature = address_signature(&addresses.get());
                                    if signature == seen_address_signature { continue; }
                                    seen_address_signature = signature;
                                    last_network_change = Some(Instant::now());
                                    trigger = "网络地址变化";
                                    network_changed = true;
                                    traversal_in_task.revoke_active_round(RoundRevokeReason::NetworkChange);
                                    break Err(AppError::Cancelled("网络环境变化，轮次已撤销".into()));
                                }
                                changed = network_generation.changed(), if watching_generation => {
                                    watching_generation = changed.is_ok();
                                    if !watching_generation { continue; }
                                    last_network_change = Some(Instant::now());
                                    trigger = "网络观测变化";
                                    network_changed = true;
                                    traversal_in_task.revoke_active_round(RoundRevokeReason::NetworkChange);
                                    break Err(AppError::Cancelled("网络环境变化，轮次已撤销".into()));
                                }
                                _ = wait_for_revocation(&mut policy_rx, policy_snapshot.revocation) => {
                                    break Err(AppError::Cancelled("升级许可已撤销".into()));
                                }
                                _ = wait_for_round_permit_revoked(round_permit.clone()) => {
                                    break Err(AppError::Cancelled("轮次许可已撤销".into()));
                                }
                                _ = wait_for_abort_nonce(&mut abort_rx, id) => {
                                    break Err(AppError::Transport("收到对端 Abort 立即中止".into()));
                                }
                                _ = native_direct_unless_sticky_oob(&session, &actor, exercise_relay) => {
                                    break Ok(RoundCompletion::NativeDirect);
                                }
                                result = &mut round => break result,
                            }
                        }
                    };
                    if let Some(telemetry) = actor.last_telemetry.lock().as_mut() {
                        telemetry.duration_ms = round_started.elapsed().as_millis() as u64;
                        telemetry.outcome = match &result {
                            Ok(_) => "ok",
                            Err(AppError::Timeout(_)) => "timeout",
                            Err(AppError::Cancelled(_)) => "cancelled",
                            Err(AppError::InvalidState(_)) => "rejected",
                            Err(_) => "failed",
                        };
                    }
                    if network_changed {
                        failures = 0;
                    }
                    // 关键约束：在任何清理之前立即撤销 `RoundPermit` 并退役 nonce，
                    // 阻止迟到 Cutover 或重放 `DirectSwitchReady` 污染后续轮次。
                    let Some(next_at) = crate::p2p_upgrade_settle::finalize_round(
                        result,
                        &mut failures,
                        &mut trigger,
                        &mut owned_sidecar,
                        crate::p2p_upgrade_settle::RoundFinalizeCtx {
                            session: &session,
                            actor: &actor,
                            traversal: &traversal_in_task,
                            policy_tx: &policy_in_task,
                            policy_rx: &policy_rx,
                            round_permit,
                            id,
                            rounds,
                            initiator,
                            network_changed,
                            timing: &timing,
                        },
                    )
                    .await
                    else {
                        break;
                    };
                    next = next_at;
                }
            };
            tokio::select! {
                _ = run => (),
                _ = session.cancel.cancelled() => {
                    traversal_in_task.revoke_active_round(RoundRevokeReason::Cancel);
                },
                _ = session.primary.closed() => {
                    traversal_in_task.revoke_active_round(RoundRevokeReason::Closed);
                },
            }
            crate::p2p_upgrade_settle::cleanup_actor_exit(&session, &actor, owned_sidecar).await;
        });
        Self {
            state,
            start,
            signals,
            abort_tx,
            initiator,
            force,
            policy,
            traversal,
            mux,
            exercise_relay,
            task: tokio::sync::Mutex::new(Some(task)),
        }
    }
}

#[cfg(test)]
mod tests;
