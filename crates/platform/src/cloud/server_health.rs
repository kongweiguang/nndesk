//! 健康检查与 NAT 发现 v2 的响应模型和中继提示转换。
//!
//! @author kongweiguang

use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde::{Deserialize, Serialize};

/// NAT 发现 v2 单个 STUN 观测站点。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StunSiteDiscovery {
    #[serde(default)]
    pub id: String,
    pub host: String,
    #[serde(default)]
    pub ports: [u16; 2],
    #[serde(default)]
    pub supports_rfc5780: bool,
}

/// NAT 发现 v2 与具体中继 URL 绑定的 QAD 端点。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QadEndpointDiscovery {
    pub relay_url: String,
    pub host: String,
    pub port: u16,
}

/// `GET /api/v1/health` 的可选 `nat_discovery` v2 扩展。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct NatDiscovery {
    #[serde(default)]
    pub version: u8,
    #[serde(default)]
    pub stun_sites: Vec<StunSiteDiscovery>,
    #[serde(default)]
    pub qad: Vec<QadEndpointDiscovery>,
}

impl NatDiscovery {
    /// 仅接受已确认的契约版本 2，未知版本回退到 legacy 字段。
    pub const fn is_v2(&self) -> bool {
        self.version == 2
    }

    /// 查找与中继 URL 匹配的 QAD 端点并忽略尾部斜杠与大小写差异。
    pub fn qad_for_relay(&self, relay_url: &str) -> Option<&QadEndpointDiscovery> {
        if !self.is_v2() {
            return None;
        }
        let target = relay_url.trim().trim_end_matches('/');
        self.qad.iter().find(|entry| {
            entry
                .relay_url
                .trim()
                .trim_end_matches('/')
                .eq_ignore_ascii_case(target)
        })
    }
}

/// `GET /api/v1/health` 响应体及 legacy NAT 发现字段。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerHealthResponse {
    pub status: String,
    pub version: String,
    pub relay_url: Option<String>,
    pub embedded_relay_enabled: bool,
    #[serde(default)]
    pub registration_mode: String,
    #[serde(default)]
    pub relay_quic_port: Option<u16>,
    #[serde(default)]
    pub relay_stun_ports: Option<[u16; 2]>,
    #[serde(default)]
    pub relay_quic_cert_pem: Option<String>,
    #[serde(default)]
    pub nat_discovery: Option<NatDiscovery>,
}

impl ServerHealthResponse {
    /// 规范化健康响应中的注册模式；旧版服务端缺失字段或空白值统一归一为 `"unknown"`。
    pub fn normalized_registration_mode(&self) -> &str {
        let trimmed = self.registration_mode.trim();
        if trimmed.is_empty() {
            "unknown"
        } else {
            trimmed
        }
    }

    /// 解析目标中继有效 QAD UDP 端口，v2 QAD 优先于 legacy 字段。
    pub fn effective_qad_port_for(&self, relay_url: &str) -> Option<u16> {
        self.nat_discovery
            .as_ref()
            .and_then(|discovery| discovery.qad_for_relay(relay_url))
            .map(|entry| entry.port)
            .or(self.relay_quic_port)
    }
}

/// 从 v2 或 legacy 响应中收集完整 STUN 站点发现元数据（保留 `id`、`host`、`ports` 与 `supports_rfc5780`）。
pub fn collect_stun_site_discoveries_for_hint(
    health: &ServerHealthResponse,
    relay_url: Option<&str>,
) -> Vec<StunSiteDiscovery> {
    let mut sites = Vec::new();
    if let Some(discovery) = &health.nat_discovery
        && discovery.is_v2()
    {
        for site in discovery.stun_sites.iter().take(8) {
            let host = site.host.trim();
            if !host.is_empty() && site.ports.iter().any(|port| *port != 0) {
                sites.push(StunSiteDiscovery {
                    id: site.id.trim().to_owned(),
                    host: host.to_owned(),
                    ports: site.ports,
                    supports_rfc5780: site.supports_rfc5780,
                });
            }
        }
    }
    if sites.is_empty()
        && let Some(ports) = health.relay_stun_ports
        && let Some(url) = relay_url
        && let Ok(parsed) = RelayHostOnly::parse(url)
    {
        sites.push(StunSiteDiscovery {
            id: "embedded".to_owned(),
            host: parsed,
            ports,
            supports_rfc5780: false,
        });
    }
    sites
}

/// 从 v2 或 legacy 响应中收集有效 STUN 站点供中继提示使用（向后兼容旧 `(host, ports)` 接口）。
pub fn collect_stun_sites_for_hint(
    health: &ServerHealthResponse,
    relay_url: Option<&str>,
) -> Vec<(String, [u16; 2])> {
    collect_stun_site_discoveries_for_hint(health, relay_url)
        .into_iter()
        .map(|site| (site.host, site.ports))
        .collect()
}

/// 提取 URL 中的裸主机名（去协议、认证、路径、端口与 IPv6 方括号）。
pub fn extract_url_host(url: &str) -> Option<String> {
    RelayHostOnly::parse(url).ok()
}

/// 仅提取中继 URL 主机，避免健康响应处理依赖额外 HTTP URL 解析。
struct RelayHostOnly;

impl RelayHostOnly {
    fn parse(url: &str) -> Result<String, ()> {
        let trimmed = url.trim();
        let without_scheme = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .ok_or(())?;
        let authority = without_scheme.split('/').next().ok_or(())?;
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = if host.starts_with('[') {
            host.split(']').next().ok_or(())?.trim_start_matches('[')
        } else {
            host.split(':').next().unwrap_or(host)
        };
        if host.is_empty() {
            Err(())
        } else {
            Ok(host.to_owned())
        }
    }
}

/// 将服务器 PEM 证书链解析为 DER 列表，跳过畸形证书块。
pub fn parse_pem_certs_to_der(pem: Option<&str>) -> Vec<Vec<u8>> {
    let Some(raw) = pem.map(str::trim).filter(|text| !text.is_empty()) else {
        return Vec::new();
    };
    CertificateDer::pem_slice_iter(raw.as_bytes())
        .filter_map(Result::ok)
        .map(|cert| cert.as_ref().to_vec())
        .collect()
}
