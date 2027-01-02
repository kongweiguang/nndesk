//! 同一打洞端口上的双阶段 STUN 回归、多厂商海外回退、跨轮证据合并与总预算收敛测试。
//!
//! @author kongweiguang

use std::time::Instant;

use super::*;
use crate::stun_wire::{StunServerObservation, classify_distinct_stun_observations};

/// 将旧测试输入转换为真实样本，合并和去重均由生产代码执行。
fn merge_stun_observations(
    primary: Vec<StunServerObservation>,
    fallback: Vec<StunServerObservation>,
) -> Vec<StunServerObservation> {
    let samples = |observations: Vec<StunServerObservation>| {
        observations
            .into_iter()
            .enumerate()
            .map(|(send_order, obs)| StunObservationSample {
                server_addr: SocketAddr::new(obs.server_ip, 0),
                logical_tx_id: [0; 12],
                send_order,
                response_origin: None,
                other_addr: None,
                mapped_addr: obs.mapped_addr,
                rtt_ms: 0,
            })
            .collect()
    };
    merge_stun_samples(samples(primary), samples(fallback))
        .into_iter()
        .map(|sample| StunServerObservation {
            server_ip: sample.server_addr.ip(),
            mapped_addr: sample.mapped_addr,
        })
        .collect()
}

/// 构造标准 RFC 5389 `MAPPED-ADDRESS` IPv4 成功响应报文，复用请求中的事务 ID。
fn encode_mapped_response(req: &[u8], ip: [u8; 4], port: u16) -> [u8; 32] {
    let mut packet = [0u8; 32];
    packet[..req.len().min(20)].copy_from_slice(&req[..req.len().min(20)]);
    packet[..4].copy_from_slice(&[0x01, 0x01, 0x00, 0x0c]);
    packet[20..26].copy_from_slice(&[0x00, 0x01, 0x00, 0x08, 0x00, 0x01]);
    packet[26..28].copy_from_slice(&port.to_be_bytes());
    packet[28..32].copy_from_slice(&ip);
    packet
}

/// 尝试绑定指定回环末段 IPv4 UDP 套接字；默认 macOS CI runner 未配置 `127.0.0.2..4` 别名时
/// 仅对 `AddrNotAvailable`（含 macOS errno 49）返回 `None`，避免环境缺失导致假失败。
async fn try_bind_loopback_ip(last_octet: u8) -> Option<UdpSocket> {
    match UdpSocket::bind(SocketAddr::from(([127, 0, 0, last_octet], 0))).await {
        Ok(socket) => Some(socket),
        Err(err)
            if err.kind() == std::io::ErrorKind::AddrNotAvailable
                || err.raw_os_error() == Some(49) =>
        {
            None
        }
        Err(err) => panic!("bind loopback 127.0.0.{last_octet} failed: {err}"),
    }
}

/// 绑定指定回环末段 IPv4 UDP 套接字，确保每个模拟 STUN 节点具备独立来源 IP。
async fn bind_loopback_ip(last_octet: u8) -> UdpSocket {
    try_bind_loopback_ip(last_octet)
        .await
        .expect("bind distinct loopback IP")
}

