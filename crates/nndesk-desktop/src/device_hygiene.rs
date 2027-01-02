//! 本机物理单播 IP 提纯与高置信度历史轮换密钥幽灵设备识别辅助模块：
//! - 从 Iroh 端点 `direct_addrs` 提取真实主机单播 IP（排除环回、未指定、链路本地 `169.254.x.x`、测试/TUN 虚拟段及 `.1` 虚拟网桥网关）；
//! - 严苛识别同系统、未在线、未收藏/未备注、原始默认名或真实本机主机名一致，且满足多网卡/公网单播 IP/真实主机名联合指纹的旧密钥幽灵记录，
//!   杜绝因家庭路由器常见私网 IP（如 `192.168.1.2`）撞车误删真实远端设备。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
};

use nndesk_proto::{Device, DeviceOs, DeviceStatus, EndpointIdentity};
use nndesk_session_core::is_placeholder_device_name;

/// 解析 `"ip:port"` 或裸 `"ip"` 字符串中的主机 `IpAddr`。
pub fn parse_host_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Some(sock.ip());
    }
    trimmed.parse::<IpAddr>().ok()
}

/// 判断给定 `IpAddr` 是否属于可用于跨会话同机比对的本机物理/局域网真实主机单播地址：
/// - 剔除环回、未指定、组播、广播与 IPv4/IPv6 链路本地地址（`169.254.x.x` / `fe80::/10`）；
/// - 剔除 Clash/基准测试虚拟段（`198.18.0.0/15`）以及典型虚拟网桥宿主 `.1` 网关（仅保留 `.2..=254` 主机单播地址）。
pub fn is_physical_host_unicast_ip(ip: IpAddr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_broadcast() || v4.is_link_local() || v4.is_documentation() {
                return false;
            }
            let [a, b, _c, d] = v4.octets();
            if a == 198 && (b == 18 || b == 19) {
                return false;
            }
            if matches!(d, 0 | 1 | 255) {
                return false;
            }
            true
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_doc = segs[0] == 0x2001 && segs[1] == 0x0db8;
            let is_ula_gateway =
                (segs[0] & 0xfe00) == 0xfc00 && segs[1..7].iter().all(|&s| s == 0) && segs[7] == 1;
            !is_link_local && !is_doc && !is_ula_gateway
        }
    }
}

/// 判断给定 `IpAddr` 是否属于全球可路由公网单播地址（排除 RFC1918 私网、CGNAT `100.64/10`、IPv6 ULA `fc00::/7` 等局域网易重叠网段）。
pub fn is_global_unicast_ip(ip: IpAddr) -> bool {
    if !is_physical_host_unicast_ip(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_private() {
                return false;
            }
            let [a, b, c, _] = v4.octets();
            let is_cgnat = a == 100 && (64..=127).contains(&b);
            let is_ietf_protocol = a == 192 && b == 0 && c == 0;
            let is_reserved = a >= 240;
            !is_cgnat && !is_ietf_protocol && !is_reserved
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            let is_ula = (segs[0] & 0xfe00) == 0xfc00;
            !is_ula
        }
    }
}

/// 从 `endpoint.local_peer_address().direct_addrs` 提取本机全部可用于幽灵设备比对的真实主机单播 IP 集合。
pub fn extract_local_physical_unicast_ips(direct_addrs: &[String]) -> HashSet<IpAddr> {
    direct_addrs
        .iter()
        .filter_map(|raw| parse_host_ip(raw))
        .filter(|ip| is_physical_host_unicast_ip(*ip))
        .collect()
}

/// 高置信度判断一条非当前 `local_id` 的设备记录是否为本机重装/密钥轮换残留的历史幽灵记录：
/// 1. 绝不命中在线设备（`DeviceStatus::Online` 证明另一独立进程正持有该密钥存活）；
/// 2. 绝不命中用户已收藏（`favorite`）或填写了备注（`notes`）的设备；
/// 3. 名称仅允许匹配原始默认名（`"NNDesk-Host"` / `"nnDesk"`）或非占位符真实本机主机名（不匹配裸 ID 收藏的 `xxxx…xxxx` 短标签）；
/// 4. IP 指纹要求至少满足其一：命中至少 1 个公网全球单播 IP、命中 `>= 2` 个不同本机物理单播 IP，或命中至少 1 个本机单播 IP 且与真实本机主机名精确一致。
pub fn is_ghost_local_device(
    dev: &Device,
    local_id: &EndpointIdentity,
    local_os: DeviceOs,
    local_device_name: &str,
    local_unicast_ips: &HashSet<IpAddr>,
) -> bool {
    if dev.endpoint_id == *local_id || dev.os != local_os || local_unicast_ips.is_empty() {
        return false;
    }
    if dev.status == DeviceStatus::Online {
        return false;
    }
    if dev.favorite || dev.notes.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        return false;
    }
    let dev_name = dev.name.trim();
    let local_trimmed = local_device_name.trim();
    let is_raw_default_name =
        dev_name.eq_ignore_ascii_case("NNDesk-Host") || dev_name.eq_ignore_ascii_case("nnDesk");
    let exact_real_local_name = !local_trimmed.is_empty()
        && !is_placeholder_device_name(local_trimmed)
        && (dev_name.eq_ignore_ascii_case(local_trimmed)
            || dev_name.to_lowercase() == local_trimmed.to_lowercase());
    if !is_raw_default_name && !exact_real_local_name {
        return false;
    }

    let matched_ips: HashSet<IpAddr> = dev
        .lan_addresses
        .iter()
        .filter_map(|raw| parse_host_ip(raw))
        .filter(|ip| local_unicast_ips.contains(ip))
        .collect();
    if matched_ips.is_empty() {
        return false;
    }
    matched_ips.iter().any(|ip| is_global_unicast_ip(*ip))
        || matched_ips.len() >= 2
        || exact_real_local_name
}
