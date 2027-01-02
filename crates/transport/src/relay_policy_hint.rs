//! 自定义中继提示（CustomRelayHint）与 STUN 站点元数据解析辅助。
//!
//! @author kongweiguang

use std::{collections::BTreeMap, net::IpAddr};

use iroh::RelayUrl;

use crate::relay_policy_utils::{
    MAX_STUN_ADDRS, MAX_STUN_HOSTS, QadState, STUN_DNS_BUDGET, extract_host_from_url_or_host,
    normalize_relay_key, normalized_host, resolve_hosts_with_budget_named,
};

/// 单个 STUN 发现站点的完整能力元数据（保留 `id` 与 `supports_rfc5780` 供全链路透传）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StunSiteMeta {
    pub id: String,
    pub host: String,
    pub ports: [u16; 2],
    pub supports_rfc5780: bool,
}

/// 解析后的 STUN 站点（含地址族与双端口信息），供 V3 规划器与 RFC 5780 过滤探测直接消费。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedStunSite {
    pub id: String,
    pub host: String,
    pub is_ipv6: bool,
    pub addrs: Vec<std::net::SocketAddr>,
    pub supports_rfc5780: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomRelayHint {
    /// 域名只在异步绑定时解析，避免账号状态锁内发生 DNS I/O。
    pub stun_host: Option<(String, [u16; 2])>,
    /// NAT 发现 v2 多站点域名列表；与 `stun_host` 共存以保持旧会话反序列化兼容。
    pub stun_hosts: Vec<(String, [u16; 2])>,
    /// 全链路透传的 STUN 站点完整元数据（保留 `id` 与 `supports_rfc5780`）。
    pub stun_sites: Vec<StunSiteMeta>,
    /// 解析后的 STUN 站点列表（按确定性顺序排序，保留地址族、双端口与 `supports_rfc5780`）。
    pub resolved_stun_sites: Vec<ResolvedStunSite>,
    /// 自建 STUN 双端口直接寻址，避免云端地址发现依赖公共 DNS。
    /// 始终排序去重，DNS 完成顺序绝不改变端点复用比较结果。
    pub stun_addrs: Vec<std::net::SocketAddr>,
    /// 规范化中继 URL -> QAD 状态；`BTreeMap` 保证遍历顺序稳定且逐中继隔离。
    qad: BTreeMap<String, QadState>,
    /// 额外信任的 X.509 证书 DER 字节列表（与内置 Mozilla 根证书合并，绝不跳过 TLS 校验）。
    pub extra_root_certs_der: Vec<Vec<u8>>,
}

impl CustomRelayHint {
    /// 记录指定中继的 QAD 状态；端口 0 视为服务器显式关闭。
    pub fn set_qad(&mut self, relay_url: &str, state: QadState) {
        let state = match state {
            QadState::Configured { port: 0, .. } => QadState::Disabled,
            other => other,
        };
        self.qad.insert(normalize_relay_key(relay_url), state);
    }

    /// 记录指定中继的显式 QAD 主机与端口；若误传完整 URL，自动剥离协议、端口与路径提取裸主机。
    pub fn set_qad_configured(&mut self, relay_url: &str, host: &str, port: u16) {
        let clean_host =
            extract_host_from_url_or_host(host).unwrap_or_else(|| host.trim().to_owned());
        self.set_qad(
            relay_url,
            QadState::Configured {
                host: clean_host,
                port,
            },
        );
    }

    /// 基于完整中继 URL（如 legacy `relay_url`）设置 QAD 配置，保证始终只保存裸主机名。
    pub fn set_qad_configured_from_relay_url(
        &mut self,
        relay_url: &str,
        advertised_url_or_host: &str,
        port: u16,
    ) {
        let Some(host) = extract_host_from_url_or_host(advertised_url_or_host) else {
            return;
        };
        self.set_qad(relay_url, QadState::Configured { host, port });
    }

    /// 记录指定中继显式关闭 QAD。
    pub fn set_qad_disabled(&mut self, relay_url: &str) {
        self.set_qad(relay_url, QadState::Disabled);
    }

    /// 返回指定中继的 QAD 状态；未通告时严格为 `Unknown`。
    pub fn qad_state(&self, relay_url: &str) -> QadState {
        self.qad
            .get(&normalize_relay_key(relay_url))
            .cloned()
            .unwrap_or_default()
    }

    /// 返回仍需 Cloudflare 无 QAD 嗅探的中继：只有 `Unknown` 才允许被探测结果关闭。
    pub fn qad_urls_needing_probe(&self, urls: &[RelayUrl]) -> Vec<RelayUrl> {
        urls.iter()
            .filter(|url| matches!(self.qad_state(url.as_str()), QadState::Unknown))
            .cloned()
            .collect()
    }

