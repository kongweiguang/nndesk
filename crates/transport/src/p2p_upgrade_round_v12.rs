//! 升级轮次 V1/V2 协议兼容协商分支（RoundContext::establish_legacy_v12）。
//!
//! @author kongweiguang

use nndesk_application::AppError;
use nndesk_domain::{NatProfile, PunchRole, plan_traversal};
use nndesk_protocol::P2pUpgradeMessage as Signal;
use tokio::sync::mpsc;

use crate::{
    multiplexer_sidecar::SidecarMux,
    negotiated_traversal::RoundPermit,
    oob_quic_sidecar::{DirectQuicSidecar, EphemeralSidecarIdentity},
    p2p_upgrade_round_types::{
        ObservedSocket, PunchV12Params, RoundContext, RoundEnvironment, V3RoundTelemetry, receive,
        signal_with_permit, strategy_to_mode,
    },
};

pub(crate) struct LegacyV12Ctx<'a> {
    pub(crate) mux: &'a SidecarMux,
    pub(crate) rx: &'a mut mpsc::Receiver<Signal>,
    pub(crate) id: u64,
    pub(crate) initiator: bool,
    pub(crate) use_v2: bool,
    pub(crate) failures: usize,
    pub(crate) offer: Option<Signal>,
    pub(crate) round_start: tokio::time::Instant,
    pub(crate) primary: tokio::net::UdpSocket,
    pub(crate) resource_limit: nndesk_domain::TraversalResourceLimit,
    pub(crate) identity: EphemeralSidecarIdentity,
    pub(crate) observed: ObservedSocket,
    pub(crate) _env: &'a RoundEnvironment,
    pub(crate) round_permit: RoundPermit,
    pub(crate) handshaking: &'a mut (dyn FnMut() + Send),
}

