//! RFC 5389 / RFC 5780 国内优先的 STUN 公网映射与 NAT 拓扑异步探测引擎。
//!
//! 设计原因与关键约束（NAT Traversal V3）：
//! - **settling 与重传闭环协同**：`SECOND_OBSERVATION_SETTLE_BUDGET (110ms)` 按**不同 `server_ip` 数**触发，
//!   而非总回包条数（同 IP `:3478/:3479` 不得提前截断）；若尚有未响应的不同服务器 IP 且 180ms 重传尚未发出，
//!   settling 会自动衔接重传窗口与共享 `phase_deadline`；
//! - **按逻辑事务 ID 去重重传**，同时保持原始发包顺序用于步长分析；
//! - **RFC 5780 过滤探测隔离**：仅对显式宣告 `supports_rfc5780 = true` 的站点执行，且必须在**未污染**的
//!   套接字上、访问备用端点之前发送；遇到 `420 Unknown Attribute` 立即判定不支持并停止重试；
//! - **带抖动步长辅测**：主探测判定非 EIM 时，可选用有界临时套接字（3 个，间隔 ~5ms）采样分配窗口，不污染主套接字；
//! - **真实 IPv6 可达性验证**：绝不因 `bind([::]:0)` 成功就标 `ipv6_udp = Confirmed`，必须收到真实公网 IPv6 STUN 响应。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use nndesk_domain::{FilteringBehavior, MappingBehavior};
use tokio::net::UdpSocket;
use tracing::{debug, info};

use crate::udp_socket::bind_resilient_udp_socket;

pub use crate::stun_wire::{
    MAX_STUN_EGRESS_SUMMARIES, ParsedStunBindingResponse, StunEgressBehavior,
    StunEgressObservation, StunNatProbeResult, StunNatTopology, StunObservationSample,
    StunPortAllocationV3, StunReachability, StunServerObservation, StunTopologyProbe,
    StunV3Evidence, build_stun_binding_request, build_stun_change_request, classify_stun_samples,
    classify_stun_samples_with_generation, classify_stun_topology,
    classify_stun_topology_with_reachability, parse_stun_binding_response,
    parse_stun_binding_response_full, select_cone_external_addr,
};

/// 国内节点用于采集同一路由策略下的映射。
pub const DEFAULT_DOMESTIC_STUN_SERVERS: [&str; 2] =
    ["stun.miwifi.com:3478", "stun.chat.bilibili.com:3478"];
/// 海外多厂商独立任播 STUN 节点池（Cloudflare / Google / Twilio）。
pub const FALLBACK_OVERSEAS_STUN_SERVERS: [&str; 3] = [
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
    "global.stun.twilio.com:3478",
];
/// 主探测、海外回退与可选单次 TCP 确认共享的总预算，安全低于移动端 `2_400ms` 诊断超时。
pub const OVERALL_STUN_PROBE_BUDGET: Duration = Duration::from_millis(1_850);

pub(crate) const DEFAULT_STUN_DNS_BUDGET: Duration = Duration::from_millis(260);
pub(crate) const DEFAULT_STUN_PROBE_BUDGET: Duration = Duration::from_millis(520);
pub(crate) const STUN_RETRY_INTERVAL: Duration = Duration::from_millis(180);
const SECOND_OBSERVATION_SETTLE_BUDGET: Duration = Duration::from_millis(110);
pub(crate) const DEFAULT_WAN_TCP_CHECK_BUDGET: Duration = Duration::from_millis(300);
pub(crate) const MAX_EPHEMERAL_STRIDE_SOCKETS: usize = 5;
pub(crate) const STUN_ATTR_CHANGE_REQUEST: u16 = 0x0003;