    /// 清空全部逐中继 QAD 与证书提示，只保留与中继无关的 NAT 发现信息。
    pub fn clear_relay_scoped(&mut self) {
        self.qad.clear();
        self.extra_root_certs_der.clear();
    }

    /// 字面地址立即可用，保留域名以便在重新绑定时刷新 DNS。
    pub fn from_stun_ports(url: Option<&str>, ports: Option<[u16; 2]>) -> Self {
        let mut hint = Self::default();
        if let (Some(url), Some(ports)) = (url.and_then(|url| url.parse::<RelayUrl>().ok()), ports)
            && let Some(host) = url.host_str()
        {
            let host = host.trim_matches(['[', ']']);
            if let Ok(ip) = host.parse::<IpAddr>() {
                hint.add_ports(ip, ports);
                hint.record_stun_site_meta("embedded", host, ports, false);
                hint.record_resolved_site("embedded", host, vec![ip], ports, false);
            } else {
                hint.stun_host = Some((host.into(), ports));
                hint.record_stun_site_meta("embedded", host, ports, false);
            }
        }
        hint
    }

    /// 追加一个 NAT 发现站点（默认 `supports_rfc5780 = false`，保持旧调用方兼容）。
    pub fn add_stun_site(&mut self, host: &str, ports: [u16; 2]) {
        self.add_stun_site_with_discovery("", host, ports, false);
    }

    /// 追加一个包含完整发现元数据的 NAT 发现站点（保留 `id`、`host`、双端口与 `supports_rfc5780`）。
    pub fn add_stun_site_with_discovery(
        &mut self,
        id: &str,
        host: &str,
        ports: [u16; 2],
        supports_rfc5780: bool,
    ) {
        let host = host.trim().trim_matches(['[', ']']);
        if host.is_empty() || ports.iter().all(|port| *port == 0) {
            return;
        }
        self.record_stun_site_meta(id, host, ports, supports_rfc5780);
        if let Ok(ip) = host.parse::<IpAddr>() {
            self.add_ports(ip, ports);
            self.record_resolved_site(id, host, vec![ip], ports, supports_rfc5780);
            return;
        }
        let entry = (host.to_owned(), ports);
        if self.stun_hosts.len() < MAX_STUN_HOSTS && !self.stun_hosts.contains(&entry) {
            self.stun_hosts.push(entry);
        }
    }

    /// 返回全部显式宣告 `supports_rfc5780 == true` 的 STUN 站点元数据。
    pub fn rfc5780_stun_sites(&self) -> Vec<&StunSiteMeta> {
        self.stun_sites
            .iter()
            .filter(|site| site.supports_rfc5780)
            .collect()
    }

    /// 返回全部已解析且宣告 `supports_rfc5780 == true` 的双端口地址对（同一地址族）。
    pub fn resolved_rfc5780_pairs(&self) -> Vec<[std::net::SocketAddr; 2]> {
        self.resolved_stun_sites
            .iter()
            .filter(|site| site.supports_rfc5780 && site.addrs.len() >= 2)
            .map(|site| [site.addrs[0], site.addrs[1]])
            .collect()
    }

    /// 写入或合并站点元数据，避免重复记录并保留最强的 `supports_rfc5780` 能力声明。
    fn record_stun_site_meta(&mut self, id: &str, host: &str, ports: [u16; 2], rfc5780: bool) {
        let id = id.trim();
        let host_norm = normalized_host(host);
        if let Some(existing) = self
            .stun_sites
            .iter_mut()
            .find(|site| normalized_host(&site.host) == host_norm && site.ports == ports)
        {
            if existing.id.is_empty() && !id.is_empty() {
                existing.id = id.to_owned();
            }
            existing.supports_rfc5780 |= rfc5780;
            return;
        }
        if self.stun_sites.len() < MAX_STUN_HOSTS {
            self.stun_sites.push(StunSiteMeta {
                id: id.to_owned(),
                host: host.to_owned(),
                ports,
                supports_rfc5780: rfc5780,
            });
        }
    }