impl RoundContext {
    /// 执行 V2 或 V1 兼容打洞与 TLS 侧车建立流程。
    pub(crate) async fn establish_legacy_v12(
        &self,
        ctx: LegacyV12Ctx<'_>,
    ) -> Result<
        (
            std::sync::Arc<DirectQuicSidecar>,
            noq::SendStream,
            noq::RecvStream,
            V3RoundTelemetry,
        ),
        AppError,
    > {
        let LegacyV12Ctx {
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
            mut observed,
            _env: _,
            round_permit,
            handshaking,
        } = ctx;
        if use_v2 {
            let mut telemetry = V3RoundTelemetry {
                session_nonce: id,
                protocol_version: "v2",
                attempt_tier: failures.min(u8::MAX as usize) as u8,
                ..Default::default()
            };
            if initiator {
                signal_with_permit(
                    mux,
                    Signal::TraversalV2Offer {
                        session_nonce: id,
                        cert_sha256: identity.cert_sha256,
                        profile: observed.profile.clone(),
                        direct_candidates: observed.v2_candidates.clone(),
                    },
                    &round_permit,
                )
                .await?;
                let answer = receive(rx, id).await?;
                let Signal::TraversalV2Answer {
                    cert_sha256: pin,
                    profile: mut remote_profile,
                    direct_candidates,
                    ..
                } = answer
                else {
                    return Err(AppError::InvalidState("升级 V2 应答阶段不匹配".into()));
                };
                remote_profile.sanitize();
                let plan = plan_traversal(
                    &observed.profile,
                    &remote_profile,
                    failures.min(u32::MAX as usize) as u32,
                );
                plan.validate()
                    .map_err(|reason| AppError::InvalidState(format!("本端计划无效：{reason}")))?;
                signal_with_permit(
                    mux,
                    Signal::TraversalV2Plan {
                        session_nonce: id,
                        plan: plan.clone(),
                    },
                    &round_permit,
                )
                .await?;
                if !matches!(receive(rx, id).await?, Signal::TraversalV2Ready { .. }) {
                    return Err(AppError::InvalidState("缺少 V2 就绪确认".into()));
                }
                let role = plan.role_for(true);
                let mode = strategy_to_mode(plan.strategy);
                let (sockets, actual, _guard) = self
                    .allocate_sockets(
                        primary,
                        observed.ipv6_socket.take(),
                        Some(&plan),
                        role,
                        None,
                        resource_limit,
                    )
                    .await?;
                telemetry.strategy = Some(plan.strategy);
                telemetry.effective_sockets = actual as u16;
                let (direct, send, recv) = self
                    .run_punch(
                        mux,
                        PunchV12Params {
                            id,
                            identity,
                            pin,
                            remote_profile,
                            remote_candidates: direct_candidates,
                            plan: Some(plan),
                            own_role: role,
                            mode,
                            legacy_remote_stride: None,
                            sockets,
                            initiator: true,
                        },
                        handshaking,
                    )
                    .await?;
                telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
                telemetry.outcome = "ok";
                return Ok((direct, send, recv, telemetry));
            }
            let Some(Signal::TraversalV2Offer {
                cert_sha256: pin,
                profile: mut remote_profile,
                direct_candidates,
                ..
            }) = offer
            else {
                return Err(AppError::InvalidState("缺少 V2 发起观测".into()));
            };
            remote_profile.sanitize();
            signal_with_permit(
                mux,
                Signal::TraversalV2Answer {
                    session_nonce: id,
                    cert_sha256: identity.cert_sha256,
                    profile: observed.profile.clone(),
                    direct_candidates: observed.v2_candidates.clone(),
                },
                &round_permit,
            )
            .await?;
            let plan = match receive(rx, id).await? {
                Signal::TraversalV2Plan { plan, .. } => plan,
                _ => return Err(AppError::InvalidState("缺少 V2 计划".into())),
            };
            plan.validate()
                .map_err(|reason| AppError::InvalidState(format!("对端计划无效：{reason}")))?;
            let expected = plan_traversal(&remote_profile, &observed.profile, 0);
            if plan.strategy != expected.strategy
                || plan.initiator_role != expected.initiator_role
                || plan.responder_role != expected.responder_role
            {
                return Err(AppError::InvalidState("对端计划与双方观测不匹配".into()));
            }
            let role = plan.role_for(false);
            let mode = strategy_to_mode(plan.strategy);
            let (sockets, actual, _guard) = self
                .allocate_sockets(
                    primary,
                    observed.ipv6_socket.take(),
                    Some(&plan),
                    role,
                    None,
                    resource_limit,
                )
                .await?;
            signal_with_permit(
                mux,
                Signal::TraversalV2Ready { session_nonce: id },
                &round_permit,
            )
            .await?;
            telemetry.strategy = Some(plan.strategy);
            telemetry.effective_sockets = actual as u16;
            let (direct, send, recv) = self
                .run_punch(
                    mux,
                    PunchV12Params {
                        id,
                        identity,
                        pin,
                        remote_profile,
                        remote_candidates: direct_candidates,
                        plan: Some(plan),
                        own_role: role,
                        mode,
                        legacy_remote_stride: None,
                        sockets,
                        initiator: false,
                    },
                    handshaking,
                )
                .await?;
            telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
            telemetry.outcome = "ok";
            return Ok((direct, send, recv, telemetry));
        }

        // 旧协议 FEAT_OOB_P2P_UPGRADE 兼容路径：Offer/Answer 内联模式，不支持 V2/V3 计划交换。
        let mut telemetry = V3RoundTelemetry {
            session_nonce: id,
            protocol_version: "v1",
            attempt_tier: failures.min(u8::MAX as usize) as u8,
            ..Default::default()
        };
        if initiator {
            let (remote_nat, remote_stride) =
                *self.remote_nat.lock().unwrap_or_else(|p| p.into_inner());
            let mode = crate::oob_punch_wire::round_punch_mode(
                &observed.probe,
                remote_nat,
                remote_stride,
                failures,
            );
            signal_with_permit(
                mux,
                Signal::Offer {
                    session_nonce: id,
                    nat_kind: observed.probe.topology.into(),
                    port_stride: observed.probe.port_stride,
                    cert_sha256: identity.cert_sha256,
                    direct_candidates: observed.legacy_candidates.clone(),
                    punch_mode: mode,
                },
                &round_permit,
            )
            .await?;
            let answer = receive(rx, id).await?;
            let Signal::Answer {
                cert_sha256: pin,
                direct_candidates,
                port_stride,
                punch_mode,
                nat_kind,
                ..
            } = answer
            else {
                return Err(AppError::InvalidState("升级应答阶段不匹配".into()));
            };
            if punch_mode != mode {
                return Err(AppError::InvalidState("升级应答模式不匹配".into()));
            }
            *self.remote_nat.lock().unwrap_or_else(|p| p.into_inner()) = (nat_kind, port_stride);
            signal_with_permit(mux, Signal::Ready { session_nonce: id }, &round_permit).await?;
            let (sockets, actual, _guard) = self
                .allocate_sockets(
                    primary,
                    observed.ipv6_socket.take(),
                    None,
                    PunchRole::Stable,
                    Some(mode),
                    resource_limit,
                )
                .await?;
            telemetry.effective_sockets = actual as u16;
            let (direct, send, recv) = self
                .run_punch(
                    mux,
                    PunchV12Params {
                        id,
                        identity,
                        pin,
                        remote_profile: NatProfile::default(),
                        remote_candidates: direct_candidates,
                        plan: None,
                        own_role: PunchRole::Stable,
                        mode,
                        legacy_remote_stride: port_stride,
                        sockets,
                        initiator: true,
                    },
                    handshaking,
                )
                .await?;
            telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
            telemetry.outcome = "ok";
            Ok((direct, send, recv, telemetry))
        } else {
            let Some(Signal::Offer {
                cert_sha256: pin,
                direct_candidates,
                port_stride,
                punch_mode: mode,
                ..
            }) = offer
            else {
                return Err(AppError::InvalidState("缺少升级发起消息".into()));
            };
            signal_with_permit(
                mux,
                Signal::Answer {
                    session_nonce: id,
                    nat_kind: observed.probe.topology.into(),
                    port_stride: observed.probe.port_stride,
                    cert_sha256: identity.cert_sha256,
                    direct_candidates: observed.legacy_candidates.clone(),
                    punch_mode: mode,
                },
                &round_permit,
            )
            .await?;
            if !matches!(receive(rx, id).await?, Signal::Ready { .. }) {
                return Err(AppError::InvalidState("缺少探测同步标记".into()));
            }
            let (sockets, actual, _guard) = self
                .allocate_sockets(
                    primary,
                    observed.ipv6_socket.take(),
                    None,
                    PunchRole::Stable,
                    Some(mode),
                    resource_limit,
                )
                .await?;
            telemetry.effective_sockets = actual as u16;
            let (direct, send, recv) = self
                .run_punch(
                    mux,
                    PunchV12Params {
                        id,
                        identity,
                        pin,
                        remote_profile: NatProfile::default(),
                        remote_candidates: direct_candidates,
                        plan: None,
                        own_role: PunchRole::Stable,
                        mode,
                        legacy_remote_stride: port_stride,
                        sockets,
                        initiator: false,
                    },
                    handshaking,
                )
                .await?;
            telemetry.duration_ms = round_start.elapsed().as_millis() as u64;
            telemetry.outcome = "ok";
            Ok((direct, send, recv, telemetry))
        }
    }
}
