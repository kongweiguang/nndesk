//! STUN 单轮并发收发循环、重传 settling 窗口与公网 TCP 可达性确认。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tracing::debug;
use uuid::Uuid;

use crate::{
    net_env::is_unusable_direct_ip,
    stun::{
        DEFAULT_STUN_DNS_BUDGET, DEFAULT_STUN_PROBE_BUDGET, DEFAULT_WAN_TCP_CHECK_BUDGET,
        RoundOutcome, STUN_RETRY_INTERVAL, SentProbe, compute_settle_deadline,
        count_distinct_server_ips, finalize_probe_samples,
    },
    stun_wire::{
        StunObservationSample, StunTopologyProbe, build_stun_binding_request,
        is_valid_public_ipv4_mapping, parse_stun_binding_response_full,
    },
    udp_socket::is_transient_udp_recv_error,
};

pub(crate) fn new_tx_id() -> [u8; 12] {
    let mut tx_id = [0u8; 12];
    tx_id.copy_from_slice(&Uuid::new_v4().as_bytes()[..12]);
    tx_id
}

/// 一次成功发送对应一条独立逻辑事务；受截止时间约束，避免阻塞发送突破阶段总预算。
async fn send_probe(
    socket: &UdpSocket,
    target: SocketAddr,
    deadline: tokio::time::Instant,
    sent: &mut Vec<SentProbe>,
) {
    if tokio::time::Instant::now() >= deadline {
        return;
    }
    let tx_id = new_tx_id();
    let send_order = sent.len();
    if matches!(
        tokio::time::timeout_at(
            deadline,
            socket.send_to(&build_stun_binding_request(tx_id), target),
        )
        .await,
        Ok(Ok(_))
    ) {
        sent.push(SentProbe {
            target,
            logical_tx_id: tx_id,
            send_order,
            sent_at: tokio::time::Instant::now(),
            retried: false,
        });
    }
}

