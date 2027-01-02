//! 升级轮次上下文、遥测、V3 NAT 画像映射、直连候选构建与信令收发辅助。
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use nndesk_proto::{ControlMessage, P2pUpgradeMessage as Signal, PunchMode};
use nndesk_proto::{
    EffectiveTraversalPlanV3, EgressBehavior, EgressNatProfile, MAX_V3_EGRESS_PROFILES, NatProfile,
    NatProfileV3, PortAllocationV3, PunchRole, Reachability, TraversalPlan, TraversalResourceLimit,
    TraversalStrategy,
};
use nndesk_session_core::AppError;
use tokio::{net::UdpSocket, sync::mpsc};

use crate::{
    multiplexer_sidecar::SidecarMux,
    negotiated_traversal::{NegotiatedTraversal, RoundPermit},
    oob_quic_sidecar::EphemeralSidecarIdentity,
    stun::{
        StunEgressBehavior, StunPortAllocationV3, StunReachability, StunTopologyProbe,
        StunV3Evidence,
    },
};

pub(crate) struct RoundContext {
    pub local: String,
    pub remote: String,
    pub endpoint: Arc<crate::sync::FastRwLock<crate::endpoint::ActiveEndpointState>>,
    pub remote_nat: crate::sync::FastMutex<(nndesk_proto::NatTopologyKind, Option<i32>)>,
    pub loopback: bool,
}

/// V3 单轮结构化遥测记录：供升级状态机持久化查询与结构化日志输出。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct V3RoundTelemetry {
    pub session_nonce: u64,
    pub protocol_version: &'static str,
    pub strategy: Option<TraversalStrategy>,
    pub attempt_tier: u8,
    pub initiator_reserved_sockets: u16,
    pub responder_actual_sockets: u16,
    pub effective_sockets: u16,
    pub downgraded: bool,
    pub downgrade_reason: Option<String>,
    pub duration_ms: u64,
    pub outcome: &'static str,
}

/// 一轮升级请求必须携带绑定随机数和双边协议版本的有效许可。
pub(crate) struct EstablishParams {
    pub id: u64,
    pub failures: usize,
    pub offer: Option<Signal>,
    pub resource_limit: TraversalResourceLimit,
    pub round_permit: RoundPermit,
}

pub(crate) struct RoundEnvironment {
    pub(crate) ips: Vec<IpAddr>,
    pub(crate) excluded: std::collections::HashSet<IpAddr>,
    pub(crate) stun: Vec<SocketAddr>,
    pub(crate) rfc5780_sites: Vec<[SocketAddr; 2]>,
    pub(crate) ipv6_stun_targets: Vec<SocketAddr>,
    pub(crate) cached: StunTopologyProbe,
}

pub(crate) struct ObservedSocket {
    pub(crate) probe: StunTopologyProbe,
    pub(crate) profile: NatProfile,
    pub(crate) profile_v3: NatProfileV3,
    pub(crate) v2_candidates: Vec<String>,
    pub(crate) v3_candidates: Vec<String>,
    pub(crate) legacy_candidates: Vec<String>,
    pub(crate) ipv6_socket: Option<UdpSocket>,
}

/// Traversal V3 打洞与直连侧车建立所需的参数上下文。
pub(crate) struct PunchV3Params<'a> {
    pub(crate) id: u64,
    pub(crate) identity: EphemeralSidecarIdentity,
    pub(crate) pin: [u8; 32],
    pub(crate) remote_profile: NatProfileV3,
    pub(crate) remote_candidates: Vec<String>,
    pub(crate) effective: EffectiveTraversalPlanV3,
    pub(crate) own_role: PunchRole,
    pub(crate) mode: PunchMode,
    pub(crate) sockets: Vec<UdpSocket>,
    pub(crate) initiator: bool,
    pub(crate) round_permit: &'a RoundPermit,
}

/// Traversal V1/V2 打洞与直连侧车建立所需的参数上下文。
pub(crate) struct PunchV12Params {
    pub(crate) id: u64,
    pub(crate) identity: EphemeralSidecarIdentity,
    pub(crate) pin: [u8; 32],
    pub(crate) remote_profile: NatProfile,
    pub(crate) remote_candidates: Vec<String>,
    pub(crate) plan: Option<TraversalPlan>,
    pub(crate) own_role: PunchRole,
    pub(crate) mode: PunchMode,
    pub(crate) legacy_remote_stride: Option<i32>,
    pub(crate) sockets: Vec<UdpSocket>,
    pub(crate) initiator: bool,
}

