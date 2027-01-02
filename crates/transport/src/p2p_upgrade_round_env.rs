//! 升级轮次本地网络环境采集、多套接字绑定与 STUN V3 观测。
//!
//! @author kongweiguang

use std::net::{IpAddr, SocketAddr};

use nndesk_application::AppError;
use nndesk_domain::{NatProfileV3, PunchRole, Reachability, TraversalPlan, TraversalResourceLimit};
use nndesk_protocol::PunchMode;
use tokio::net::UdpSocket;

use crate::{
    oob_punch_engine::bind_punch_sockets,
    p2p_upgrade_round_types::{
        ObservedSocket, RoundContext, RoundEnvironment, append_ipv6, build_v3_direct_candidates,
        desired_extra_sockets, stun_v3_evidence_to_nat_profile_v3,
    },
    stun::{ObserveSocketV3Options, StunTopologyProbe, observe_socket_v3, probe_preferred_routes},
    traversal_resources::{RoundDescriptorGuard, TraversalResourceBudget},
};

impl RoundContext {
    /// 端点缓存、中继端口与 RFC 5780 站点来自同一代配置，网卡枚举与异步探测都在解锁后执行。
    pub(crate) fn environment(&self) -> RoundEnvironment {
        let (endpoint, stun, resolved_sites, cached) = {
            let state = self.endpoint.read().unwrap_or_else(|p| p.into_inner());
            (
                state.endpoint.clone(),
                state.relay_hint.stun_addrs.clone(),
                state.relay_hint.resolved_stun_sites.clone(),
                state.stun.snapshot(),
            )
        };
        let mut rfc5780_sites = Vec::new();
        let mut ipv6_stun_targets = Vec::new();
        for site in resolved_sites {
            if site.is_ipv6 {
                for addr in &site.addrs {
                    if addr.is_ipv6() && !ipv6_stun_targets.contains(addr) {
                        ipv6_stun_targets.push(*addr);
                    }
                }
            } else if site.supports_rfc5780 && site.addrs.len() >= 2 {
                rfc5780_sites.push([site.addrs[0], site.addrs[1]]);
            }
        }
        let excluded = crate::net_env::detect_local_tun_ips();
        let ips = crate::net_env::sanitize_direct_socket_addrs_excluding(
            endpoint.addr().ip_addrs().copied(),
            &excluded,
        )
        .into_iter()
        .map(|addr| addr.ip())
        .collect();
        RoundEnvironment {
            ips,
            excluded,
            stun,
            rfc5780_sites,
            ipv6_stun_targets,
            cached,
        }
    }

    /// 在同一个实际打洞套接字上执行新鲜 V3/V2 STUN 观测，保留 RFC 5780 过滤证据与真实 IPv6 可达性。
    pub(crate) async fn observe(
        &self,
        socket: &UdpSocket,
        env: &RoundEnvironment,
        use_v3: bool,
    ) -> Result<ObservedSocket, AppError> {
        let (probe, mut profile_v3) = if self.loopback {
            let p = StunTopologyProbe::default();
            let v3 = NatProfileV3 {
                generation: 1,
                ipv4_udp: Reachability::Confirmed,
                ipv6_udp: Reachability::Unknown,
                ..Default::default()
            };
            (p, v3)
        } else if use_v3 {
            let options = ObserveSocketV3Options {
                generation: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs().max(1))
                    .unwrap_or(1),
                extra_stun_addrs: env.stun.clone(),
                rfc5780_sites: env.rfc5780_sites.clone(),
                ipv6_stun_targets: env.ipv6_stun_targets.clone(),
                enable_stride_probe: true,
                overall_budget: None,
            };
            let obs = observe_socket_v3(socket, &options).await;
            let v3 = stun_v3_evidence_to_nat_profile_v3(&obs.evidence);
            (obs.probe, v3)
        } else {
            let p = probe_preferred_routes(socket, &env.stun).await;
            let v3 = stun_v3_evidence_to_nat_profile_v3(&p.v3_evidence);
            (p, v3)
        };
        let port = socket
            .local_addr()
            .map_err(|err| AppError::Transport(err.to_string()))?
            .port();
        let mut profile = probe.to_nat_profile();
        let mut v2_addrs: Vec<SocketAddr> = Vec::new();
        for obs in &probe.observations {
            if !v2_addrs.contains(&obs.mapped_addr) {
                v2_addrs.push(obs.mapped_addr);
            }
        }
        if let Some(external) = probe.external_addr
            && !v2_addrs.contains(&external)
        {
            v2_addrs.push(external);
        }
        if self.loopback {
            v2_addrs.push(SocketAddr::from(([127, 0, 0, 1], port)));
        }
        for ip in &env.ips {
            if ip.is_ipv4() && (!ip.is_loopback() || self.loopback) && !env.excluded.contains(ip) {
                let addr = SocketAddr::new(*ip, port);
                if !v2_addrs.contains(&addr) {
                    v2_addrs.push(addr);
                }
            }
        }

