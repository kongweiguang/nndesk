//! 带外探测的固定长度报文与确定性候选规划。nonce 必须经已认证的保密控制流每轮重新协商。
//! @author kongweiguang

use std::net::SocketAddr;

use nndesk_domain::NatTopologyKind;
pub use nndesk_protocol::PunchMode;

pub const PACKET_LEN: usize = 28;
pub const STRIDE_WINDOW: usize = 24;
pub const BIRTHDAY_TARGETS: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum PunchKind {
    Ping = 1,
    Pong = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PunchPacket {
    pub kind: PunchKind,
    pub seq: u16,
    pub session_nonce: u64,
}

/// 按身份排序绑定加密主流交换的临时指纹，公开的端点标识与轮号不足以生成 MAC。
pub fn derive_punch_key(
    session_nonce: u64,
    local_id: &str,
    remote_id: &str,
    local_cert_sha256: &[u8; 32],
    remote_cert_sha256: &[u8; 32],
) -> [u8; 32] {
    let mut peers = [
        (local_id, local_cert_sha256),
        (remote_id, remote_cert_sha256),
    ];
    peers.sort_unstable();
    let mut material = session_nonce.to_be_bytes().to_vec();
    for (id, cert) in peers {
        material.extend_from_slice(&(id.len() as u64).to_be_bytes());
        material.extend_from_slice(id.as_bytes());
        material.extend_from_slice(cert);
    }
    blake3::derive_key("nndesk-oob-punch-v2", &material)
}

/// 固定零标志和十六位序号使请求与应答等长，完整报头均纳入认证。
pub fn encode_punch_packet(
    kind: PunchKind,
    seq: u16,
    nonce: u64,
    key: &[u8; 32],
) -> [u8; PACKET_LEN] {
    let mut bytes = [0; PACKET_LEN];
    bytes[..4].copy_from_slice(b"NNP1");
    bytes[4] = kind as u8;
    bytes[6..8].copy_from_slice(&seq.to_be_bytes());
    bytes[8..16].copy_from_slice(&nonce.to_be_bytes());
    let mac = blake3::keyed_hash(key, &bytes[..16]);
    bytes[16..].copy_from_slice(&mac.as_bytes()[..12]);
    bytes
}

/// 拒绝前后缀、保留标志与跨轮重放；补零后复用 BLAKE3 Hash 的常量时间比较。
pub fn decode_punch_packet(
    bytes: &[u8],
    expected_nonce: u64,
    key: &[u8; 32],
) -> Option<PunchPacket> {
    if bytes.len() != PACKET_LEN
        || &bytes[..4] != b"NNP1"
        || bytes[5] != 0
        || bytes[8..16] != expected_nonce.to_be_bytes()
    {
        return None;
    }
    let kind = match bytes[4] {
        1 => PunchKind::Ping,
        2 => PunchKind::Pong,
        _ => return None,
    };
    let mac = blake3::keyed_hash(key, &bytes[..16]);
    let mut received = [0; 32];
    let mut expected = [0; 32];
    received[..12].copy_from_slice(&bytes[16..]);
    expected[..12].copy_from_slice(&mac.as_bytes()[..12]);
    (blake3::Hash::from(received) == blake3::Hash::from(expected)).then(|| PunchPacket {
        kind,
        seq: u16::from_be_bytes([bytes[6], bytes[7]]),
        session_nonce: expected_nonce,
    })
}

/// 已知直达路径优先；未知或禁用 UDP 的拓扑仅做低成本的候选直探。
pub fn select_punch_mode(
    local_nat: NatTopologyKind,
    local_stride: Option<i32>,
    remote_nat: NatTopologyKind,
    remote_stride: Option<i32>,
    shared_ipv6: bool,
) -> PunchMode {
    use NatTopologyKind::{Cone, Symmetric};
    if shared_ipv6 || local_nat == Cone || remote_nat == Cone {
        PunchMode::ConeDirect
    } else if [(local_nat, local_stride), (remote_nat, remote_stride)]
        .into_iter()
        .any(|(nat, stride)| {
            nat == Symmetric
                && stride.is_some_and(|step| (1..=64511).contains(&step.unsigned_abs()))
        })
    {
        PunchMode::LinearStride
    } else if local_nat == Symmetric || remote_nat == Symmetric {
        PunchMode::BirthdaySpray
    } else {
        PunchMode::ConeDirect
    }
}

/// 首轮复用当前套接字的映射；单个 STUN 应答不能阻止失败后的策略升级。
pub fn round_punch_mode(
    local: &crate::stun::StunTopologyProbe,
    remote: NatTopologyKind,
    remote_stride: Option<i32>,
    failures: usize,
) -> PunchMode {
    let local_nat = local.topology.into();
    match failures {
        0 => select_punch_mode(local_nat, local.port_stride, remote, remote_stride, false),
        1 if local.port_stride.is_some() || remote_stride.is_some() => PunchMode::LinearStride,
        1 if local.confirmed_cone
            && !matches!(
                remote,
                NatTopologyKind::Symmetric | NatTopologyKind::Unknown
            )
            && local_nat == NatTopologyKind::Cone =>
        {
            PunchMode::ConeDirect
        }
        _ => PunchMode::BirthdaySpray,
    }
}

/// 先保留全部可容纳的预测中心，再用剩余预算覆盖相邻端口；保留 IPv6 scope。
pub fn build_stride_targets(base: SocketAddr, stride: i32, window_steps: usize) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    let mut add = |port: i64| {
        let mut addr = base;
        addr.set_port(port.clamp(1024, 65535) as u16);
        if targets.len() < 64 && !targets.contains(&addr) {
            targets.push(addr);
        }
    };
    add(i64::from(base.port()));
    for offsets in [&[0][..], &[-1, 1][..]] {
        for step in 1..=window_steps.min(64) {
            let center = i64::from(base.port()) + step as i64 * i64::from(stride);
            for offset in offsets {
                add(center + offset);
            }
        }
    }
    targets
}

/// 由种子导出起点和互素步长，以常数辅助空间遍历全部非特权端口。
pub fn build_birthday_target_ports(seed: u64, count: usize) -> Vec<u16> {
    // 端口域为 63 × 1024；与其互素的步长生成无重复的全周期排列。
    const RANGE: u64 = 64512;
    let hash = blake3::hash(&seed.to_be_bytes());
    let hash_bytes = hash.as_bytes();
    let mut start = u64::from_le_bytes([
        hash_bytes[0],
        hash_bytes[1],
        hash_bytes[2],
        hash_bytes[3],
        hash_bytes[4],
        hash_bytes[5],
        hash_bytes[6],
        hash_bytes[7],
    ]) % RANGE;
    let mut stride = (u64::from_le_bytes([
        hash_bytes[8],
        hash_bytes[9],
        hash_bytes[10],
        hash_bytes[11],
        hash_bytes[12],
        hash_bytes[13],
        hash_bytes[14],
        hash_bytes[15],
    ]) % RANGE)
        | 1;
    while stride.is_multiple_of(3) || stride.is_multiple_of(7) {
        stride += 2;
    }
    (0..count.min(RANGE as usize))
        .map(|_| {
            let port = (1024 + start) as u16;
            start = (start + stride) % RANGE;
            port
        })
        .collect()
}
