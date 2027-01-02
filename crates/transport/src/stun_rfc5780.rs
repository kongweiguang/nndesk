//! RFC 5780 过滤行为探测、海外矛盾复核、临时套接字步长辅测与 IPv6 UDP 可达性验证。
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    time::Duration,
};

use nndesk_domain::FilteringBehavior;
use tokio::net::UdpSocket;

use crate::{
    net_env::is_unusable_direct_ip,
    stun::{
        FALLBACK_OVERSEAS_STUN_SERVERS,
        MAX_EPHEMERAL_STRIDE_SOCKETS, STUN_ATTR_CHANGE_REQUEST, collect_round_on_socket,
        new_tx_id,
    },
    stun_wire::{
        ParsedStunBindingResponse, StunObservationSample, StunPortAllocationV3, StunReachability,
        build_stun_binding_request, build_stun_change_request, detect_sequential_window, is_valid_public_ipv6_mapping,
        parse_stun_binding_response, parse_stun_binding_response_full,
    },
    udp_socket::{bind_resilient_udp_socket, is_transient_udp_recv_error},
};

/// 可选异步海外矛盾补测：带显式网络代际标签，不阻塞主路径快速启动。
pub async fn probe_overseas_contradiction_check(
    socket: &UdpSocket,
    skip_ips: &[IpAddr],
    generation: u64,
    budget: Duration,
) -> (u64, Vec<StunObservationSample>) {
    let deadline = tokio::time::Instant::now() + budget;
    let outcome = collect_round_on_socket(
        socket,
        &FALLBACK_OVERSEAS_STUN_SERVERS,
        &[],
        skip_ips,
        skip_ips,
        deadline,
    )
    .await;
    (generation, outcome.samples)
}

/// 在**全新未污染**的临时 UDP 套接字上执行 RFC 5780 过滤行为探测，避免污染主打洞套接字。
pub async fn probe_rfc5780_on_fresh_socket(
    server_addrs: &[SocketAddr],
    budget: Duration,
) -> FilteringBehavior {
    let Some(first) = server_addrs.first() else {
        return FilteringBehavior::Unknown;
    };
    let bind_addr = if first.is_ipv6() {
        SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0))
    } else {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
    };
    let Ok(socket) = bind_resilient_udp_socket(bind_addr).await else {
        return FilteringBehavior::Unknown;
    };
    probe_rfc5780_filtering(&socket, server_addrs, budget).await
}

/// 在**未污染**套接字上向声明 `supports_rfc5780 = true` 的站点执行过滤行为探测。
///
/// 约束：
/// - 必须先于对备选端点的任何发包执行；
/// - 收到 `420 Unknown Attribute`（含 `0x0003`）时立即返回 `Unknown`，绝不触发重试风暴；
/// - 仅当主地址本身成功响应基线 Binding 且 `change-ip+port` 与 `change-port` 均超时时，才判为 `AddressPortDependent`。
pub async fn probe_rfc5780_filtering(
    socket: &UdpSocket,
    server_addrs: &[SocketAddr],
    budget: Duration,
) -> FilteringBehavior {
    let Some(&primary) = server_addrs.first() else {
        return FilteringBehavior::Unknown;
    };
    if budget.is_zero() {
        return FilteringBehavior::Unknown;
    }
    let deadline = tokio::time::Instant::now() + budget;
    let step_budget = (budget / 3).max(Duration::from_millis(80));

    // Step 1: 基线 Binding（确认服务端可达且支持 RFC 5780；不先联系备用 IP/端口以免打洞）。
    let base_tx = new_tx_id();
    let base_req = build_stun_binding_request(base_tx);
    if socket.send_to(&base_req, primary).await.is_err() {
        return FilteringBehavior::Unknown;
    }
    let base_deadline = (tokio::time::Instant::now() + step_budget).min(deadline);
    let mut buf = [0u8; 256];
    let baseline_ok = loop {
        match tokio::time::timeout_at(base_deadline, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) if src == primary => {
                if let Some(parsed) = parse_stun_binding_response_full(&buf[..len], &base_tx) {
                    break parsed.error_code.is_none() && parsed.mapped_addr.is_some();
                }
            }
            Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
            _ => break false,
        }
    };
    if !baseline_ok {
        return FilteringBehavior::Unknown;
    }

    // Step 2: Test II (change_ip = true, change_port = true)
    let tx2 = new_tx_id();
    let req2 = build_stun_change_request(tx2, true, true);
    if socket.send_to(&req2, primary).await.is_err() {
        return FilteringBehavior::Unknown;
    }
    let t2_deadline = (tokio::time::Instant::now() + step_budget).min(deadline);
    loop {
        match tokio::time::timeout_at(t2_deadline, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) => {
                let Some(parsed) = parse_stun_binding_response_full(&buf[..len], &tx2) else {
                    continue;
                };
                if is_unknown_change_request_error(&parsed) {
                    return FilteringBehavior::Unknown;
                }
                if parsed.error_code.is_none() {
                    let origin = parsed.response_origin.unwrap_or(src);
                    if origin.ip() != primary.ip() && origin.port() != primary.port() {
                        return FilteringBehavior::EndpointIndependent;
                    }
                    // 服务端无多 IP 却伪造同 IP 回包时绝不误判 EIF。
                    return FilteringBehavior::Unknown;
                }
            }
            Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
            _ => break,
        }
    }

    // Step 3: Test III (change_ip = false, change_port = true)
    let tx3 = new_tx_id();
    let req3 = build_stun_change_request(tx3, false, true);
    if socket.send_to(&req3, primary).await.is_err() {
        return FilteringBehavior::Unknown;
    }
    let t3_deadline = (tokio::time::Instant::now() + step_budget).min(deadline);
    loop {
        match tokio::time::timeout_at(t3_deadline, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) => {
                let Some(parsed) = parse_stun_binding_response_full(&buf[..len], &tx3) else {
                    continue;
                };
                if is_unknown_change_request_error(&parsed) {
                    return FilteringBehavior::Unknown;
                }
                if parsed.error_code.is_none() {
                    let origin = parsed.response_origin.unwrap_or(src);
                    if origin.ip() == primary.ip() && origin.port() != primary.port() {
                        return FilteringBehavior::AddressDependent;
                    }
                    return FilteringBehavior::Unknown;
                }
            }
            Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
            _ => return FilteringBehavior::AddressPortDependent,
        }
    }
}