/// V3 套接字观测的可选输入配置（供 `RoundContext::observe()` 直接构造调用）。
#[derive(Clone, Debug, Default)]
pub struct ObserveSocketV3Options {
    pub generation: u64,
    pub extra_stun_addrs: Vec<SocketAddr>,
    /// 仅包含明确宣告 `supports_rfc5780 == true` 的同地址族双端口地址对。
    pub rfc5780_sites: Vec<[SocketAddr; 2]>,
    /// 可选 IPv6 STUN 探测目标；为空时 `ipv6_udp` 诚实保持 `Unknown`。
    pub ipv6_stun_targets: Vec<SocketAddr>,
    /// 主探测判定非 EIM 时，是否启动 3 个临时套接字（~5ms 间隔）采样带抖动递增窗口。
    pub enable_stride_probe: bool,
    /// 可选共享总预算覆盖；默认 `OVERALL_STUN_PROBE_BUDGET`。
    pub overall_budget: Option<Duration>,
}

/// V3 套接字观测完整返回值。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StunSocketObservationV3 {
    pub probe: StunTopologyProbe,
    pub evidence: StunV3Evidence,
    pub samples: Vec<StunObservationSample>,
}

/// 单轮 STUN 探测采集到的原始证据，供跨轮合并后再统一判定拓扑。
pub(crate) struct RoundOutcome {
    pub(crate) samples: Vec<StunObservationSample>,
    pub(crate) queried_ips: Vec<IpAddr>,
    pub(crate) real_public_ips: Vec<IpAddr>,
    pub(crate) had_non_public_response: bool,
}

/// 已发送逻辑事务的跟踪元数据（重传复用 `logical_tx_id`，保持原始 `send_order`）。
pub(crate) struct SentProbe {
    pub(crate) target: SocketAddr,
    pub(crate) logical_tx_id: [u8; 12],
    pub(crate) send_order: usize,
    pub(crate) sent_at: tokio::time::Instant,
    pub(crate) retried: bool,
}

/// 统计当前样本中已获得的**不同 `server_ip`** 数量（同 IP 双端口只算 1 个）。
pub(crate) fn count_distinct_server_ips(
    existing_distinct_ips: &[IpAddr],
    round_samples: &[Option<StunObservationSample>],
) -> usize {
    let mut distinct: HashSet<IpAddr> = existing_distinct_ips.iter().copied().collect();
    for sample in round_samples.iter().flatten() {
        distinct.insert(sample.server_addr.ip());
    }
    distinct.len()
}

/// 协同计算 settling 截止时间，避免 110ms settling 提前杀死尚未发出的 180ms 重传。
///
/// 约束：
/// - 只有跨轮累计的**不同 `server_ip`** 达到 2 个及以上才进入 settling；
/// - 若尚有未响应的不同服务器 IP 且重传未发出，则将 settling 起点推迟到重传时刻后，
///   同时严格受限于共享 `recv_deadline`。
pub(crate) fn compute_settle_deadline(
    now: tokio::time::Instant,
    distinct_server_ip_count: usize,
    has_pending_distinct_ip: bool,
    retry_at: Option<tokio::time::Instant>,
    recv_deadline: tokio::time::Instant,
) -> Option<tokio::time::Instant> {
    if distinct_server_ip_count < 2 {
        return None;
    }
    let anchor = if has_pending_distinct_ip {
        match retry_at {
            Some(at) if at > now && at < recv_deadline => at,
            _ => now,
        }
    } else {
        now
    };
    Some((anchor + SECOND_OBSERVATION_SETTLE_BUDGET).min(recv_deadline))
}

/// 直接在调用方已绑定且持续持有的 `UdpSocket` 上向异源 STUN 节点并发发起探测（零 `drop`、零重绑）。
pub async fn probe_stun_on_socket(socket: &UdpSocket, servers: &[&str]) -> StunTopologyProbe {
    probe_stun_on_socket_with_extra(socket, servers, &[]).await
}

/// 在存活 `UdpSocket` 上执行异源 STUN 探测，并允许显式注入 TCP 可达性确认目标。
pub async fn probe_stun_on_socket_with_tcp_targets(
    socket: &UdpSocket,
    servers: &[&str],
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
    probe_round(socket, servers, &[], custom_tcp_targets).await
}

