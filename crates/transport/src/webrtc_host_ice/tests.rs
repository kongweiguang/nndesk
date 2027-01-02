//! WebRTC 被控端同端口快速 STUN `srflx` 海外回退与来源校验回归测试。
//!
//! @author kongweiguang

use super::*;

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
/// 仅对 `AddrNotAvailable`（含 macOS errno 49）返回 `None`。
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

/// 绑定指定回环末段 IPv4 UDP 套接字，确保国内与海外模拟节点使用不同 IP。
async fn bind_loopback_ip(last_octet: u8) -> UdpSocket {
    try_bind_loopback_ip(last_octet)
        .await
        .expect("bind distinct loopback IP")
}

/// 国内节点仅回私网地址时，WebRTC `srflx` 收集必须在同一套接字回退海外节点并返回公网映射。
#[tokio::test]
async fn webrtc_srflx_falls_back_to_overseas_on_same_socket() {
    let socket = bind_loopback_ip(1).await;
    let client_addr = socket.local_addr().unwrap();
    let domestic_hairpin = bind_loopback_ip(1).await;
    let Some(overseas) = try_bind_loopback_ip(2).await else {
        // 默认 macOS runner 仅配置 127.0.0.1：同端口国内私网回包必须被拒绝，
        // 且空国内列表时海外轮次仍须在同一套接字返回合法公网 srflx。
        let d1 = domestic_hairpin.local_addr().unwrap().to_string();
        let fallback_only = bind_loopback_ip(1).await;
        let o1 = fallback_only.local_addr().unwrap().to_string();

        let hairpin_responder = async {
            let mut buf = [0u8; 64];
            let (len, src) = domestic_hairpin.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, client_addr);
            let resp = encode_mapped_response(&buf[..len], [192, 168, 50, 9], 55555);
            domestic_hairpin.send_to(&resp, src).await.unwrap();
        };
        let domestic = [d1.as_str()];
        let (none_srflx, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                probe_fast_srflx_routes(&socket, &domestic, &[], FAST_SRFLX_TOTAL_BUDGET),
                hairpin_responder
            )
        })
        .await
        .unwrap();
        assert_eq!(none_srflx, None);

        let overseas_responder = async {
            let mut buf = [0u8; 64];
            let (len, src) = fallback_only.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, client_addr);
            let resp = encode_mapped_response(&buf[..len], [203, 0, 113, 88], 55555);
            fallback_only.send_to(&resp, src).await.unwrap();
        };
        let overseas_list = [o1.as_str()];
        let (srflx, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                probe_fast_srflx_routes(&socket, &[], &overseas_list, FAST_SRFLX_TOTAL_BUDGET),
                overseas_responder
            )
        })
        .await
        .unwrap();
        assert_eq!(srflx, Some("203.0.113.88:55555".parse().unwrap()));
        assert_eq!(socket.local_addr().unwrap(), client_addr);
        return;
    };

    let d1 = domestic_hairpin.local_addr().unwrap().to_string();
    let o1 = overseas.local_addr().unwrap().to_string();

    let responder = async {
        let mut buf = [0u8; 64];
        let (len, src) = domestic_hairpin.recv_from(&mut buf).await.unwrap();
        assert_eq!(src, client_addr);
        let resp = encode_mapped_response(&buf[..len], [192, 168, 50, 9], 55555);
        domestic_hairpin.send_to(&resp, src).await.unwrap();

        let (len2, src2) = overseas.recv_from(&mut buf).await.unwrap();
        assert_eq!(src2, client_addr);
        let resp2 = encode_mapped_response(&buf[..len2], [203, 0, 113, 88], 55555);
        overseas.send_to(&resp2, src2).await.unwrap();
    };

    let domestic = [d1.as_str()];
    let overseas_list = [o1.as_str()];
    let (srflx, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            probe_fast_srflx_routes(&socket, &domestic, &overseas_list, FAST_SRFLX_TOTAL_BUDGET),
            responder
        )
    })
    .await
    .unwrap();

    assert_eq!(srflx, Some("203.0.113.88:55555".parse().unwrap()));
    assert_eq!(socket.local_addr().unwrap(), client_addr);
}

/// 国内首轮命中合法公网 `srflx` 时立即返回，不向海外回退节点发包。
#[tokio::test]
async fn webrtc_srflx_skips_overseas_when_domestic_succeeds() {
    let socket = bind_loopback_ip(1).await;
    let domestic = bind_loopback_ip(1).await;
    let overseas = bind_loopback_ip(1).await;

    let d1 = domestic.local_addr().unwrap().to_string();
    let o1 = overseas.local_addr().unwrap().to_string();

    let responder = async {
        let mut buf = [0u8; 64];
        let (len, src) = domestic.recv_from(&mut buf).await.unwrap();
        let resp = encode_mapped_response(&buf[..len], [61, 183, 115, 203], 42000);
        domestic.send_to(&resp, src).await.unwrap();
    };

    let domestic = [d1.as_str()];
    let overseas_list = [o1.as_str()];
    let (srflx, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            probe_fast_srflx_routes(&socket, &domestic, &overseas_list, FAST_SRFLX_TOTAL_BUDGET),
            responder
        )
    })
    .await
    .unwrap();

    assert_eq!(srflx, Some("61.183.115.203:42000".parse().unwrap()));
    assert!(
        overseas.try_recv_from(&mut [0u8; 64]).is_err(),
        "domestic srflx hit must skip overseas fallback"
    );
}
