//! 每轮协商独占临时证书、探测端口与信令收件箱。
//! Traversal V2/V3 在双方提交实际打洞套接字的新鲜 NAT 观测后才提交计划，旧协议保留兼容。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::AppError;
use nndesk_domain::{PlanV3Input, TraversalStrategy, derive_effective_plan_v3, plan_traversal_v3};
use nndesk_protocol::{P2pUpgradeMessage as Signal, PunchMode};
use tokio::sync::mpsc;

use crate::{
    multiplexer_sidecar::SidecarMux,
    negotiated_traversal::NegotiatedTraversal,
    oob_punch_engine::bind_punch_sockets,
    oob_quic_sidecar::{DirectQuicSidecar, generate_ephemeral_sidecar_identity},
    p2p_upgrade_round_types::{PunchV3Params, strategy_to_mode},
    traversal_resources::TraversalResourceBudget,
};

impl RoundContext {
    /// 证书指纹仅来自已认证主流，QUIC 接管同一个胜出的 UDP 端口。
    /// 返回 `(sidecar, send, recv, telemetry)`，供升级状态机记录结构化 V3 遥测。
    pub(crate) async fn establish(
        &self,
        mux: &SidecarMux,
        rx: &mut mpsc::Receiver<Signal>,
        params: EstablishParams,
        handshaking: impl FnOnce() + Send,
    ) -> Result<
        (
            Arc<DirectQuicSidecar>,
            noq::SendStream,
            noq::RecvStream,
            V3RoundTelemetry,
        ),
        AppError,
    > {
        let round_start = tokio::time::Instant::now();
        let EstablishParams {
            id,
            failures,
            offer,
            resource_limit,
            round_permit,
        } = params;
        if id != round_permit.session_nonce() || !round_permit.is_valid() {
            return Err(AppError::Cancelled("轮次许可已撤销或随机数不匹配".into()));
        }
        let negotiated = round_permit.negotiated();
        if offer
            .as_ref()
            .is_some_and(|msg| nonce(msg) != id || !offer_matches(negotiated, msg))
        {
            return Err(AppError::InvalidState(
                "发起信令与双边协商版本不匹配".into(),
            ));
        }
        let initiator = offer.is_none();
        let use_v3 = negotiated == NegotiatedTraversal::V3;
        let use_v2 = negotiated == NegotiatedTraversal::V2;

        let env = self.environment();
        let primary = bind_punch_sockets(PunchMode::ConeDirect, 1, false)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| AppError::Transport("无法绑定 IPv4 打洞套接字".into()))?;
        let mut observed = self.observe(&primary, &env, use_v3).await?;
        let identity = generate_ephemeral_sidecar_identity()?;
        let cancel_token = mux.cancel.child_token();
        let deadline = tokio::time::Instant::now() + crate::p2p_upgrade_path::ROUND_BUDGET;
        let _ = (&primary, &cancel_token, deadline);

