//! RFC 5389 / RFC 5780 STUN 线缆编解码与多异源 NAT 拓扑判定模块。
//!
//! 关键设计约束（NAT Traversal V3）：
//! - **消除 False-EIM 误判**：`global_mapping == EndpointIndependent` 严格要求同一套接字与网络代际内
//!   存在至少 2 个不同 `server_ip`，且**全部**有效公网观测完全一致（零矛盾）。
//! - **国内共识与全局 EIM 分离**：存在多出口矛盾时保留 `preferred_egress` 供诊断与排序参考，
//!   但绝不凭地理/层级猜测某矛盾地址为 VPN，也绝不把局部共识升级为全局 EIM。
//! - **完整保留多出口 CGNAT 证据**：逐公网 IP 汇总出口档案最多保留 16 个（`MAX_STUN_EGRESS_SUMMARIES`）。
//! - **区分 ADM 与 APDM**：基于带端口的完整目的地址 `StunObservationSample.server_addr` 判断
//!   同 IP 不同端口是否复用映射。
//! - **抖动递增窗口识别**：支持 `+2..+15` 等同向带抖动顺序分配（`SequentialWindow`）。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
};

use crate::{
    net_env::is_unusable_direct_ip,
    stats::{IpAddressScope, classify_ip_address_scope},
};


const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_BINDING_ERROR: u16 = 0x0111;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_HEADER_LEN: usize = 20;

const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_CHANGE_REQUEST: u16 = 0x0003;
const ATTR_ERROR_CODE: u16 = 0x0009;
const ATTR_UNKNOWN_ATTRIBUTES: u16 = 0x000A;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const ATTR_LEGACY_XOR_MAPPED_ADDRESS: u16 = 0x8020;
const ATTR_RESPONSE_ORIGIN: u16 = 0x802B;
const ATTR_OTHER_ADDRESS: u16 = 0x802C;

const CHANGE_IP_FLAG: u8 = 0x04;
const CHANGE_PORT_FLAG: u8 = 0x02;


pub use crate::stun_wire_stride::detect_sequential_window;
pub use crate::stun_wire_types::{
    MAX_STUN_EGRESS_SUMMARIES, ParsedStunBindingResponse, StunEgressBehavior,
    StunEgressObservation, StunNatProbeResult, StunNatTopology, StunObservationSample,
    StunPortAllocationV3, StunReachability, StunServerObservation, StunTopologyProbe,
    StunV3Evidence,
};

/// 构造标准 20 字节 RFC 5389 STUN Binding Request 报文。
pub fn build_stun_binding_request(transaction_id: [u8; 12]) -> [u8; STUN_HEADER_LEN] {
    let mut packet = [0u8; STUN_HEADER_LEN];
    packet[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    packet[2..4].copy_from_slice(&0u16.to_be_bytes());
    packet[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&transaction_id);
    packet
}

/// 构造带 RFC 5780 `CHANGE-REQUEST (0x0003)` 属性的 28 字节 STUN Binding Request。
pub fn build_stun_change_request(
    transaction_id: [u8; 12],
    change_ip: bool,
    change_port: bool,
) -> [u8; 28] {
    let mut packet = [0u8; 28];
    packet[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    packet[2..4].copy_from_slice(&8u16.to_be_bytes());
    packet[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&transaction_id);
    packet[20..22].copy_from_slice(&ATTR_CHANGE_REQUEST.to_be_bytes());
    packet[22..24].copy_from_slice(&4u16.to_be_bytes());
    let mut flags = 0u8;
    if change_ip {
        flags |= CHANGE_IP_FLAG;
    }
    if change_port {
        flags |= CHANGE_PORT_FLAG;
    }
    packet[27] = flags;
    packet
}

/// 解析 RFC 5389 / RFC 5780 Binding Response（同时兼容 Success 与 Error `420`）。
pub fn parse_stun_binding_response_full(
    packet: &[u8],
    expected_tx_id: &[u8; 12],
) -> Option<ParsedStunBindingResponse> {
    if packet.len() < STUN_HEADER_LEN {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    if msg_type != STUN_BINDING_SUCCESS && msg_type != STUN_BINDING_ERROR {
        return None;
    }
    let msg_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if cookie != STUN_MAGIC_COOKIE || &packet[8..20] != expected_tx_id {
        return None;
    }
    let body_end = STUN_HEADER_LEN.saturating_add(msg_len).min(packet.len());
    let mut offset = STUN_HEADER_LEN;
    let mut parsed = ParsedStunBindingResponse::default();
    let mut xor_mapped: Option<SocketAddr> = None;
    let mut plain_mapped: Option<SocketAddr> = None;

    while offset + 4 <= body_end {
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]));
        let value_start = offset + 4;
        let value_end = value_start.saturating_add(attr_len);
        if value_end > body_end {
            break;
        }
        let value = &packet[value_start..value_end];
        match attr_type {
            ATTR_XOR_MAPPED_ADDRESS | ATTR_LEGACY_XOR_MAPPED_ADDRESS if xor_mapped.is_none() => {
                xor_mapped = decode_mapped_attr(value, expected_tx_id, true);
            }
            ATTR_MAPPED_ADDRESS if plain_mapped.is_none() => {
                plain_mapped = decode_mapped_attr(value, expected_tx_id, false);
            }
            ATTR_RESPONSE_ORIGIN if parsed.response_origin.is_none() => {
                parsed.response_origin = decode_mapped_attr(value, expected_tx_id, false);
            }
            ATTR_OTHER_ADDRESS if parsed.other_addr.is_none() => {
                parsed.other_addr = decode_mapped_attr(value, expected_tx_id, false);
            }
            ATTR_ERROR_CODE if msg_type == STUN_BINDING_ERROR && value.len() >= 4 => {
                let class = u16::from(value[2] & 0x07);
                let number = u16::from(value[3]);
                parsed.error_code = Some(class * 100 + number);
            }
            ATTR_UNKNOWN_ATTRIBUTES if msg_type == STUN_BINDING_ERROR => {
                for chunk in value.as_chunks::<2>().0 {
                    if parsed.unknown_attr_count < parsed.unknown_attributes.len() {
                        parsed.unknown_attributes[parsed.unknown_attr_count] =
                            u16::from_be_bytes([chunk[0], chunk[1]]);
                        parsed.unknown_attr_count += 1;
                    }
                }
            }
            _ => {}
        }
        let padded_len = (attr_len + 3) & !3;
        offset = value_start.saturating_add(padded_len);
    }

    if msg_type == STUN_BINDING_SUCCESS {
        parsed.mapped_addr = xor_mapped.or(plain_mapped);
        parsed.mapped_addr?;
    } else if parsed.error_code.is_none() {
        return None;
    }
    Some(parsed)
}