/// 在指定套接字上优先发送自建端口探测，域名解析与这些事务并发执行。
pub async fn probe_stun_on_socket_with_extra(
    socket: &UdpSocket,
    servers: &[&str],
    extra_stun_addrs: &[SocketAddr],
) -> StunTopologyProbe {
    probe_round(socket, servers, extra_stun_addrs, None).await
}

/// V3 统一观测入口：执行可选隔离 RFC 5780 过滤探测、主/回退 STUN 观测、非 EIM 抖动步长辅测及真实 IPv6 探测。
pub async fn observe_socket_v3(
    socket: &UdpSocket,
    options: &ObserveSocketV3Options,
) -> StunSocketObservationV3 {
    let budget = options.overall_budget.unwrap_or(OVERALL_STUN_PROBE_BUDGET);

    // 1) RFC 5780 过滤探测必须在未污染套接字上、探测备选端点之前执行。
    let filtering = if let Some(site_pair) = options.rfc5780_sites.first() {
        let filter_budget = budget.min(Duration::from_millis(450));
        probe_rfc5780_on_fresh_socket(site_pair, filter_budget).await
    } else {
        FilteringBehavior::Unknown
    };

    // 2) 主打洞套接字原位双阶段观测（保留目的端口、发包顺序与多出口证据）。
    let mut probe = probe_routes_with_budget(
        socket,
        &DEFAULT_DOMESTIC_STUN_SERVERS,
        &options.extra_stun_addrs,
        &FALLBACK_OVERSEAS_STUN_SERVERS,
        budget,
        None,
    )
    .await;

    probe.filtering = filtering;
    probe.v3_evidence.filtering = filtering;
    probe.v3_evidence.generation = options.generation;

    // 3) 若主探测发现非 EIM 且允许辅测，在有界临时套接字（3 个，~5ms 间隔）上补充抖动步长采样，不污染主套接字。
    if options.enable_stride_probe
        && probe.v3_evidence.global_mapping != MappingBehavior::EndpointIndependent
        && let Some(target) = probe.samples.first().map(|s| s.server_addr)
        && target.port() != 0
        && let Some(window) = probe_jittered_stride_on_ephemeral_sockets(
            target,
            3,
            Duration::from_millis(5),
            Duration::from_millis(250),
        )
        .await
        && let Some(egress_idx) = probe
            .v3_evidence
            .preferred_egress
            .map(usize::from)
            .filter(|&idx| idx < probe.v3_evidence.egresses.len())
        && !matches!(
            probe.v3_evidence.egresses[egress_idx].allocation,
            StunPortAllocationV3::SequentialWindow { .. }
        )
    {
        probe.v3_evidence.egresses[egress_idx].allocation = window;
    }

    // 4) 真实 IPv6 UDP 可达性验证：绝不因 bind([::]:0) 成功就标记 Confirmed。
    let ipv6_udp = if options.ipv6_stun_targets.is_empty() {
        StunReachability::Unknown
    } else {
        check_ipv6_udp_reachability(&options.ipv6_stun_targets, Duration::from_millis(320)).await
    };
    probe.v3_evidence.ipv6_udp = ipv6_udp;

    let samples = probe.samples.clone();
    let evidence = probe.v3_evidence.clone();
    StunSocketObservationV3 {
        probe,
        evidence,
        samples,
    }
}

pub use crate::stun_rfc5780::{
    check_ipv6_udp_reachability, probe_jittered_stride_on_ephemeral_sockets,
    probe_overseas_contradiction_check, probe_rfc5780_filtering, probe_rfc5780_on_fresh_socket,
};
pub(crate) use crate::stun_round::{
    build_default_wan_tcp_targets, collect_round_on_socket, confirm_wan_tcp_reachable, new_tx_id,
    probe_round, unknown_probe,
};