        if use_v3 {
            let attempt_tier = failures.min(u8::MAX as usize) as u8;
            let local_limit = resource_limit.clamped_to_protocol_max();
            let mut telemetry = V3RoundTelemetry {
                session_nonce: id,
                protocol_version: "v3",
                attempt_tier,
                ..Default::default()
            };
            let v3_budget = TraversalResourceBudget::for_profile(
                crate::traversal_resources::TraversalResourceProfile::Custom(local_limit),
            );
            let result = if initiator {
                signal_with_permit(
                    mux,
                    Signal::TraversalV3Offer {
                        session_nonce: id,
                        cert_sha256: identity.cert_sha256,
                        profile: observed.profile_v3.clone(),
                        resource_limit: local_limit,
                        direct_candidates: observed.v3_candidates.clone(),
                    },
                    &round_permit,
                )
                .await?;
                let answer = receive(rx, id).await?;
                let Signal::TraversalV3Answer {
                    cert_sha256: pin,
                    profile: remote_profile,
                    resource_limit: remote_limit,
                    direct_candidates,
                    ..
                } = answer
                else {
                    return Err(AppError::InvalidState("升级 V3 应答阶段不匹配".into()));
                };
                remote_profile.validate().map_err(|reason| {
                    AppError::InvalidState(format!("对端 V3 档案无效：{reason}"))
                })?;
                remote_limit.validate().map_err(|reason| {
                    AppError::InvalidState(format!("对端 V3 资源上限无效：{reason}"))
                })?;

                let mut plan = plan_traversal_v3(PlanV3Input {
                    initiator: &observed.profile_v3,
                    responder: &remote_profile,
                    initiator_limit: local_limit,
                    responder_limit: remote_limit,
                    attempt_tier,
                });
                // 发起方在发送 Plan 前按计划实际预留自身 IPv4 打洞池，将真实预留数写入 `initiator_reserved_sockets`。
                let desired_init = usize::from(plan.initiator_reserved_sockets);
                let need_aux = plan.strategy == TraversalStrategy::DualPredictable;
                let mut allocated = v3_budget
                    .allocate_round_sockets(
                        primary,
                        desired_init,
                        need_aux,
                        observed.ipv6_socket.take(),
                        &cancel_token,
                    )
                    .await;
                plan = plan
                    .with_initiator_allocation(allocated.actual_ipv4_sockets as u16)
                    .map_err(|reason| {
                        AppError::InvalidState(format!("本端 V3 计划无效：{reason}"))
                    })?;
                allocated.retain_ipv4_sockets(usize::from(plan.initiator_reserved_sockets));
                let (sockets, _, descriptor_guard) = allocated.into_parts();
                signal_with_permit(
                    mux,
                    Signal::TraversalV3Plan {
                        session_nonce: id,
                        plan: plan.clone(),
                    },
                    &round_permit,
                )
                .await?;
                // 等待 Ready 期间若收到 Abort 立即返回，且套接字随 guard 退出零泄漏回收。
                let Signal::TraversalV3Ready {
                    actual_sockets: responder_actual_sockets,
                    ..
                } = receive(rx, id).await?
                else {
                    return Err(AppError::InvalidState("缺少 V3 就绪确认".into()));
                };
                let effective = derive_effective_plan_v3(&plan, responder_actual_sockets).map_err(
                    |reason| AppError::InvalidState(format!("V3 最终计划推导失败：{reason:?}")),
                )?;
                telemetry.strategy = Some(effective.strategy);
                telemetry.initiator_reserved_sockets = effective.initiator_sockets;
                telemetry.responder_actual_sockets = responder_actual_sockets;
                telemetry.effective_sockets = effective.sockets_for(true);
                telemetry.downgraded = effective.downgraded;
                if effective.downgraded {
                    telemetry.downgrade_reason = Some(format!(
                        "socket 不足降级 (init={}, resp={})",
                        effective.initiator_sockets, responder_actual_sockets
                    ));
                }
                let role = effective.role_for(true);
                let mode = strategy_to_mode(effective.strategy);
                let _guard = descriptor_guard;
                self.run_punch_v3(
                    mux,
                    PunchV3Params {
                        id,
                        identity,
                        pin,
                        remote_profile,
                        remote_candidates: direct_candidates,
                        effective,
                        own_role: role,
                        mode,
                        sockets,
                        initiator: true,
                        round_permit: &round_permit,
                    },
                    handshaking,
                )
                .await
            } else {
                let Some(Signal::TraversalV3Offer {
                    cert_sha256: pin,
                    profile: remote_profile,
                    resource_limit: remote_limit,
                    direct_candidates,
                    ..
                }) = offer
                else {
                    return Err(AppError::InvalidState("缺少 V3 发起观测".into()));
                };
                remote_profile.validate().map_err(|reason| {
                    AppError::InvalidState(format!("对端 V3 档案无效：{reason}"))
                })?;
                remote_limit.validate().map_err(|reason| {
                    AppError::InvalidState(format!("对端 V3 资源上限无效：{reason}"))
                })?;

                signal_with_permit(
                    mux,
                    Signal::TraversalV3Answer {
                        session_nonce: id,
                        cert_sha256: identity.cert_sha256,
                        profile: observed.profile_v3.clone(),
                        resource_limit: local_limit,
                        direct_candidates: observed.v3_candidates.clone(),
                    },
                    &round_permit,
                )
                .await?;
                let Signal::TraversalV3Plan { plan, .. } = receive(rx, id).await? else {
                    return Err(AppError::InvalidState("缺少 V3 计划".into()));
                };
                // 全字段重建计划，只允许实际预留减少及其确定性降级。
                plan.validate_against(PlanV3Input {
                    initiator: &remote_profile,
                    responder: &observed.profile_v3,
                    initiator_limit: remote_limit,
                    responder_limit: local_limit,
                    attempt_tier: plan.attempt_tier,
                })
                .map_err(|reason| AppError::InvalidState(format!("对端 V3 计划无效：{reason}")))?;
                let desired_resp = usize::from(plan.requested_responder_sockets);
                let need_aux = plan.strategy == TraversalStrategy::DualPredictable;
                let mut allocated = v3_budget
                    .allocate_round_sockets(
                        primary,
                        desired_resp,
                        need_aux,
                        observed.ipv6_socket.take(),
                        &cancel_token,
                    )
                    .await;
                let actual_sockets = allocated.actual_ipv4_sockets as u16;
                let effective =
                    derive_effective_plan_v3(&plan, actual_sockets).map_err(|reason| {
                        AppError::InvalidState(format!("V3 最终计划推导失败：{reason:?}"))
                    })?;
                allocated.retain_ipv4_sockets(usize::from(effective.responder_sockets));
                let (sockets, _, descriptor_guard) = allocated.into_parts();
                signal_with_permit(
                    mux,
                    Signal::TraversalV3Ready {
                        session_nonce: id,
                        actual_sockets,
                    },
                    &round_permit,
                )
                .await?;
                telemetry.attempt_tier = effective.attempt_tier;
                telemetry.strategy = Some(effective.strategy);
                telemetry.initiator_reserved_sockets = effective.initiator_sockets;
                telemetry.responder_actual_sockets = actual_sockets;
                telemetry.effective_sockets = effective.sockets_for(false);
                telemetry.downgraded = effective.downgraded;
                if effective.downgraded {
                    telemetry.downgrade_reason = Some(format!(
                        "socket 不足降级 (init={}, resp={})",
                        effective.initiator_sockets, actual_sockets
                    ));
                }
                let role = effective.role_for(false);
                let mode = strategy_to_mode(effective.strategy);
                let _guard = descriptor_guard;
                self.run_punch_v3(
                    mux,
                    PunchV3Params {
                        id,
                        identity,
                        pin,
                        remote_profile,
                        remote_candidates: direct_candidates,
                        effective,
                        own_role: role,
                        mode,
                        sockets,
                        initiator: false,
                        round_permit: &round_permit,
                    },
                    handshaking,
                )
                .await
            };
            telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
            telemetry.outcome = if result.is_ok() { "ok" } else { "failed" };
            let (direct, send, recv) = result?;
            return Ok((direct, send, recv, telemetry));
        }

        let mut hs = Some(handshaking);
        self.establish_legacy_v12(crate::p2p_upgrade_round_v12::LegacyV12Ctx {
            mux,
            rx,
            id,
            initiator,
            use_v2,
            failures,
            offer,
            round_start,
            primary,
            resource_limit,
            identity,
            observed,
            _env: &env,
            round_permit,
            handshaking: &mut || {
                if let Some(f) = hs.take() {
                    f();
                }
            },
        })
        .await
    }
}

pub use crate::p2p_upgrade_round_types::V3RoundTelemetry;
pub(crate) use crate::p2p_upgrade_round_types::{
    EstablishParams, RoundContext, nonce, offer_matches, receive, signal, signal_with_permit,
};

#[cfg(test)]
mod tests;