/// 单轮显式服务器列表探测：采集完整样本并按需执行末尾 TCP 确认。
pub(crate) async fn probe_round(
    socket: &UdpSocket,
    servers: &[&str],
    extra_stun_addrs: &[SocketAddr],
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
    let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    let phase_deadline =
        tokio::time::Instant::now() + DEFAULT_STUN_DNS_BUDGET + DEFAULT_STUN_PROBE_BUDGET;
    let outcome =
        collect_round_on_socket(socket, servers, extra_stun_addrs, &[], &[], phase_deadline).await;
    let report = finalize_probe_samples(
        local_port,
        outcome.samples,
        outcome.had_non_public_response,
        &outcome.real_public_ips,
        custom_tcp_targets,
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;

    debug!(
        local_port,
        topology = report.topology.as_code(),
        external_addr = ?report.external_addr,
        observation_count = report.observations.len(),
        "STUN 拓扑探测完成"
    );
    report
}

/// 在给定套接字与截止时间内执行单轮 DNS 解析、发包、单次 180ms 重传与按**不同 `server_ip`** 计数的 settling。
pub(crate) async fn collect_round_on_socket(
    socket: &UdpSocket,
    servers: &[&str],
    extra_stun_addrs: &[SocketAddr],
    skip_ips: &[IpAddr],
    existing_distinct_ips: &[IpAddr],
    phase_deadline: tokio::time::Instant,
) -> RoundOutcome {
    let mut dns_tasks = tokio::task::JoinSet::new();
    for &host in servers {
        let owned = host.to_owned();
        dns_tasks.spawn(async move {
            lookup_host(owned).await.ok().and_then(|addrs| {
                addrs
                    .into_iter()
                    .find(|sa| sa.is_ipv4() && !is_unusable_direct_ip(sa.ip()))
            })
        });
    }

    let dns_deadline = (tokio::time::Instant::now() + DEFAULT_STUN_DNS_BUDGET).min(phase_deadline);
    let mut sent_targets: Vec<SentProbe> =
        Vec::with_capacity(servers.len() + extra_stun_addrs.len());
    for &target in extra_stun_addrs {
        if tokio::time::Instant::now() >= dns_deadline {
            break;
        }
        if target.is_ipv4()
            && target.port() != 0
            && !is_unusable_direct_ip(target.ip())
            && !sent_targets.iter().any(|p| p.target == target)
        {
            send_probe(socket, target, dns_deadline, &mut sent_targets).await;
        }
    }
    while !dns_tasks.is_empty() {
        let remaining = dns_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, dns_tasks.join_next()).await {
            Ok(Some(Ok(Some(target)))) => {
                if skip_ips.contains(&target.ip())
                    || sent_targets
                        .iter()
                        .any(|existing| existing.target.ip() == target.ip())
                {
                    continue;
                }
                send_probe(socket, target, dns_deadline, &mut sent_targets).await;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    dns_tasks.abort_all();

    if sent_targets.is_empty() {
        return RoundOutcome {
            samples: Vec::new(),
            queried_ips: Vec::new(),
            real_public_ips: Vec::new(),
            had_non_public_response: false,
        };
    }

    let mut queried_ips = Vec::with_capacity(sent_targets.len());
    let mut real_public_ips = Vec::with_capacity(sent_targets.len());
    for probe in &sent_targets {
        let ip = probe.target.ip();
        if !queried_ips.contains(&ip) {
            queried_ips.push(ip);
        }
        if is_valid_public_ipv4_mapping(SocketAddr::new(ip, 3478)) && !real_public_ips.contains(&ip)
        {
            real_public_ips.push(ip);
        }
    }

    let mut ordered: Vec<Option<StunObservationSample>> = vec![None; sent_targets.len()];
    let mut seen_tx_ids: HashSet<[u8; 12]> = HashSet::with_capacity(sent_targets.len());
    let mut had_non_public_response = false;
    let recv_deadline =
        (tokio::time::Instant::now() + DEFAULT_STUN_PROBE_BUDGET).min(phase_deadline);
    let mut settle_deadline: Option<tokio::time::Instant> = None;
    let mut buf = [0u8; 256];

    while seen_tx_ids.len() < sent_targets.len() {
        let now = tokio::time::Instant::now();
        // 计算最早尚未触发的 180ms 重传时刻，确保重传不会被 110ms settling 截断。
        let next_retry_at = sent_targets
            .iter()
            .filter(|p| !p.retried && !seen_tx_ids.contains(&p.logical_tx_id))
            .map(|p| p.sent_at + STUN_RETRY_INTERVAL)
            .min()
            .filter(|&at| at < recv_deadline);

        let mut active_deadline = match settle_deadline {
            Some(d) if d < recv_deadline => d,
            _ => recv_deadline,
        };
        if let Some(retry_at) = next_retry_at
            && retry_at < active_deadline
        {
            active_deadline = retry_at;
        }
        if now >= active_deadline {
            if let Some(retry_at) = next_retry_at
                && now >= retry_at
                && now < recv_deadline
            {
                // 复用同一个逻辑事务 ID 重传，保持原始发包顺序不变。
                for p in &mut sent_targets {
                    if !p.retried
                        && !seen_tx_ids.contains(&p.logical_tx_id)
                        && p.sent_at + STUN_RETRY_INTERVAL <= now
                    {
                        p.retried = true;
                        let _ = socket
                            .send_to(&build_stun_binding_request(p.logical_tx_id), p.target)
                            .await;
                    }
                }
                continue;
            }
            break;
        }

        let (len, source) =
            match tokio::time::timeout_at(active_deadline, socket.recv_from(&mut buf)).await {
                Ok(Ok(packet)) => packet,
                Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
                Err(_) => {
                    // 若本次超时命中重传时刻则立即重传，否则结束采集。
                    let after = tokio::time::Instant::now();
                    let mut did_retry = false;
                    for p in &mut sent_targets {
                        if !p.retried
                            && !seen_tx_ids.contains(&p.logical_tx_id)
                            && p.sent_at + STUN_RETRY_INTERVAL <= after
                            && after < recv_deadline
                        {
                            p.retried = true;
                            did_retry = true;
                            let _ = socket
                                .send_to(&build_stun_binding_request(p.logical_tx_id), p.target)
                                .await;
                        }
                    }
                    if did_retry {
                        continue;
                    }
                    break;
                }
                _ => break,
            };

        let packet = &buf[..len];
        for (index, sent) in sent_targets.iter().enumerate() {
            if sent.target != source || seen_tx_ids.contains(&sent.logical_tx_id) {
                continue;
            }
            if let Some(parsed) = parse_stun_binding_response_full(packet, &sent.logical_tx_id)
                && parsed.error_code.is_none()
                && let Some(mapped) = parsed.mapped_addr
            {
                seen_tx_ids.insert(sent.logical_tx_id);
                if is_valid_public_ipv4_mapping(mapped) {
                    let rtt_ms = sent.sent_at.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    ordered[index] = Some(StunObservationSample {
                        server_addr: sent.target,
                        logical_tx_id: sent.logical_tx_id,
                        send_order: sent.send_order,
                        response_origin: parsed.response_origin,
                        other_addr: parsed.other_addr,
                        mapped_addr: mapped,
                        rtt_ms,
                    });
                    // 按不同 server_ip 计数，并协同未完成重传时间窗。
                    let distinct_count = count_distinct_server_ips(existing_distinct_ips, &ordered);
                    let mut answered_ips: HashSet<IpAddr> =
                        existing_distinct_ips.iter().copied().collect();
                    for s in ordered.iter().flatten() {
                        answered_ips.insert(s.server_addr.ip());
                    }
                    let has_pending_distinct_ip = sent_targets.iter().any(|p| {
                        !seen_tx_ids.contains(&p.logical_tx_id)
                            && !answered_ips.contains(&p.target.ip())
                    });
                    let retry_at = sent_targets
                        .iter()
                        .filter(|p| {
                            !p.retried
                                && !seen_tx_ids.contains(&p.logical_tx_id)
                                && !answered_ips.contains(&p.target.ip())
                        })
                        .map(|p| p.sent_at + STUN_RETRY_INTERVAL)
                        .min();
                    if settle_deadline.is_none() {
                        settle_deadline = compute_settle_deadline(
                            tokio::time::Instant::now(),
                            distinct_count,
                            has_pending_distinct_ip,
                            retry_at,
                            recv_deadline,
                        );
                    }
                } else {
                    had_non_public_response = true;
                }
                break;
            }
        }
    }

    RoundOutcome {
        samples: ordered.into_iter().flatten().collect(),
        queried_ips,
        real_public_ips,
        had_non_public_response,
    }
}

/// 构造 `Unknown` 拓扑报告辅助函数。
pub(crate) fn unknown_probe(local_port: u16) -> StunTopologyProbe {
    StunTopologyProbe {
        local_port,
        ..Default::default()
    }
}

/// 组装公网 TCP 二次确认目标。
pub(crate) fn build_default_wan_tcp_targets(public_stun_ips: &[IpAddr]) -> Vec<SocketAddr> {
    let mut targets = Vec::with_capacity(public_stun_ips.len() + 2);
    for &ip in public_stun_ips.iter().take(2) {
        targets.push(SocketAddr::new(ip, 443));
    }
    targets.push(SocketAddr::from((Ipv4Addr::new(223, 5, 5, 5), 443)));
    targets.push(SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 443)));
    targets
}

/// 并发发起轻量 TCP 三次握手探测，任一目标在预算内连通即证实本机具备基础外网出站路由。
pub(crate) async fn confirm_wan_tcp_reachable(targets: &[SocketAddr], budget: Duration) -> bool {
    if targets.is_empty() || budget.is_zero() {
        return false;
    }
    let mut set = tokio::task::JoinSet::new();
    for &addr in targets {
        set.spawn(async move { TcpStream::connect(addr).await.is_ok() });
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut reachable = false;
    while !set.is_empty() {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, set.join_next()).await {
            Ok(Some(Ok(true))) => {
                reachable = true;
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    set.abort_all();
    reachable
}