/// 两阶段共用同一源端口：首轮已**无矛盾**收敛（`Cone`/`Symmetric`）立即返回；
/// 首轮仍为 `Unknown` 时向多厂商海外池回退并合并异源证据，末尾至多执行一次 TCP 确认。
pub(crate) async fn probe_preferred_routes(
    socket: &UdpSocket,
    extra_stun_addrs: &[SocketAddr],
) -> StunTopologyProbe {
    probe_routes(
        socket,
        &DEFAULT_DOMESTIC_STUN_SERVERS,
        extra_stun_addrs,
        &FALLBACK_OVERSEAS_STUN_SERVERS,
    )
    .await
}

/// 注入两组 STUN 路由，以便在同一真实套接字上验证海外回退、跨轮合并与总预算收敛。
async fn probe_routes(
    socket: &UdpSocket,
    domestic: &[&str],
    extra_stun_addrs: &[SocketAddr],
    overseas: &[&str],
) -> StunTopologyProbe {
    probe_routes_with_budget(
        socket,
        domestic,
        extra_stun_addrs,
        overseas,
        OVERALL_STUN_PROBE_BUDGET,
        None,
    )
    .await
}

/// 在共享总截止时间内执行主探测 + 条件海外回退 + 至多一次 TCP 可达性确认。
pub(crate) async fn probe_routes_with_budget(
    socket: &UdpSocket,
    domestic: &[&str],
    extra_stun_addrs: &[SocketAddr],
    overseas: &[&str],
    overall_budget: Duration,
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
    let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    let overall_deadline = tokio::time::Instant::now() + overall_budget;
    let primary = collect_round_on_socket(
        socket,
        domestic,
        extra_stun_addrs,
        &[],
        &[],
        overall_deadline,
    )
    .await;

    let primary_report = classify_stun_samples(local_port, &primary.samples);
    if primary_report.topology != StunNatTopology::Unknown {
        debug!(
            local_port,
            topology = primary_report.topology.as_code(),
            external_addr = ?primary_report.external_addr,
            observation_count = primary_report.observations.len(),
            "STUN 首轮探测已收敛，跳过海外回退"
        );
        return primary_report;
    }

    let (merged_samples, had_non_public_response, all_real_public_ips) = if overseas.is_empty() {
        (
            primary.samples,
            primary.had_non_public_response,
            primary.real_public_ips,
        )
    } else {
        let now = tokio::time::Instant::now();
        let tcp_reserve = if primary.had_non_public_response {
            Duration::ZERO
        } else {
            DEFAULT_WAN_TCP_CHECK_BUDGET.min(overall_budget)
        };
        let phase2_deadline = overall_deadline
            .checked_sub(tcp_reserve)
            .unwrap_or(now)
            .max(now);
        if phase2_deadline > now {
            let mut primary_distinct_ips: Vec<IpAddr> = Vec::new();
            for s in &primary.samples {
                let ip = s.server_addr.ip();
                if !primary_distinct_ips.contains(&ip) {
                    primary_distinct_ips.push(ip);
                }
            }
            let fallback = collect_round_on_socket(
                socket,
                overseas,
                &[],
                &primary.queried_ips,
                &primary_distinct_ips,
                phase2_deadline,
            )
            .await;
            (
                merge_stun_samples(primary.samples, fallback.samples),
                primary.had_non_public_response || fallback.had_non_public_response,
                merge_unique_ips(primary.real_public_ips, fallback.real_public_ips),
            )
        } else {
            (
                primary.samples,
                primary.had_non_public_response,
                primary.real_public_ips,
            )
        }
    };

    let tcp_budget = overall_deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(DEFAULT_WAN_TCP_CHECK_BUDGET);
    let report = finalize_probe_samples(
        local_port,
        merged_samples,
        had_non_public_response,
        &all_real_public_ips,
        custom_tcp_targets,
        tcp_budget,
    )
    .await;

    debug!(
        local_port,
        topology = report.topology.as_code(),
        external_addr = ?report.external_addr,
        observation_count = report.observations.len(),
        "STUN 两阶段拓扑探测完成"
    );
    report
}

