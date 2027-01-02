//! `RelayPolicy` URL 校验、Home Relay 健康度快照、Cloudflare 无 QAD 中继配置组装与建链失败诊断辅助模块。
//!
//! @author kongweiguang

use std::{net::IpAddr, str::FromStr, time::Duration};

use crate::{
    net_env::{is_cloudflare_no_qad_relay, is_unusable_direct_ip, sanitize_direct_socket_addrs},
    stats::{IpAddressScope, classify_ip_address_scope},
};
use iroh::{Endpoint, RelayConfig, RelayUrl, Watcher as _};
use nndesk_session_core::{
    AppError,
    ports::transport::{PeerAddress, RelayPolicy},
};
use tracing::warn;

/// 经严格校验后的中继运行模式，确保 `Custom` 与 `Disabled` 绝不隐式连接公共 N0 基础设施。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ValidatedRelayMode {
    DefaultN0,
    Custom(Vec<RelayUrl>),
    Disabled,
}

impl ValidatedRelayMode {
    /// 判断当前策略是否允许使用中继转发路径。
    pub fn allows_relay(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// 校验并解析 `RelayPolicy`：拒绝空列表或非 `http(s)://` 畸形地址，对合法 URL 保序去重。
pub fn validate_relay_policy(policy: &RelayPolicy) -> Result<ValidatedRelayMode, AppError> {
    match policy {
        RelayPolicy::DefaultN0 => Ok(ValidatedRelayMode::DefaultN0),
        RelayPolicy::Disabled => Ok(ValidatedRelayMode::Disabled),
        RelayPolicy::Custom(raw_urls) => {
            let parsed = parse_relay_policy_urls(raw_urls)?;
            if parsed.is_empty() {
                return Err(AppError::InvalidState(
                    "自定义中继模式至少需要提供一个合法的 http(s):// 中继地址".to_owned(),
                ));
            }
            Ok(ValidatedRelayMode::Custom(parsed))
        }
    }
}

/// 解析多条或分隔符拼接的自定义 `iroh-relay` 地址并执行协议头校验与去重。
pub fn parse_relay_policy_urls(raw_entries: &[String]) -> Result<Vec<RelayUrl>, AppError> {
    let mut urls = Vec::new();
    for entry in raw_entries {
        for piece in entry.split([',', ';', '\n', '\r']) {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            let url = RelayUrl::from_str(trimmed).map_err(|err| {
                AppError::InvalidState(format!("非法自定义中继地址 `{trimmed}`：{err}"))
            })?;
            let scheme = url.scheme();
            if scheme != "https" && scheme != "http" {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址必须使用 http:// 或 https:// 协议：`{trimmed}`"
                )));
            }
            if url.host_str().is_none() {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址缺少有效主机名：`{trimmed}`"
                )));
            }
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    Ok(urls)
}

/// 自定义中继附加连接提示：逐中继 QUIC QAD 状态、NAT 发现站点与自建服固定证书（DER）。
/// DNS 站点数与解析后地址数硬上限，避免恶意/异常服务通告拖慢端点启动。
pub(crate) const MAX_STUN_HOSTS: usize = 8;
pub(crate) const MAX_STUN_ADDRS: usize = 16;
/// 单轮站点 DNS 预算：只取消未完成的查询，已完成结果必须在超时后继续生效。
pub(crate) const STUN_DNS_BUDGET: Duration = Duration::from_millis(350);

/// 单条中继 URL 的 QUIC 地址发现（QAD）状态。
///
/// 设计原因：`relay_quic_port: Option<u16>` 无法区分「服务器没通告」与「服务器明确关闭」，
/// 前者可以沿用 Iroh 默认 7842，后者必须映射为 `RelayConfig::new(url, None)`，
/// 否则会把 UDP 7842 探针打到明确关闭 QAD 的服务器上（审计 P1-10）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum QadState {
    /// 服务器未通告任何 QAD 信息（旧服务器或字段缺失），允许 Iroh 默认端口与 Cloudflare 探测参与判定。
    #[default]
    Unknown,
    /// 服务器显式关闭 QAD：严禁任何默认值重新打开。
    Disabled,
    /// 服务器显式通告 QAD 主机与端口；端口只作用于该条规范化中继 URL。
    Configured { host: String, port: u16 },
}