/// 将传输层 `StunV3Evidence` 零损投影为领域层 `NatProfileV3`（保持 1:1 字段与判别值语义）。
pub(crate) fn stun_v3_evidence_to_nat_profile_v3(evidence: &StunV3Evidence) -> NatProfileV3 {
    let egress_behavior = match evidence.egress_behavior {
        StunEgressBehavior::Unknown => EgressBehavior::Unknown,
        StunEgressBehavior::SingleObserved => EgressBehavior::SingleObserved,
        StunEgressBehavior::MultipleObserved => EgressBehavior::MultipleObserved,
        StunEgressBehavior::DestinationDependent => EgressBehavior::DestinationDependent,
        StunEgressBehavior::TimeVarying => EgressBehavior::TimeVarying,
    };
    let map_reach = |r: StunReachability| match r {
        StunReachability::Unknown => Reachability::Unknown,
        StunReachability::Confirmed => Reachability::Confirmed,
        StunReachability::Unavailable => Reachability::Unavailable,
    };
    let egresses: Vec<EgressNatProfile> = evidence
        .egresses
        .iter()
        .take(MAX_V3_EGRESS_PROFILES)
        .map(|e| {
            let allocation = match e.allocation {
                StunPortAllocationV3::Unknown => PortAllocationV3::Unknown,
                StunPortAllocationV3::Preserved => PortAllocationV3::Preserved,
                StunPortAllocationV3::SequentialWindow {
                    min_step,
                    max_step,
                    median_step,
                    parity_mask,
                    sample_count,
                    confidence,
                } => PortAllocationV3::SequentialWindow {
                    min_step,
                    max_step,
                    median_step,
                    parity_mask,
                    sample_count,
                    confidence,
                },
                StunPortAllocationV3::Randomized => PortAllocationV3::Randomized,
            };
            EgressNatProfile {
                public_ip: e.public_ip,
                mapping: e.mapping,
                allocation,
                latest_port: e.latest_port,
                sample_count: e.sample_count,
                confidence: e.confidence,
            }
        })
        .collect();
    let preferred_egress = evidence
        .preferred_egress
        .filter(|&idx| usize::from(idx) < egresses.len());
    NatProfileV3 {
        generation: evidence.generation,
        global_mapping: evidence.global_mapping,
        filtering: evidence.filtering,
        egress_behavior,
        preferred_egress,
        egresses,
        ipv4_udp: map_reach(evidence.ipv4_udp),
        ipv6_udp: map_reach(evidence.ipv6_udp),
        confidence: evidence.confidence,
    }
}

