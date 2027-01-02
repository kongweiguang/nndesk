//! 直连候选来源与重试策略的确定性回归。@author kongweiguang

use nndesk_transport::{
    StunNatTopology, StunTopologyProbe, net_env::*, oob_punch_wire::round_punch_mode,
};
use std::net::SocketAddr;

/// 使用可路由的企业 VPN 地址，避免只根据保留地址段使测试误通过。
#[test]
fn enterprise_tunnel_is_excluded_by_interface() {
    let samples = [
        ("aTrustVNIC", "20.0.0.58"),
        ("Wi-Fi", "192.168.1.1"),
        ("Ethernet", "192.168.1.2"),
    ]
    .map(|(name, ip)| InterfaceAddrSample {
        name: name.into(),
        ip: ip.parse().unwrap(),
        is_loopback: false,
    });
    assert!(inspect_interface_samples(&samples).tun_detected);
    let excluded = collect_tun_adapter_ips(&samples);
    let addrs = samples.map(|sample| SocketAddr::new(sample.ip, 4567));
    assert_eq!(
        sanitize_direct_socket_addrs_excluding(addrs, &excluded),
        &addrs[1..]
    );
}

/// 单回复仅允许试一次锥形策略，即使双端均报告锥形也必须在第二次失败后升级。
#[test]
fn single_reply_cannot_pin_retries_to_cone() {
    use nndesk_domain::NatTopologyKind::{Cone, Unknown};
    use nndesk_protocol::PunchMode::{BirthdaySpray, ConeDirect, LinearStride};
    let mut local = StunTopologyProbe {
        topology: StunNatTopology::Cone,
        ..Default::default()
    };
    assert_eq!(round_punch_mode(&local, Cone, None, 0), ConeDirect);
    assert_eq!(round_punch_mode(&local, Cone, None, 1), BirthdaySpray);
    local.confirmed_cone = true;
    assert_eq!(round_punch_mode(&local, Cone, None, 1), ConeDirect);
    assert_eq!(round_punch_mode(&local, Cone, None, 2), BirthdaySpray);
    local.topology = StunNatTopology::Symmetric;
    assert_eq!(round_punch_mode(&local, Unknown, None, 0), BirthdaySpray);
    local.port_stride = Some(2);
    assert_eq!(round_punch_mode(&local, Unknown, None, 0), LinearStride);
}