/// 全平台（含默认无 `127.0.0.2..4` 别名的 macOS runner）验证跨轮观测合并与异源拓扑判定。
#[test]
fn distinct_ip_merge_and_classification_covers_cone_symmetric_and_duplicate() {
    let obs = |ip: [u8; 4], mapped: [u8; 4], port: u16| StunServerObservation {
        server_ip: IpAddr::V4(Ipv4Addr::from(ip)),
        mapped_addr: SocketAddr::from((mapped, port)),
    };

    // 两台异源海外节点同映射 -> Cone。
    let cone_merged = merge_stun_observations(
        vec![],
        vec![
            obs([198, 51, 100, 1], [203, 0, 113, 10], 51234),
            obs([198, 51, 100, 2], [203, 0, 113, 10], 51234),
        ],
    );
    let cone = classify_distinct_stun_observations(40000, cone_merged);
    assert_eq!(cone.topology, StunNatTopology::Cone);
    assert!(cone.confirmed_cone);
    assert_eq!(cone.observations.len(), 2);

    // 单国内 + 单海外：同映射为 Cone，异端口为 Symmetric。
    let dom_overseas_cone = merge_stun_observations(
        vec![obs([198, 51, 100, 1], [61, 183, 115, 203], 41234)],
        vec![obs([198, 51, 100, 3], [61, 183, 115, 203], 41234)],
    );
    assert_eq!(
        classify_distinct_stun_observations(40000, dom_overseas_cone).topology,
        StunNatTopology::Cone
    );
    let dom_overseas_sym = merge_stun_observations(
        vec![obs([198, 51, 100, 1], [61, 183, 115, 203], 41234)],
        vec![obs([198, 51, 100, 3], [61, 183, 115, 203], 41240)],
    );
    let sym = classify_distinct_stun_observations(40000, dom_overseas_sym);
    assert_eq!(sym.topology, StunNatTopology::Symmetric);
    assert!(!sym.confirmed_cone);

    // 同一服务器 IP 重复观测必须保持 Unknown，绝不伪造 Cone。
    let dup = merge_stun_observations(
        vec![obs([198, 51, 100, 2], [203, 0, 113, 20], 50001)],
        vec![obs([198, 51, 100, 2], [203, 0, 113, 20], 50001)],
    );
    assert_eq!(dup.len(), 1);
    let dup_probe = classify_distinct_stun_observations(40000, dup);
    assert_eq!(dup_probe.topology, StunNatTopology::Unknown);
    assert!(!dup_probe.confirmed_cone);
}

/// 验证海外回退池覆盖 3 个独立运营商，且总预算严格低于移动端 2.4s 诊断超时。
#[test]
fn fallback_pool_lists_three_distinct_operators_within_mobile_budget() {
    assert_eq!(FALLBACK_OVERSEAS_STUN_SERVERS.len(), 3);
    assert_eq!(
        FALLBACK_OVERSEAS_STUN_SERVERS,
        [
            "stun.cloudflare.com:3478",
            "stun.l.google.com:19302",
            "global.stun.twilio.com:3478",
        ]
    );
    assert!(OVERALL_STUN_PROBE_BUDGET < Duration::from_millis(2_400));
    assert!(OVERALL_STUN_PROBE_BUDGET <= Duration::from_millis(1_850));
}

/// 主节点返回无效映射时，备用异源节点应收到原端口探测并返回可用候选。
#[tokio::test]
async fn fallback_preserves_punch_socket() {
    let socket = bind_loopback_ip(1).await;
    let client_addr = socket.local_addr().unwrap();
    let primary = bind_loopback_ip(1).await;
    let (fallback, use_servers) = match try_bind_loopback_ip(2).await {
        Some(sock) => (sock, true),
        None => (bind_loopback_ip(1).await, false),
    };
    let fallback_addr = fallback.local_addr().unwrap();
    let fallback_host = fallback_addr.to_string();
    let servers = if use_servers {
        vec![fallback_host.as_str()]
    } else {
        vec![]
    };
    let extras = if use_servers {
        vec![primary.local_addr().unwrap()]
    } else {
        vec![primary.local_addr().unwrap(), fallback_addr]
    };
    let responder = async {
        for (server, ip) in [(&primary, [0, 0, 0, 0]), (&fallback, [61, 183, 115, 203])] {
            let mut packet = [0u8; 32];
            let (len, source) = server.recv_from(&mut packet).await.unwrap();
            assert_eq!(source, client_addr);
            let resp = encode_mapped_response(&packet[..len], ip, 0x1234);
            server.send_to(&resp, source).await.unwrap();
        }
    };
    let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &[], &extras, &servers), responder)
    })
    .await
    .unwrap();
    assert_eq!(probe.local_port, client_addr.port());
    assert_eq!(
        probe.external_addr,
        Some("61.183.115.203:4660".parse().unwrap())
    );
}