        let mut legacy_addrs = probe.initial_candidate_addrs();
        legacy_addrs.extend(v2_addrs.iter().copied());
        if probe.topology == crate::stun::StunNatTopology::Unknown {
            // 旧协议兼容：仅用于 V1 候选提示，不把缓存映射写入新 V2/V3 档案候选。
            legacy_addrs.extend(
                env.cached
                    .predicted_external_addrs()
                    .into_iter()
                    .filter(|addr| !addr.ip().is_unspecified()),
            );
        }

        let mut ipv6_socket = None;
        let has_ipv6 = !self.loopback && env.ips.iter().any(IpAddr::is_ipv6);
        let mut v2_candidates: Vec<String> = v2_addrs
            .into_iter()
            .filter(|addr| !addr.ip().is_unspecified())
            .map(|addr| addr.to_string())
            .collect();
        let mut v3_candidates =
            build_v3_direct_candidates(&probe, &env.ips, &env.excluded, port, self.loopback);
        let mut legacy_candidates: Vec<String> = legacy_addrs
            .into_iter()
            .filter(|addr| !addr.ip().is_unspecified())
            .map(|addr| addr.to_string())
            .collect();
        if has_ipv6 {
            match bind_punch_sockets(PunchMode::ConeDirect, 1, true).await {
                Ok(mut v6) => {
                    let v6_socket = v6.remove(0);
                    let v6_port = v6_socket
                        .local_addr()
                        .map_err(|err| AppError::Transport(err.to_string()))?
                        .port();
                    append_ipv6(&mut v2_candidates, &env.ips, v6_port);
                    append_ipv6(&mut v3_candidates, &env.ips, v6_port);
                    append_ipv6(&mut legacy_candidates, &env.ips, v6_port);
                    profile.ipv6_udp_reachable = true;
                    // V3 严格不因 bind([::]:0) 成功就标 Confirmed；保持 observe_socket_v3 真实结果。
                    let _ = &mut profile_v3.ipv6_udp;
                    ipv6_socket = Some(v6_socket);
                }
                Err(err) => tracing::debug!(%err, "IPv6 候选不可用，沿用本轮 IPv4 映射"),
            }
        }
        v2_candidates.truncate(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES);
        v3_candidates.truncate(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES);
        legacy_candidates.truncate(nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES);
        Ok(ObservedSocket {
            probe,
            profile,
            profile_v3,
            v2_candidates,
            v3_candidates,
            legacy_candidates,
            ipv6_socket,
        })
    }

    /// 按计划角色组成套接字集合：稳定端仅保留单 IPv4 套接字，困难端按预算扩容（Desktop 160 / Mobile 64）。
    pub(crate) async fn allocate_sockets(
        &self,
        primary: UdpSocket,
        ipv6: Option<UdpSocket>,
        plan: Option<&TraversalPlan>,
        role: PunchRole,
        legacy_mode: Option<PunchMode>,
        resource_limit: TraversalResourceLimit,
    ) -> Result<(Vec<UdpSocket>, usize, Option<RoundDescriptorGuard>), AppError> {
        let _ = legacy_mode;
        let desired_extra = desired_extra_sockets(plan, role);
        let desired_ipv4_total = 1usize
            .saturating_add(desired_extra)
            .min(usize::from(resource_limit.max_sockets));
        // V2 的额外 IPv4 池已包含双侧预测的辅助 socket，不能再次分配 aux。
        let need_aux = false;
        let budget = TraversalResourceBudget::for_profile(
            crate::traversal_resources::TraversalResourceProfile::Custom(resource_limit),
        );
        let allocated = budget
            .allocate_round_sockets(
                primary,
                desired_ipv4_total,
                need_aux,
                ipv6,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;
        let (sockets, actual_ipv4, guard) = allocated.into_parts();
        Ok((sockets, actual_ipv4, Some(guard)))
    }

}