/// 解析 RFC 5389 STUN Binding Response，严格校验事务 ID 与 Magic Cookie，
/// 优先提取 `XOR-MAPPED-ADDRESS`（含兼容国内部分节点的 `0x8020` 草案属性），回退 `MAPPED-ADDRESS`。
pub fn parse_stun_binding_response(packet: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    let parsed = parse_stun_binding_response_full(packet, expected_tx_id)?;
    if parsed.error_code.is_some() {
        return None;
    }
    parsed.mapped_addr
}

/// 根据**无服务器来源标签**的公网观测列表检查地址是否一致。
///
/// 重要语义说明：该函数仅检验纯地址切片内的出现次数与同 IP 单端口一致性，
/// **不独立证明**这些观测来自不同的 STUN 服务器 IP；需要严谨的多服务器 EIM 判定请使用
/// `classify_stun_samples` 或 `classify_stun_topology`。
pub fn select_cone_external_addr(
    local_port: u16,
    observations: &[SocketAddr],
) -> Option<(SocketAddr, bool)> {
    let public_v4: Vec<SocketAddr> = observations
        .iter()
        .copied()
        .filter(|addr| is_valid_public_ipv4_mapping(*addr))
        .collect();
    if public_v4.is_empty() {
        return None;
    }

    let mut ports_per_ip: HashMap<IpAddr, HashSet<u16>> = HashMap::new();
    let mut counts: HashMap<SocketAddr, usize> = HashMap::new();
    for addr in &public_v4 {
        ports_per_ip
            .entry(addr.ip())
            .or_default()
            .insert(addr.port());
        *counts.entry(*addr).or_insert(0) += 1;
    }
    if let Some((&addr, _)) = counts.iter().find(|(sa, count)| {
        **count >= 2
            && ports_per_ip
                .get(&sa.ip())
                .is_some_and(|ports| ports.len() == 1)
    }) {
        return Some((addr, true));
    }

    if public_v4.len() == 1 && public_v4[0].port() == local_port {
        return Some((public_v4[0], false));
    }
    None
}

/// 基于异源 STUN 观测集合纯确定性判定拓扑（向后兼容接口；无目的端口信息）。
pub fn classify_stun_topology(
    local_port: u16,
    observations: &[StunServerObservation],
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    let mut deduped = Vec::with_capacity(observations.len());
    for obs in observations {
        if !is_valid_public_ipv4_mapping(obs.mapped_addr) {
            continue;
        }
        if !deduped.contains(obs) {
            deduped.push(*obs);
        }
    }

    classify_distinct_stun_observations(local_port, deduped)
}