    /// 按地址族拆分并记录解析后的 STUN 站点，保持确定性排序避免触发无谓端点重建。
    fn record_resolved_site(
        &mut self,
        id: &str,
        host: &str,
        ips: Vec<IpAddr>,
        ports: [u16; 2],
        supports_rfc5780: bool,
    ) {
        for is_ipv6 in [false, true] {
            let mut addrs = Vec::new();
            for ip in ips.iter().copied().filter(|ip| ip.is_ipv6() == is_ipv6) {
                for port in ports {
                    let sa = std::net::SocketAddr::new(ip, port);
                    if port != 0 && !addrs.contains(&sa) {
                        addrs.push(sa);
                    }
                }
            }
            if addrs.is_empty() {
                continue;
            }
            addrs.sort_unstable();
            let host_norm = normalized_host(host);
            if let Some(existing) = self
                .resolved_stun_sites
                .iter_mut()
                .find(|site| normalized_host(&site.host) == host_norm && site.is_ipv6 == is_ipv6)
            {
                for addr in addrs {
                    if !existing.addrs.contains(&addr) {
                        existing.addrs.push(addr);
                    }
                }
                existing.addrs.sort_unstable();
                existing.supports_rfc5780 |= supports_rfc5780;
                if existing.id.is_empty() && !id.is_empty() {
                    existing.id = id.trim().to_owned();
                }
            } else {
                self.resolved_stun_sites.push(ResolvedStunSite {
                    id: id.trim().to_owned(),
                    host: host.to_owned(),
                    is_ipv6,
                    addrs,
                    supports_rfc5780,
                });
            }
        }
        self.resolved_stun_sites.sort_by(|a, b| {
            normalized_host(&a.host)
                .cmp(&normalized_host(&b.host))
                .then_with(|| a.is_ipv6.cmp(&b.is_ipv6))
                .then_with(|| a.addrs.cmp(&b.addrs))
        });
    }

    /// 忽略禁用端口与重复记录，保留通告顺序供步长分析。
    fn add_ports(&mut self, ip: std::net::IpAddr, ports: [u16; 2]) {
        for port in ports {
            let addr = std::net::SocketAddr::new(ip, port);
            if port != 0
                && self.stun_addrs.len() < MAX_STUN_ADDRS
                && !self.stun_addrs.contains(&addr)
            {
                self.stun_addrs.push(addr);
            }
        }
    }

    /// 将解析结果写入站点列表：先全量合并，再按 `(IP, 端口)` 排序去重并截断。
    ///
    /// 关键约束：**不能**在合并阶段按完成顺序截断，否则同一组地址在 DNS 返回顺序不同时会得出
    /// 不同子集，从而触发不必要的端点重建（审计 P1-04）。
    pub(crate) fn merge_resolved_stun_sites(&mut self, resolved: Vec<(Vec<IpAddr>, [u16; 2])>) {
        for (ips, ports) in resolved {
            for ip in ips {
                for port in ports {
                    let addr = std::net::SocketAddr::new(ip, port);
                    if port != 0 && !self.stun_addrs.contains(&addr) {
                        self.stun_addrs.push(addr);
                    }
                }
            }
        }
        self.stun_addrs.sort_unstable();
        self.stun_addrs.dedup();
        self.stun_addrs.truncate(MAX_STUN_ADDRS);
    }

    /// 对端点绑定施加独立 DNS 预算，离线时沿用国内 STUN 回退；多站点域名并发解析并使用总预算，
    /// 并同步保留每个站点的 `id`、地址族、双端口与 `supports_rfc5780` 元数据。
    pub(crate) async fn resolve_stun_host(&mut self) {
        let mut entries = self.stun_hosts.clone();
        if let Some(legacy) = self.stun_host.clone()
            && !entries.contains(&legacy)
            && entries.len() < MAX_STUN_HOSTS
        {
            entries.push(legacy);
        }
        if entries.is_empty() {
            return;
        }
        let meta_snapshot = self.stun_sites.clone();
        let resolved_named =
            resolve_hosts_with_budget_named(entries, STUN_DNS_BUDGET, |host| async move {
                let addrs = tokio::net::lookup_host((host.as_str(), 0)).await.ok()?;
                Some(addrs.map(|addr| addr.ip()).collect::<Vec<_>>())
            })
            .await;
        let mut raw_pairs = Vec::with_capacity(resolved_named.len());
        for (host, ips, ports) in resolved_named {
            let meta = meta_snapshot
                .iter()
                .find(|m| normalized_host(&m.host) == normalized_host(&host) && m.ports == ports);
            let id = meta.map(|m| m.id.as_str()).unwrap_or("");
            let rfc5780 = meta.is_some_and(|m| m.supports_rfc5780);
            self.record_resolved_site(id, &host, ips.clone(), ports, rfc5780);
            raw_pairs.push((ips, ports));
        }
        self.merge_resolved_stun_sites(raw_pairs);
    }
}