/// 规范化中继 URL 作为逐中继状态键：忽略大小写、首尾空白与尾部斜杠。
pub fn normalize_relay_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// 从完整 URL、`host:port`、`[ipv6]:port` 或裸主机中集中提取规范化裸主机名（去方括号、小写）。
///
/// 设计原因：桌面端与服务端旧代码曾直接把完整 `advertised` URL 作为 QAD 主机名写入，
/// 导致 `build_custom_relay_config` 比较主机时误判为“拆分子域”并错误关闭 QAD。
pub fn extract_host_from_url_or_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_scheme = if let Some(pos) = trimmed.find("://") {
        &trimmed[pos + 3..]
    } else {
        trimmed
    };
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority).trim();
    if host_port.is_empty() {
        return None;
    }
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next()?
    } else if host_port.parse::<IpAddr>().is_ok() {
        host_port
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    let normalized = normalized_host(host);
    (!normalized.is_empty()).then_some(normalized)
}

/// 提取 URL 主机（去方括号、小写），用于判断 QAD 是否与中继同一主机。
pub(crate) fn normalized_host(host: &str) -> String {
    host.trim().trim_matches(['[', ']']).to_ascii_lowercase()
}

pub use crate::relay_policy_hint::CustomRelayHint;

/// 在总预算内并发解析站点并保留原始主机名，供解析后回填 `supports_rfc5780` 等元数据。
pub(crate) async fn resolve_hosts_with_budget_named<F, Fut>(
    entries: Vec<(String, [u16; 2])>,
    budget: Duration,
    lookup: F,
) -> Vec<(String, Vec<IpAddr>, [u16; 2])>
where
    F: Fn(String) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = Option<Vec<IpAddr>>> + Send,
{
    let mut tasks = tokio::task::JoinSet::new();
    for (host, ports) in entries {
        let lookup = lookup.clone();
        tasks.spawn(async move {
            let ips = lookup(host.clone()).await?;
            Some((host, ips, ports))
        });
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut resolved = Vec::new();
    while !tasks.is_empty() {
        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
            Ok(Some(Ok(Some(value)))) => resolved.push(value),
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    tasks.abort_all();
    resolved
}

/// 按逐中继 QAD 状态与 Cloudflare 无 QAD 识别结果构造单条 `RelayConfig`。
///
/// 设计原因：QAD 端口只属于通告它的中继；`Unknown` 才允许 Iroh 默认端口，
/// `Disabled` 必须彻底关闭，`Configured` 只在主机一致时应用（Iroh 1.5 的 `RelayQuicConfig`
/// 只有端口字段，无法把 QAD 发往独立的 UDP 域名，因此拆分子域时宁可关闭也不打到错误主机）。
pub fn build_custom_relay_config(
    url: RelayUrl,
    hint: &CustomRelayHint,
    probed_no_qad: bool,
) -> RelayConfig {
    let relay_host = url.host_str().map(normalized_host);
    match hint.qad_state(url.as_str()) {
        QadState::Disabled => RelayConfig::new(url, None),
        QadState::Configured { host, port } => {
            if port == 0 {
                // 端口 0 在任何构造路径上都等同“不使用 QAD”，绝不能让 Iroh 发 UDP 0 探针。
                return RelayConfig::new(url, None);
            }
            let advertised = normalized_host(&host);
            if !advertised.is_empty() && Some(&advertised) != relay_host.as_ref() {
                warn!(
                    relay = %url, qad_host = %advertised, port,
                    "QAD 主机与中继主机不一致，Iroh 无法为独立 UDP 域名寻址，已关闭该中继的 QAD 以避免错发"
                );
                return RelayConfig::new(url, None);
            }
            let mut cfg = RelayConfig::from(url);
            if let Some(quic) = cfg.quic.as_mut() {
                quic.port = port;
            }
            cfg
        }
        QadState::Unknown => {
            if probed_no_qad || is_cloudflare_no_qad_relay(&url, None, false) {
                RelayConfig::new(url, None)
            } else {
                RelayConfig::from(url)
            }
        }
    }
}

/// 本地端点与 Home Relay 的真实连接健康快照（用于状态栏准确呈现与建链失败根因诊断）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RelayConnectionSnapshot {
    pub connected: bool,
    pub home_relay_url: Option<String>,
    pub last_error: Option<String>,
    pub observed_public_addrs: usize,
}

/// 读取底层 `iroh::Endpoint` 的实时 Home Relay 连接状态与真实公网直连地址数量（剔除 TUN Fake-IP）。
pub fn inspect_relay_connection(endpoint: &Endpoint) -> RelayConnectionSnapshot {
    let statuses = endpoint.home_relay_status().get();
    let connected_relay = statuses
        .iter()
        .find(|status| status.is_connected())
        .map(|status| status.url().to_string());
    let fallback_relay = statuses.first().map(|status| status.url().to_string());
    let last_error = if connected_relay.is_some() {
        None
    } else {
        statuses
            .iter()
            .find_map(|status| status.last_error().map(|err| format!("{err:#}")))
    };
    let addr = endpoint.addr();
    let observed_public_addrs = addr
        .ip_addrs()
        .filter(|sock| {
            !is_unusable_direct_ip(sock.ip())
                && matches!(
                    classify_ip_address_scope(sock.ip()),
                    IpAddressScope::GlobalUnicast
                )
        })
        .count();
    let home_relay_url = connected_relay
        .clone()
        .or(fallback_relay)
        .or_else(|| addr.relay_urls().next().map(ToString::to_string));

    RelayConnectionSnapshot {
        connected: connected_relay.is_some(),
        home_relay_url,
        last_error,
        observed_public_addrs,
    }
}

/// 根据本机中继健康度、当前策略与目标票据完整度，生成可直接指导排查的中文建链失败原因。
pub fn diagnose_connect_failure(
    policy: &RelayPolicy,
    target: &PeerAddress,
    local_relay: &RelayConnectionSnapshot,
    timed_out: bool,
    raw_error: Option<&str>,
) -> String {
    let prefix = if timed_out {
        "连接对端 Iroh 节点超时"
    } else {
        "连接对端 Iroh 节点失败"
    };
    let detail_suffix = raw_error
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("（底层错误：{s}）"))
        .unwrap_or_default();

    if matches!(policy, RelayPolicy::Disabled) {
        return if has_usable_direct_candidate(target) {
            format!(
                "{prefix}：当前已禁用公网中继。请确认对端在线、连接票据仍然有效，并检查跨 VLAN 路由、网络 ACL 及双方防火墙是否允许 UDP 直连。也可在「设置 → 网络」启用默认 N0 或自建中继{detail_suffix}"
            )
        } else {
            format!(
                "{prefix}：当前已禁用公网中继，目标缺少可用直连地址。请让对端重新复制包含可达 IP 和 UDP 端口的 nnd1: 完整连接票据，或在「设置 → 网络」启用默认 N0 或自建中继{detail_suffix}"
            )
        };
    }

    if !local_relay.connected {
        let relay_kind = match policy {
            RelayPolicy::DefaultN0 => "海外默认 N0 公共中继",
            RelayPolicy::Custom(_) => "自定义私有中继",
            RelayPolicy::Disabled => "中继",
        };
        let err_hint = local_relay
            .last_error
            .as_deref()
            .map(|e| format!("：{e}"))
            .unwrap_or_default();
        return format!(
            "{prefix}：本机尚未连通{relay_kind}{err_hint}。公网跨家庭网连接需双方均连通同一套中继，请检查网络/系统代理或部署国内自建 nndesk-server 中继{detail_suffix}"
        );
    }

    let local_host = local_relay
        .home_relay_url
        .as_deref()
        .map(short_relay_host)
        .unwrap_or("已连通");

    match target
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(peer_relay) => {
            let peer_host = short_relay_host(peer_relay);
            format!(
                "{prefix}（本机中继 {local_host} 已连通，对端中继 {peer_host}）：请确认对端未关闭程序、双方使用同一套中继且对端网络可访问该中继；国内跨家庭网若海外 N0 丢包/受限，建议改用自建 nndesk-server 中继{detail_suffix}"
            )
        }
        None => {
            format!(
                "{prefix}（本机中继 {local_host} 已连通，但目标未附带中继地址且公网 Pkarr 节点查询未命中）：请让对端刷新并重新复制最新 nnd1: 分享票据，或确认双方均可访问 dns.iroh.link / 改用自建中继{detail_suffix}"
            )
        }
    }
}

/// 判断目标地址是否至少包含一个可用直连 `SocketAddr` 候选。
///
/// 设计原因：复用 `sanitize_direct_socket_addrs` 统一过滤空串、无效格式、零端口、
/// 链路本地及 TUN Fake-IP，使禁用中继时的失败诊断与拨号清洗口径完全一致；
/// 此处不对环回地址做自连接猜测，避免与本机自回环专用错误处理混杂。
fn has_usable_direct_candidate(target: &PeerAddress) -> bool {
    let parsed = target
        .direct_addrs
        .iter()
        .filter_map(|raw| raw.trim().parse::<std::net::SocketAddr>().ok());
    !sanitize_direct_socket_addrs(parsed).is_empty()
}

fn short_relay_host(url: &str) -> &str {
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    stripped.trim_end_matches('/').trim_end_matches('.')
}

#[cfg(test)]
mod tests;