/// 生成 V3 直接候选列表：严格禁止在 `!port_preserved` 时伪造投机性的 `(public_ip, local_port)` 候选。
pub(crate) fn build_v3_direct_candidates(
    probe: &StunTopologyProbe,
    local_ips: &[IpAddr],
    excluded: &std::collections::HashSet<IpAddr>,
    local_port: u16,
    loopback: bool,
) -> Vec<String> {
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for obs in &probe.observations {
        if !addrs.contains(&obs.mapped_addr) && !obs.mapped_addr.ip().is_unspecified() {
            addrs.push(obs.mapped_addr);
        }
    }
    for sample in &probe.samples {
        if !addrs.contains(&sample.mapped_addr) && !sample.mapped_addr.ip().is_unspecified() {
            addrs.push(sample.mapped_addr);
        }
    }
    if let Some(external) = probe.external_addr
        && !addrs.contains(&external)
        && !external.ip().is_unspecified()
    {
        addrs.push(external);
    }
    if loopback {
        addrs.push(SocketAddr::from(([127, 0, 0, 1], local_port)));
    }
    // 仅允许加入本机物理网卡 IPv4（LAN / 私网 / 测试环回）及端口保持场景下的公网 IP。
    for ip in local_ips {
        if ip.is_ipv4() && (!ip.is_loopback() || loopback) && !excluded.contains(ip) {
            let is_global = matches!(
                crate::stats::classify_ip_address_scope(*ip),
                crate::stats::IpAddressScope::GlobalUnicast
            );
            if is_global && !probe.port_preserved {
                // 关键修复：端口未保持时绝不伪造投机性的 `(public_ip, oob_local_port)` 候选！
                continue;
            }
            let addr = SocketAddr::new(*ip, local_port);
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
    }
    addrs
        .into_iter()
        .filter(|a| !a.ip().is_unspecified() && a.port() != 0)
        .map(|a| a.to_string())
        .collect()
}

/// 只为实际绑定的 IPv6 地址预留位置，纯 IPv4 轮次仍可用满线缆预算。
pub(crate) fn append_ipv6(candidates: &mut Vec<String>, ips: &[IpAddr], port: u16) {
    let ipv6: Vec<_> = ips
        .iter()
        .filter(|ip| ip.is_ipv6())
        .map(|ip| SocketAddr::new(*ip, port).to_string())
        .collect();
    let limit = nndesk_proto::MAX_P2P_UPGRADE_CANDIDATES;
    candidates.truncate(limit - ipv6.len().min(2));
    candidates.extend(ipv6);
    candidates.truncate(limit);
}

/// 始终通过原会话传递证书指纹与切换标记；若持有 `RoundPermit` 则在写锁内复核有效性。
pub(crate) async fn signal(mux: &SidecarMux, msg: Signal) -> Result<(), AppError> {
    mux.writer
        .write(ControlMessage::P2pUpgradeSignal(msg))
        .await
}

/// 每条升级信令都绑定必需的轮次许可；清理信令使用独立的 `signal` 路径。
pub(crate) async fn signal_with_permit(
    mux: &SidecarMux,
    msg: Signal,
    permit: &RoundPermit,
) -> Result<(), AppError> {
    if nonce(&msg) != permit.session_nonce() || !permit.is_valid() {
        return Err(AppError::Cancelled("信令与轮次许可不匹配".into()));
    }
    mux.writer
        .write_with_permit(ControlMessage::P2pUpgradeSignal(msg), permit.clone())
        .await
}

/// 发起帧版本必须与双边已发布的协商结果完全一致，不能由远端单独决定版本。
pub(crate) fn offer_matches(negotiated: NegotiatedTraversal, offer: &Signal) -> bool {
    matches!(
        (negotiated, offer),
        (NegotiatedTraversal::LegacyV1, Signal::Offer { .. })
            | (NegotiatedTraversal::V2, Signal::TraversalV2Offer { .. })
            | (NegotiatedTraversal::V3, Signal::TraversalV3Offer { .. })
    )
}

/// 所有阶段按随机轮号匹配，过期答复不能推动当前状态机。
pub(crate) fn nonce(msg: &Signal) -> u64 {
    match *msg {
        Signal::Offer { session_nonce, .. }
        | Signal::Answer { session_nonce, .. }
        | Signal::Ready { session_nonce }
        | Signal::DirectSwitchReady { session_nonce, .. }
        | Signal::Abort { session_nonce, .. }
        | Signal::ControlReceipt { session_nonce, .. }
        | Signal::ResumePrimary { session_nonce, .. }
        | Signal::TraversalV2Offer { session_nonce, .. }
        | Signal::TraversalV2Answer { session_nonce, .. }
        | Signal::TraversalV2Plan { session_nonce, .. }
        | Signal::TraversalV2Ready { session_nonce }
        | Signal::TraversalV3Offer { session_nonce, .. }
        | Signal::TraversalV3Answer { session_nonce, .. }
        | Signal::TraversalV3Plan { session_nonce, .. }
        | Signal::TraversalV3Ready { session_nonce, .. } => session_nonce,
    }
}

/// 单阶段有界等待，同轮 Abort 立即解除占用。
pub(crate) async fn receive(rx: &mut mpsc::Receiver<Signal>, id: u64) -> Result<Signal, AppError> {
    tokio::time::timeout(Duration::from_secs(6), async {
        while let Some(msg) = rx.recv().await {
            if nonce(&msg) == id {
                return match msg {
                    Signal::Abort { reason, .. } => Err(AppError::Transport(reason)),
                    other => Ok(other),
                };
            }
        }
        Err(AppError::Cancelled("信令泵已关闭".into()))
    })
    .await
    .map_err(|_| AppError::Timeout("等待升级信令".into()))?
}

pub(crate) fn strategy_to_mode(strategy: TraversalStrategy) -> PunchMode {
    match strategy {
        TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
            PunchMode::ConeDirect
        }
        TraversalStrategy::PredictableStride | TraversalStrategy::DualPredictable => {
            PunchMode::LinearStride
        }
        TraversalStrategy::AsymmetricBirthday => PunchMode::BirthdaySpray,
    }
}

/// 计算本轮额外绑定的打洞套接字数量（不含首个主套接字），不再限制 127，按桌面 160 / 移动 64 上限扩容。
pub(crate) fn desired_extra_sockets(plan: Option<&TraversalPlan>, role: PunchRole) -> usize {
    let Some(plan) = plan else {
        return 0;
    };
    let difficult_extra = if role == PunchRole::Difficult
        && matches!(
            plan.strategy,
            TraversalStrategy::AsymmetricBirthday | TraversalStrategy::PredictableStride
        ) {
        usize::from(plan.difficult_socket_count).saturating_sub(1)
    } else {
        0
    };
    let prediction_aux = usize::from(matches!(plan.strategy, TraversalStrategy::DualPredictable));
    difficult_extra + prediction_aux
}