/// 首轮收到私网/发卡地址且另一国内节点超时时，应在同一端口回退到两台海外异源节点并确认 Cone。
#[tokio::test]
async fn hairpin_and_domestic_timeout_falls_back_to_two_overseas_cone() {
    let socket = bind_loopback_ip(1).await;
    let client_addr = socket.local_addr().unwrap();
    let domestic_hairpin = bind_loopback_ip(1).await;
    let (Some(domestic_silent), Some(overseas_a), Some(overseas_b)) = (
        try_bind_loopback_ip(2).await,
        try_bind_loopback_ip(3).await,
        try_bind_loopback_ip(4).await,
    ) else {
        // 默认 macOS runner 未配置 127.0.0.2..4 别名；纯合并判定已由上方跨平台测试覆盖。
        return;
    };

    let d1 = domestic_hairpin.local_addr().unwrap().to_string();
    let d2 = domestic_silent.local_addr().unwrap().to_string();
    let o1 = overseas_a.local_addr().unwrap().to_string();
    let o2 = overseas_b.local_addr().unwrap().to_string();
    let domestic = [d1.as_str(), d2.as_str()];
    let overseas = [o1.as_str(), o2.as_str()];

    let responder = async {
        let mut buf = [0u8; 64];
        let (len, src) = domestic_hairpin.recv_from(&mut buf).await.unwrap();
        assert_eq!(src, client_addr);
        let resp = encode_mapped_response(&buf[..len], [192, 168, 1, 10], 41234);
        domestic_hairpin.send_to(&resp, src).await.unwrap();

        let ((), ()) = tokio::join!(
            async {
                let mut b = [0u8; 64];
                let (l, s) = overseas_a.recv_from(&mut b).await.unwrap();
                assert_eq!(s, client_addr);
                let r = encode_mapped_response(&b[..l], [203, 0, 113, 10], 51234);
                overseas_a.send_to(&r, s).await.unwrap();
            },
            async {
                let mut b = [0u8; 64];
                let (l, s) = overseas_b.recv_from(&mut b).await.unwrap();
                assert_eq!(s, client_addr);
                let r = encode_mapped_response(&b[..l], [203, 0, 113, 10], 51234);
                overseas_b.send_to(&r, s).await.unwrap();
            }
        );
    };

    let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &domestic, &[], &overseas), responder)
    })
    .await
    .unwrap();

    assert_eq!(probe.local_port, client_addr.port());
    assert_eq!(probe.topology, StunNatTopology::Cone);
    assert!(probe.confirmed_cone);
    assert_eq!(
        probe.external_addr,
        Some("203.0.113.10:51234".parse().unwrap())
    );
    assert_eq!(probe.observations.len(), 2);
}

/// 首轮仅得 1 条有效国内观测时仍须触发海外回退：同映射合并为 Cone，异端口合并为 Symmetric。
#[tokio::test]
async fn single_domestic_plus_overseas_merges_into_cone_and_symmetric() {
    for (overseas_port, expected_topology, expected_confirmed) in [
        (41234_u16, StunNatTopology::Cone, true),
        (41240_u16, StunNatTopology::Symmetric, false),
    ] {
        let socket = bind_loopback_ip(1).await;
        let client_addr = socket.local_addr().unwrap();
        let domestic_ok = bind_loopback_ip(1).await;
        let (Some(domestic_silent), Some(overseas_ok)) =
            (try_bind_loopback_ip(2).await, try_bind_loopback_ip(3).await)
        else {
            return;
        };

        let d1 = domestic_ok.local_addr().unwrap().to_string();
        let d2 = domestic_silent.local_addr().unwrap().to_string();
        let o1 = overseas_ok.local_addr().unwrap().to_string();
        let domestic = [d1.as_str(), d2.as_str()];
        let overseas = [o1.as_str()];

        let responder = async {
            let mut buf = [0u8; 64];
            let (len, src) = domestic_ok.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, client_addr);
            let resp = encode_mapped_response(&buf[..len], [61, 183, 115, 203], 41234);
            domestic_ok.send_to(&resp, src).await.unwrap();

            let (len2, src2) = overseas_ok.recv_from(&mut buf).await.unwrap();
            assert_eq!(src2, client_addr);
            let resp2 = encode_mapped_response(&buf[..len2], [61, 183, 115, 203], overseas_port);
            overseas_ok.send_to(&resp2, src2).await.unwrap();
        };

        let (probe, ()) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(probe_routes(&socket, &domestic, &[], &overseas), responder)
        })
        .await
        .unwrap();

        assert_eq!(probe.local_port, client_addr.port());
        assert_eq!(probe.topology, expected_topology);
        assert_eq!(probe.confirmed_cone, expected_confirmed);
        assert_eq!(probe.observations.len(), 2);
    }
}

