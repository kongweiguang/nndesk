//! `PeerAddress` 与 Iroh `EndpointAddr` 互转、mDNS `UserData` 编解码、分享票据（`nnd1:`）
//! 及自定义 HTTP 中继缺省路由补全辅助模块。
//!
//! @author kongweiguang

use std::{net::SocketAddr, str::FromStr};

use iroh::address_lookup::UserData;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, Watcher as _};
use nndesk_proto::{DeviceOs, EndpointIdentity};
use nndesk_session_core::{
    AppError,
    directory::{ShareTicket, device_service::SHARE_TICKET_PREFIX},
    ports::transport::{PeerAddress, RelayPolicy},
};

use crate::{
    endpoint_builder::parse_relay_policy_urls,
    net_env::{is_unusable_direct_ip, sanitize_direct_socket_addrs},
};

const USER_DATA_PREFIX: &str = "nnd1|";

/// 将设备名与操作系统编码为满足 `UserData::MAX_LENGTH`（245 字节）上限的紧凑 TXT 字符串。
pub fn encode_mdns_user_data(device_name: &str, os: DeviceOs) -> Result<UserData, AppError> {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidState(
            "局域网广播设备名称不能为空".to_owned(),
        ));
    }
    let os_tag = match os {
        DeviceOs::Windows => "win",
        DeviceOs::MacOs => "mac",
        DeviceOs::Linux => "linux",
        DeviceOs::Unknown => "unknown",
    };
    let prefix = format!("{USER_DATA_PREFIX}{os_tag}|");
    let max_name_bytes = UserData::MAX_LENGTH.saturating_sub(prefix.len());
    let sanitized: String = trimmed
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    let truncated_name = truncate_utf8_str(&sanitized, max_name_bytes);
    let encoded = format!("{prefix}{truncated_name}");
    UserData::from_str(&encoded)
        .map_err(|err| AppError::InvalidState(format!("构造 mDNS UserData 失败：{err}")))
}

/// 从 mDNS `UserData` 解析设备名称与操作系统类型；不匹配 NNDesk 前缀时返回 `None`。
pub fn decode_mdns_user_data(raw: &str) -> Option<(String, DeviceOs)> {
    let rest = raw.strip_prefix(USER_DATA_PREFIX)?;
    let (os_tag, name) = rest.split_once('|')?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let os = match os_tag {
        "win" => DeviceOs::Windows,
        "mac" => DeviceOs::MacOs,
        "linux" => DeviceOs::Linux,
        _ => DeviceOs::Unknown,
    };
    Some((trimmed.to_owned(), os))
}

/// 从运行中的 `iroh::Endpoint` 提取当前完整直连地址与 Home Relay，构造标准 `PeerAddress`。
///
/// 根因修复（Bug 1A）：在未开放 UDP 7842 QUIC QAD 的纯 HTTP 自建 `iroh-relay` 部署下，
/// `endpoint.addr().relay_urls()` 为空，但 `endpoint.home_relay_status().get()` 已连通中继；
/// 因此依次回退至 `home_relay_status` 中已连通项与候选首项，杜绝生成 `relay_url: null` 票据与心跳。
pub fn build_peer_address_from_endpoint(endpoint: &Endpoint) -> Result<PeerAddress, AppError> {
    let addr = endpoint.addr();
    let endpoint_id = EndpointIdentity::parse(addr.id.to_string())?;
    let direct_addrs: Vec<String> = crate::net_env::sanitize_direct_socket_addrs_excluding(
        addr.ip_addrs().copied(),
        &crate::net_env::detect_local_tun_ips(),
    )
    .into_iter()
    .map(|sa| sa.to_string())
    .collect();
    let statuses = endpoint.home_relay_status().get();
    let relay_url = addr
        .relay_urls()
        .next()
        .map(ToString::to_string)
        .or_else(|| {
            statuses
                .iter()
                .find(|s| s.is_connected())
                .map(|s| s.url().to_string())
        })
        .or_else(|| statuses.first().map(|s| s.url().to_string()));
    Ok(PeerAddress {
        endpoint_id,
        direct_addrs,
        relay_url,
    })
}