/// 供 `RoundContext::observe()` 直接复用的完整样本分类入口（保留目的端口、代际与多出口证据）。
pub fn classify_stun_samples(
    local_port: u16,
    samples: &[StunObservationSample],
) -> StunTopologyProbe {
    classify_stun_samples_with_generation(local_port, 0, samples)
}

pub use crate::stun_wire_classify::classify_stun_samples_with_generation;

/// 接收按发包顺序排列且已验证来源的旧观测样本，委派到统一的无 False-EIM 分类核心。
pub(crate) fn classify_distinct_stun_observations(
    local_port: u16,
    deduped: Vec<StunServerObservation>,
) -> StunTopologyProbe {
    let samples: Vec<StunObservationSample> = deduped
        .into_iter()
        .enumerate()
        .map(|(index, obs)| StunObservationSample {
            // port=0 表示调用方未提供目的端口，分类器仍会严格执行零矛盾 EIM 门槛与多出口保留。
            server_addr: SocketAddr::new(obs.server_ip, 0),
            logical_tx_id: [0u8; 12],
            send_order: index,
            response_origin: None,
            other_addr: None,
            mapped_addr: obs.mapped_addr,
            rtt_ms: 0,
        })
        .collect();
    classify_stun_samples(local_port, &samples)
}

/// 结合「已向真实公网 IP 发出的 STUN 探测数」与「公网 TCP 基础连通性」精确区分 `Unknown` 与 `UdpBlocked`。
pub fn classify_stun_topology_with_reachability(
    local_port: u16,
    observations: &[StunServerObservation],
    real_public_targets_sent: usize,
    wan_tcp_reachable: bool,
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }
    if !observations.is_empty() {
        return classify_stun_topology(local_port, observations);
    }
    let topology = if real_public_targets_sent > 0 && wan_tcp_reachable {
        StunNatTopology::UdpBlocked
    } else {
        StunNatTopology::Unknown
    };
    let ipv4_udp = if topology == StunNatTopology::UdpBlocked {
        StunReachability::Unavailable
    } else {
        StunReachability::Unknown
    };
    StunTopologyProbe {
        local_port,
        topology,
        v3_evidence: StunV3Evidence {
            ipv4_udp,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// 校验 STUN 返回地址是否为真实可用的公网单播 IPv4（自动拦截私网、CGNAT、保留段与 Fake-IP）。
pub(crate) fn is_valid_public_ipv4_mapping(addr: SocketAddr) -> bool {
    addr.is_ipv4()
        && addr.port() > 0
        && matches!(
            classify_ip_address_scope(addr.ip()),
            IpAddressScope::GlobalUnicast
        )
        && !is_unusable_direct_ip(addr.ip())
}

/// 校验 STUN 返回地址是否为真实可用的公网单播 IPv6（拦截链路本地、ULA 与 TUN 虚拟段）。
pub(crate) fn is_valid_public_ipv6_mapping(addr: SocketAddr) -> bool {
    addr.is_ipv6()
        && addr.port() > 0
        && matches!(
            classify_ip_address_scope(addr.ip()),
            IpAddressScope::GlobalUnicast
        )
        && !is_unusable_direct_ip(addr.ip())
}

/// 解码 RFC 5389 IPv4/IPv6 地址属性（`MAPPED-ADDRESS`、`XOR-MAPPED-ADDRESS`、`RESPONSE-ORIGIN`、`OTHER-ADDRESS`）。
fn decode_mapped_attr(value: &[u8], tx_id: &[u8; 12], xored: bool) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let family = value[1];
    let raw_port = u16::from_be_bytes([value[2], value[3]]);
    let port = if xored {
        raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    match family {
        0x01 => {
            let ip = if xored {
                Ipv4Addr::new(
                    value[4] ^ cookie_bytes[0],
                    value[5] ^ cookie_bytes[1],
                    value[6] ^ cookie_bytes[2],
                    value[7] ^ cookie_bytes[3],
                )
            } else {
                Ipv4Addr::new(value[4], value[5], value[6], value[7])
            };
            Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
        }
        0x02 if value.len() >= 20 => {
            let mut raw = [0u8; 16];
            if xored {
                for i in 0..4 {
                    raw[i] = value[4 + i] ^ cookie_bytes[i];
                }
                for i in 0..12 {
                    raw[4 + i] = value[8 + i] ^ tx_id[i];
                }
            } else {
                raw.copy_from_slice(&value[4..20]);
            }
            Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(raw),
                port,
                0,
                0,
            )))
        }
        _ => None,
    }
}