/// 两个海外条目解析到同一 IP（以及命中首轮已查询 IP）必须去重，绝不伪造 Cone。
#[tokio::test]
async fn duplicate_overseas_server_ip_and_phase1_overlap_stay_unknown() {
    let socket = bind_loopback_ip(1).await;
    let client_addr = socket.local_addr().unwrap();
    let domestic_silent = bind_loopback_ip(1).await;
    let (Some(overseas_same_a), Some(overseas_same_b)) =
        (try_bind_loopback_ip(2).await, try_bind_loopback_ip(2).await)
    else {
        return;
    };
    let overseas_phase1_dup = bind_loopback_ip(1).await;

    let d1 = domestic_silent.local_addr().unwrap().to_string();
    let o1 = overseas_same_a.local_addr().unwrap().to_string();
    let o2 = overseas_same_b.local_addr().unwrap().to_string();
    let o_dup = overseas_phase1_dup.local_addr().unwrap().to_string();
    let domestic = [d1.as_str()];
    let overseas = [o1.as_str(), o2.as_str(), o_dup.as_str()];

    let responder = async {
        let mut buf_a = [0u8; 64];
        let mut buf_b = [0u8; 64];
        tokio::select! {
            res = overseas_same_a.recv_from(&mut buf_a) => {
                let (len, src) = res.unwrap();
                assert_eq!(src, client_addr);
                let resp = encode_mapped_response(&buf_a[..len], [203, 0, 113, 20], 50001);
                overseas_same_a.send_to(&resp, src).await.unwrap();
                0u8
            }
            res = overseas_same_b.recv_from(&mut buf_b) => {
                let (len, src) = res.unwrap();
                assert_eq!(src, client_addr);
                let resp = encode_mapped_response(&buf_b[..len], [203, 0, 113, 20], 50001);
                overseas_same_b.send_to(&resp, src).await.unwrap();
                1u8
            }
        }
    };

    let (probe, received_idx) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(probe_routes(&socket, &domestic, &[], &overseas), responder)
    })
    .await
    .unwrap();

    assert_eq!(probe.local_port, client_addr.port());
    assert_eq!(probe.topology, StunNatTopology::Unknown);
    assert!(!probe.confirmed_cone);
    assert_eq!(probe.observations.len(), 1);
    let (other_received, received_twice) = if received_idx == 0 {
        (
            overseas_same_b.try_recv_from(&mut [0u8; 64]).is_ok(),
            overseas_same_a.try_recv_from(&mut [0u8; 64]).is_ok(),
        )
    } else {
        (
            overseas_same_a.try_recv_from(&mut [0u8; 64]).is_ok(),
            overseas_same_b.try_recv_from(&mut [0u8; 64]).is_ok(),
        )
    };
    assert!(
        !other_received && !received_twice,
        "exactly one overseas server sharing IP must receive a single request"
    );
    assert!(
        overseas_phase1_dup.try_recv_from(&mut [0u8; 64]).is_err(),
        "overseas server sharing Phase 1 IP must be skipped"
    );
}

mod tests_fallback;