/// 合并两轮样本：保留原始先后顺序并按逻辑事务 ID 与 `(server_addr, mapped_addr)` 去重。
fn merge_stun_samples(
    mut primary: Vec<StunObservationSample>,
    fallback: Vec<StunObservationSample>,
) -> Vec<StunObservationSample> {
    let mut next_order = primary
        .iter()
        .map(|s| s.send_order)
        .max()
        .map_or(0, |m| m + 1);
    for mut sample in fallback {
        let dup_tx = sample.logical_tx_id != [0u8; 12]
            && primary
                .iter()
                .any(|existing| existing.logical_tx_id == sample.logical_tx_id);
        let dup_pair = primary.iter().any(|existing| {
            existing.server_addr == sample.server_addr && existing.mapped_addr == sample.mapped_addr
        });
        if !dup_tx && !dup_pair {
            sample.send_order = next_order;
            next_order += 1;
            primary.push(sample);
        }
    }
    primary
}

/// 合并两轮已发包的真实公网 STUN IP 列表并保持去重。
fn merge_unique_ips(mut primary: Vec<IpAddr>, fallback: Vec<IpAddr>) -> Vec<IpAddr> {
    for ip in fallback {
        if !primary.contains(&ip) {
            primary.push(ip);
        }
    }
    primary
}

/// 基于完整样本、非公网回包标记与至多一次 TCP 确认生成最终报告。
pub(crate) async fn finalize_probe_samples(
    local_port: u16,
    samples: Vec<StunObservationSample>,
    had_non_public_response: bool,
    real_public_ips: &[IpAddr],
    custom_tcp_targets: Option<&[SocketAddr]>,
    tcp_budget: Duration,
) -> StunTopologyProbe {
    if !samples.is_empty() {
        return classify_stun_samples(local_port, &samples);
    }
    if had_non_public_response || real_public_ips.is_empty() {
        return unknown_probe(local_port);
    }
    let wan_tcp_ok = match custom_tcp_targets {
        Some(targets) => confirm_wan_tcp_reachable(targets, tcp_budget).await,
        None => {
            let default_targets = build_default_wan_tcp_targets(real_public_ips);
            confirm_wan_tcp_reachable(&default_targets, tcp_budget).await
        }
    };
    classify_stun_topology_with_reachability(local_port, &[], real_public_ips.len(), wan_tcp_ok)
}


/// 使用独立临时 UDP 套接字向给定异源 STUN 列表探测本机 NAT 拓扑。
pub async fn probe_stun_topology_with_servers(servers: &[&str]) -> StunTopologyProbe {
    let Ok(socket) =
        bind_resilient_udp_socket(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into()).await
    else {
        return StunTopologyProbe::default();
    };
    probe_stun_on_socket(&socket, servers).await
}

/// 诊断与端点绑定共用国内优先策略。
pub async fn probe_stun_topology() -> StunTopologyProbe {
    probe_stun_holding_socket_with_custom(&[])
        .await
        .map(|(_, probe)| probe)
        .unwrap_or_default()
}

/// 绑定 IPv4 UDP 套接字执行国内优先探测并连同存活套接字一并返回，消除端口抢占窗口。
pub async fn probe_stun_holding_socket_with_custom(
    extra_stun_addrs: &[SocketAddr],
) -> Option<(UdpSocket, StunTopologyProbe)> {
    let socket = bind_resilient_udp_socket(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
        .await
        .ok()?;
    let probe = probe_preferred_routes(&socket, extra_stun_addrs).await;
    if probe.local_port == 0 {
        return None;
    }
    Some((socket, probe))
}

/// 复用国内优先策略，向旧调用方提供可在原端口使用的锥形映射。
pub async fn probe_domestic_stun_mapping() -> Option<StunNatProbeResult> {
    let report = probe_stun_topology().await;
    let result = report.to_cone_probe_result();
    if let Some(ref res) = result {
        info!(
            local_port = res.local_port,
            external_addr = %res.external_addr,
            confirmed_cone = res.confirmed_cone,
            "STUN 获得锥形 NAT 公网直连候选"
        );
    }
    result
}

#[cfg(test)]
mod tests;