/// 检查响应是否为 `420 Unknown Attribute` 且包含 `CHANGE-REQUEST (0x0003)`。
fn is_unknown_change_request_error(parsed: &ParsedStunBindingResponse) -> bool {
    if parsed.error_code != Some(420) {
        return false;
    }
    parsed.unknown_attr_count == 0
        || parsed.unknown_attributes[..parsed.unknown_attr_count]
            .contains(&STUN_ATTR_CHANGE_REQUEST)
}

/// 使用有界临时 UDP 套接字（最多 5 个，默认 3 个、间隔 ~5ms）采样抖动步长，不污染主打洞套接字。
pub async fn probe_jittered_stride_on_ephemeral_sockets(
    target: SocketAddr,
    socket_count: usize,
    spacing: Duration,
    budget: Duration,
) -> Option<StunPortAllocationV3> {
    let count = socket_count.clamp(2, MAX_EPHEMERAL_STRIDE_SOCKETS);
    let bind_addr = if target.is_ipv6() {
        SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0))
    } else {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
    };
    let deadline = tokio::time::Instant::now() + budget;
    let mut ports = Vec::with_capacity(count);
    let mut buf = [0u8; 128];

    for idx in 0..count {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        if idx > 0 && !spacing.is_zero() {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(spacing.min(rem)).await;
        }
        let Ok(sock) = bind_resilient_udp_socket(bind_addr).await else {
            continue;
        };
        let tx = new_tx_id();
        if sock
            .send_to(&build_stun_binding_request(tx), target)
            .await
            .is_err()
        {
            continue;
        }
        let per_sock_deadline =
            (tokio::time::Instant::now() + Duration::from_millis(80)).min(deadline);
        while tokio::time::Instant::now() < per_sock_deadline {
            match tokio::time::timeout_at(per_sock_deadline, sock.recv_from(&mut buf)).await {
                Ok(Ok((len, src))) if src == target => {
                    if let Some(mapped) = parse_stun_binding_response(&buf[..len], &tx)
                        && mapped.port() != 0
                    {
                        ports.push(mapped.port());
                        break;
                    }
                }
                Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
                _ => break,
            }
        }
    }
    detect_sequential_window(&ports)
}

/// 验证真实公网 IPv6 UDP 可达性：必须收到有效公网 IPv6 STUN 响应才返回 `Confirmed`。
pub async fn check_ipv6_udp_reachability(
    stun_v6_targets: &[SocketAddr],
    budget: Duration,
) -> StunReachability {
    let targets: Vec<SocketAddr> = stun_v6_targets
        .iter()
        .copied()
        .filter(|addr| addr.is_ipv6() && addr.port() != 0 && !is_unusable_direct_ip(addr.ip()))
        .take(2)
        .collect();
    if targets.is_empty() || budget.is_zero() {
        return StunReachability::Unknown;
    }
    let socket = match bind_resilient_udp_socket(SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::UNSPECIFIED,
        0,
        0,
        0,
    )))
    .await
    {
        Ok(sock) => sock,
        Err(_) => return StunReachability::Unavailable,
    };
    let deadline = tokio::time::Instant::now() + budget;
    let mut sent = Vec::with_capacity(targets.len());
    let mut saw_unreachable = false;
    for target in targets {
        let tx = new_tx_id();
        match socket
            .send_to(&build_stun_binding_request(tx), target)
            .await
        {
            Ok(_) => sent.push((target, tx)),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NetworkUnreachable
                        | std::io::ErrorKind::HostUnreachable
                        | std::io::ErrorKind::AddrNotAvailable
                ) =>
            {
                saw_unreachable = true;
            }
            Err(_) => {}
        }
    }
    if sent.is_empty() {
        return if saw_unreachable {
            StunReachability::Unavailable
        } else {
            StunReachability::Unknown
        };
    }
    let mut buf = [0u8; 256];
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) => {
                for (target, tx) in &sent {
                    if *target == src
                        && let Some(mapped) = parse_stun_binding_response(&buf[..len], tx)
                        && is_valid_public_ipv6_mapping(mapped)
                    {
                        return StunReachability::Confirmed;
                    }
                }
            }
            Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
            _ => break,
        }
    }
    StunReachability::Unknown
}

