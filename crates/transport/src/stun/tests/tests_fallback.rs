//! 拆分子测试模块（保持单文件 <= 500 行）。
//! @author kongweiguang

use super::*;

/// 首轮已收敛为 Cone 时立即返回，绝不向海外回退节点发包。
#[tokio::test]
async fn primary_cone_skips_overseas_fallback() {
    let socket = bind_loopback_ip(1).await;
    let d_a = bind_loopback_ip(1).await;
    let Some(d_b) = try_bind_loopback_ip(2).await else {
        return;
    };
    let overseas = bind_loopback_ip(1).await;

    let d1 = d_a.local_addr().unwrap().to_string();
    let d2 = d_b.local_addr().unwrap().to_string();
    let o1 = overseas.local_addr().unwrap().to_string();

    let responder = async {
        tokio::join!(
            async {
                let mut b = [0u8; 64];
                let (l, s) = d_a.recv_from(&mut b).await.unwrap();
                let r = encode_mapped_response(&b[..l], [61, 183, 115, 203], 44000);
                d_a.send_to(&r, s).await.unwrap();
            },
            async {
                let mut b = [0u8; 64];
                let (l, s) = d_b.recv_from(&mut b).await.unwrap();
                let r = encode_mapped_response(&b[..l], [61, 183, 115, 203], 44000);
                d_b.send_to(&r, s).await.unwrap();
            }
        )
    };

    let domestic = [d1.as_str(), d2.as_str()];
    let overseas_list = [o1.as_str()];
    let (probe, _) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            probe_routes(&socket, &domestic, &[], &overseas_list),
            responder
        )
    })
    .await
    .unwrap();

    assert_eq!(probe.topology, StunNatTopology::Cone);
    assert!(probe.confirmed_cone);
    assert!(
        overseas.try_recv_from(&mut [0u8; 64]).is_err(),
        "conclusive primary round must not query overseas fallback"
    );
}

/// 全超时（主 + 海外）严格受共享总预算约束并安全低于 2.4s，Fake-IP/离线保持 Unknown。
#[tokio::test]
async fn all_timeout_bounded_under_mobile_budget_and_fake_ip_stays_unknown() {
    let socket = bind_loopback_ip(1).await;
    let silent_a = bind_loopback_ip(1).await;
    let silent_b = match try_bind_loopback_ip(2).await {
        Some(sock) => sock,
        None => bind_loopback_ip(1).await,
    };
    let d1 = silent_a.local_addr().unwrap().to_string();
    let o1 = silent_b.local_addr().unwrap().to_string();

    let started = Instant::now();
    let probe = probe_routes(
        &socket,
        &[d1.as_str(), "198.18.0.1:3478"],
        &[],
        &[o1.as_str()],
    )
    .await;
    let elapsed = started.elapsed();

    assert_eq!(probe.topology, StunNatTopology::Unknown);
    assert!(
        elapsed < Duration::from_millis(2_400),
        "total STUN probe elapsed {elapsed:?} exceeded mobile 2.4s budget"
    );
}