/// 解析拨号实际生效的目标地址与中继开关：
/// 当 `RelayPolicy::Custom(urls)` 生效且目标 `relay_url` 缺失时（如仅存 `EndpointId` 的受信任设备或旧版无中继票据），
/// 自动回填首个合法自定义中继 URL，解决 `presets::Minimal` 无 Pkarr DNS 导致无法跨网寻址的问题。
pub fn resolve_effective_dial_target(
    target: &PeerAddress,
    policy: &RelayPolicy,
) -> Result<(PeerAddress, bool), AppError> {
    let allow_relay = !matches!(policy, RelayPolicy::Disabled);
    let mut effective = target.clone();
    let missing_relay = effective
        .relay_url
        .as_deref()
        .is_none_or(|raw| raw.trim().is_empty());
    if allow_relay
        && missing_relay
        && let RelayPolicy::Custom(urls) = policy
    {
        effective.relay_url = parse_relay_policy_urls(urls)?
            .into_iter()
            .next()
            .map(|url| url.to_string());
    }
    Ok((effective, allow_relay))
}

/// 将领域/应用层 `PeerAddress` 严格转换为 Iroh 1.x `EndpointAddr`；按中继策略决定是否注入 `RelayUrl`。
pub fn peer_address_to_endpoint_addr(
    peer: &PeerAddress,
    allow_relay: bool,
) -> Result<EndpointAddr, AppError> {
    let id = EndpointId::from_str(peer.endpoint_id.as_str()).map_err(|err| {
        AppError::InvalidState(format!(
            "非法 Iroh EndpointId `{}`：{err}",
            peer.endpoint_id.as_str()
        ))
    })?;
    let mut endpoint_addr = EndpointAddr::new(id);
    for raw_addr in &peer.direct_addrs {
        let trimmed = raw_addr.trim();
        if trimmed.is_empty() {
            continue;
        }
        let socket_addr = SocketAddr::from_str(trimmed).map_err(|err| {
            AppError::InvalidState(format!("非法直连套接字地址 `{trimmed}`：{err}"))
        })?;
        if is_unusable_direct_ip(socket_addr.ip()) {
            continue;
        }
        endpoint_addr = endpoint_addr.with_ip_addr(socket_addr);
    }
    if allow_relay && let Some(raw_relay) = peer.relay_url.as_deref() {
        let trimmed = raw_relay.trim();
        if !trimmed.is_empty() {
            let relay_url = RelayUrl::from_str(trimmed).map_err(|err| {
                AppError::InvalidState(format!("非法中继地址 `{trimmed}`：{err}"))
            })?;
            endpoint_addr = endpoint_addr.with_relay_url(relay_url);
        }
    }
    Ok(endpoint_addr)
}

/// 构建与 `application::directory::ShareTicket` 100% 互通的 `nnd1:` 分享票据，编码前严格校验并清洗 TUN Fake-IP。
pub fn build_share_ticket(
    mut address: PeerAddress,
    device_name: Option<String>,
    os: Option<DeviceOs>,
) -> Result<String, AppError> {
    let ep_addr = peer_address_to_endpoint_addr(&address, true)?;
    address.direct_addrs = sanitize_direct_socket_addrs(ep_addr.ip_addrs().copied())
        .into_iter()
        .map(|sa| sa.to_string())
        .collect();
    ShareTicket {
        address,
        device_name,
        os,
    }
    .encode()
}

/// 解析 `nnd1:` 分享票据或裸 `EndpointId`，并用 Iroh 原生解析器验证全部节点与地址字段合法性（自动剥离污染的 TUN Fake-IP）。
pub fn parse_share_ticket(raw: &str) -> Result<ShareTicket, AppError> {
    let trimmed = raw.trim();
    let mut ticket = if trimmed.starts_with(SHARE_TICKET_PREFIX) {
        ShareTicket::decode(trimmed)?
    } else {
        let endpoint_id = EndpointIdentity::parse(trimmed)?;
        ShareTicket {
            address: PeerAddress::from_endpoint(endpoint_id),
            device_name: None,
            os: None,
        }
    };
    let ep_addr = peer_address_to_endpoint_addr(&ticket.address, true)?;
    ticket.address.direct_addrs = sanitize_direct_socket_addrs(ep_addr.ip_addrs().copied())
        .into_iter()
        .map(|sa| sa.to_string())
        .collect();
    Ok(ticket)
}

/// 按 UTF-8 字符边界安全截断字符串，避免多字节中文设备名被从中间切断。
fn truncate_utf8_str(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}