/// 验证单次 TCP 确认语义：真实公网发包全超时 + TCP 可达 -> `UdpBlocked`；
/// 存在非公网回包或 TCP 不可达 -> `Unknown`。
#[tokio::test]
async fn finalize_probe_distinguishes_udp_blocked_from_unknown_via_single_tcp_check() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reachable_addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        let _ = listener.accept().await;
    });
    let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unreachable_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let real_public_ips = vec!["203.0.113.10".parse().unwrap()];

    let blocked = finalize_probe_samples(
        45678,
        Vec::new(),
        false,
        &real_public_ips,
        Some(&[reachable_addr]),
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;
    assert_eq!(blocked.topology, StunNatTopology::UdpBlocked);

    let hairpin_unknown = finalize_probe_samples(
        45678,
        Vec::new(),
        true,
        &real_public_ips,
        Some(&[reachable_addr]),
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;
    assert_eq!(hairpin_unknown.topology, StunNatTopology::Unknown);

    let offline_unknown = finalize_probe_samples(
        45678,
        Vec::new(),
        false,
        &real_public_ips,
        Some(&[unreachable_addr]),
        DEFAULT_WAN_TCP_CHECK_BUDGET,
    )
    .await;
    assert_eq!(offline_unknown.topology, StunNatTopology::Unknown);

    accept_task.abort();
}

/// 同 IP 双端口回包只能算 1 个独立服务器 IP，绝不能提前触发 110ms settling 截断；
/// 且 settling 必须协同尚未触发的 180ms 重传时间窗。
#[test]
fn settling_counts_distinct_server_ips_and_coordinates_with_retry() {
    let sample = |ip: [u8; 4], port: u16, tx: u8, order: usize| StunObservationSample {
        server_addr: SocketAddr::from((ip, port)),
        logical_tx_id: [tx; 12],
        send_order: order,
        response_origin: None,
        other_addr: None,
        mapped_addr: SocketAddr::from(([61, 183, 115, 203], 40000)),
        rtt_ms: 15,
    };
    let same_ip_dual_port = [
        Some(sample([198, 51, 100, 1], 3478, 1, 0)),
        Some(sample([198, 51, 100, 1], 3479, 2, 1)),
    ];
    assert_eq!(count_distinct_server_ips(&[], &same_ip_dual_port), 1);

    let now = tokio::time::Instant::now();
    let recv_deadline = now + Duration::from_millis(520);
    assert!(
        compute_settle_deadline(now, 1, true, Some(now + STUN_RETRY_INTERVAL), recv_deadline)
            .is_none()
    );

    // 跨轮累计已达 2 个不同 server_ip 时，若还有未响应的不同 IP 且重传未发出，则将 settling 推迟到重传后。
    let with_prev =
        count_distinct_server_ips(&[IpAddr::from([203, 0, 113, 5])], &same_ip_dual_port);
    assert_eq!(with_prev, 2);
    let retry_at = now + STUN_RETRY_INTERVAL;
    let coordinated =
        compute_settle_deadline(now, with_prev, true, Some(retry_at), recv_deadline).unwrap();
    assert_eq!(coordinated, retry_at + SECOND_OBSERVATION_SETTLE_BUDGET);

    // 若已无待响应的不同 IP 或重传已完成，则直接从当前时刻起等待 110ms。
    let immediate = compute_settle_deadline(now, with_prev, false, None, recv_deadline).unwrap();
    assert_eq!(immediate, now + SECOND_OBSERVATION_SETTLE_BUDGET);
}

/// 按逻辑事务 ID 去重重传样本，并保持原始发包顺序。
#[test]
fn merge_stun_samples_dedups_by_logical_tx_id() {
    let s1 = StunObservationSample {
        server_addr: "198.51.100.1:3478".parse().unwrap(),
        logical_tx_id: [1; 12],
        send_order: 0,
        response_origin: None,
        other_addr: None,
        mapped_addr: "61.183.115.203:40000".parse().unwrap(),
        rtt_ms: 20,
    };
    let dup_tx = StunObservationSample { rtt_ms: 190, ..s1 };
    let s2 = StunObservationSample {
        server_addr: "198.51.100.2:3478".parse().unwrap(),
        logical_tx_id: [2; 12],
        send_order: 1,
        response_origin: None,
        other_addr: None,
        mapped_addr: "61.183.115.203:40002".parse().unwrap(),
        rtt_ms: 25,
    };
    let merged = merge_stun_samples(vec![s1], vec![dup_tx, s2]);
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].send_order, 0);
    assert_eq!(merged[1].send_order, 1);
}

/// RFC 5780 过滤探测遇到 `420 Unknown Attribute (0x0003)` 时立即返回 `Unknown`，不触发重试风暴；
/// 空 IPv6 目标严禁假报 `Confirmed`。
#[tokio::test]
async fn rfc5780_420_stops_cleanly_and_empty_ipv6_stays_unknown() {
    let server = bind_loopback_ip(1).await;
    let server_addr = server.local_addr().unwrap();
    let responder = tokio::spawn(async move {
        let mut buf = [0u8; 256];
        // 1) 基线 Binding Success
        let (len, peer) = server.recv_from(&mut buf).await.unwrap();
        let ok = encode_mapped_response(&buf[..len], [61, 183, 115, 203], 40000);
        server.send_to(&ok, peer).await.unwrap();
        // 2) CHANGE-REQUEST -> 420 Unknown Attribute (0x0003)
        let (len, peer) = server.recv_from(&mut buf).await.unwrap();
        let mut err = Vec::new();
        err.extend_from_slice(&0x0111u16.to_be_bytes());
        err.extend_from_slice(&0u16.to_be_bytes());
        err.extend_from_slice(&buf[4..20.min(len)]);
        err.extend_from_slice(&[0x00, 0x09, 0x00, 0x04, 0, 0, 4, 20]);
        err.extend_from_slice(&[0x00, 0x0a, 0x00, 0x02, 0x00, 0x03, 0, 0]);
        let body = (err.len() - 20) as u16;
        err[2..4].copy_from_slice(&body.to_be_bytes());
        server.send_to(&err, peer).await.unwrap();
        // 绝不应该收到第 3 次重试探测。
        assert!(
            tokio::time::timeout(Duration::from_millis(120), server.recv_from(&mut buf))
                .await
                .is_err()
        );
    });
    let filtering = probe_rfc5780_on_fresh_socket(&[server_addr], Duration::from_millis(400)).await;
    assert_eq!(filtering, FilteringBehavior::Unknown);
    responder.await.unwrap();

    assert_eq!(
        check_ipv6_udp_reachability(&[], Duration::from_millis(50)).await,
        StunReachability::Unknown
    );
}
