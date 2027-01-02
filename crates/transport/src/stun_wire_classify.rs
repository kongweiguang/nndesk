//! 多异源 STUN 样本零矛盾全局 EIM 分类核心（消除 False-EIM 误判与保留多出口 CGNAT 证据）。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use nndesk_domain::{FilteringBehavior, MappingBehavior, PortAllocation};

use crate::{
    stun_wire::is_valid_public_ipv4_mapping,
    stun_wire_stride::{
        build_egress_observation, detect_adaptive_stride, detect_diff_ip_mapped_divergence,
        detect_same_ip_port_sensitivity, detect_sequential_window,
    },
    stun_wire_types::{
        MAX_STUN_EGRESS_SUMMARIES, StunEgressBehavior, StunEgressObservation, StunNatTopology,
        StunObservationSample, StunPortAllocationV3, StunReachability, StunServerObservation,
        StunTopologyProbe, StunV3Evidence,
    },
};

/// 带显式网络代际标签的完整样本分类入口。
pub fn classify_stun_samples_with_generation(
    local_port: u16,
    generation: u64,
    samples: &[StunObservationSample],
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    // 1) 按逻辑事务 ID 去重重传，并保持原始发包顺序（send_order）。
    let mut seen_tx: HashSet<[u8; 12]> = HashSet::new();
    let mut valid_samples: Vec<StunObservationSample> = Vec::with_capacity(samples.len());
    for sample in samples {
        if !is_valid_public_ipv4_mapping(sample.mapped_addr) {
            continue;
        }
        // 全零事务 ID 仅允许测试人工合成时按 (server_addr, mapped_addr) 去重。
        let is_synthetic_tx = sample.logical_tx_id == [0u8; 12];
        if !is_synthetic_tx && !seen_tx.insert(sample.logical_tx_id) {
            continue;
        }
        if is_synthetic_tx
            && valid_samples.iter().any(|existing| {
                existing.server_addr == sample.server_addr
                    && existing.mapped_addr == sample.mapped_addr
            })
        {
            continue;
        }
        valid_samples.push(*sample);
    }
    valid_samples.sort_by_key(|s| s.send_order);

    let mut legacy_obs = Vec::with_capacity(valid_samples.len());
    for sample in &valid_samples {
        let obs = StunServerObservation {
            server_ip: sample.server_addr.ip(),
            mapped_addr: sample.mapped_addr,
        };
        if !legacy_obs.contains(&obs) {
            legacy_obs.push(obs);
        }
    }

    if valid_samples.is_empty() {
        return StunTopologyProbe {
            local_port,
            v3_evidence: StunV3Evidence {
                generation,
                ..Default::default()
            },
            ..Default::default()
        };
    }

    // 2) 汇总所有公网 IPv4 出口（保留最多 16 个，绝不丢弃多出口 CGNAT）。
    let mut server_ips_all: HashSet<IpAddr> = HashSet::new();
    let mut mapped_addrs_all: HashMap<SocketAddr, HashSet<IpAddr>> = HashMap::new();
    let mut samples_by_ip: Vec<(Ipv4Addr, Vec<StunObservationSample>)> = Vec::new();
    let mut ip_index: HashMap<Ipv4Addr, usize> = HashMap::new();
    let mut same_dest_mapped: HashMap<SocketAddr, HashSet<SocketAddr>> = HashMap::new();
    let mut same_dest_ips: HashMap<SocketAddr, HashSet<Ipv4Addr>> = HashMap::new();

    for sample in &valid_samples {
        let server_ip = sample.server_addr.ip();
        server_ips_all.insert(server_ip);
        mapped_addrs_all
            .entry(sample.mapped_addr)
            .or_default()
            .insert(server_ip);
        if sample.server_addr.port() != 0 {
            same_dest_mapped
                .entry(sample.server_addr)
                .or_default()
                .insert(sample.mapped_addr);
        }
        if let IpAddr::V4(pub_ip) = sample.mapped_addr.ip() {
            if sample.server_addr.port() != 0 {
                same_dest_ips
                    .entry(sample.server_addr)
                    .or_default()
                    .insert(pub_ip);
            }
            if let Some(&idx) = ip_index.get(&pub_ip) {
                samples_by_ip[idx].1.push(*sample);
            } else {
                let idx = samples_by_ip.len();
                ip_index.insert(pub_ip, idx);
                samples_by_ip.push((pub_ip, vec![*sample]));
            }
        }
    }

    let distinct_public_ip_count = samples_by_ip.len();
    let public_ipv4_count = distinct_public_ip_count.min(MAX_STUN_EGRESS_SUMMARIES) as u8;

    // 3) 检查是否存在目的 IP+端口 级别的 ADM / APDM 区分证据。
    let (has_same_ip_diff_port_diff_mapped, has_same_ip_diff_port_same_mapped) =
        detect_same_ip_port_sensitivity(&valid_samples);
    let has_diff_ip_diff_mapped = detect_diff_ip_mapped_divergence(&valid_samples);
    let has_time_varying_ip = same_dest_ips.values().any(|ips| ips.len() >= 2);

    // 4) 构造逐出口摘要（按观测强度保留最多 16 个）。
    let mut egresses: Vec<StunEgressObservation> =
        Vec::with_capacity(distinct_public_ip_count.min(MAX_STUN_EGRESS_SUMMARIES));
    for (pub_ip, ip_samples) in &samples_by_ip {
        egresses.push(build_egress_observation(
            local_port,
            *pub_ip,
            ip_samples,
            has_same_ip_diff_port_diff_mapped,
            has_same_ip_diff_port_same_mapped,
            has_diff_ip_diff_mapped,
        ));
    }
    // 超过 16 个极罕见出口时优先保留证据最强的 16 个。
    if egresses.len() > MAX_STUN_EGRESS_SUMMARIES {
        egresses.sort_by_key(|e| {
            (
                std::cmp::Reverse(e.distinct_server_count),
                std::cmp::Reverse(e.sample_count),
                std::cmp::Reverse(e.confidence),
            )
        });
        egresses.truncate(MAX_STUN_EGRESS_SUMMARIES);
    }

    // 选出首选共识出口索引（仅作为独立出口排序，绝不冒充全局 EIM）。
    let preferred_egress = egresses
        .iter()
        .enumerate()
        .max_by_key(|(_, e)| {
            (
                e.distinct_server_count >= 2 && e.consistent_mapped_addr.is_some(),
                e.distinct_server_count,
                e.sample_count,
                e.consistent_mapped_addr.is_some(),
                e.confidence,
            )
        })
        .map(|(idx, _)| idx as u8);

    // 5) 严格判定 global_mapping：EIM 必须 >= 2 个不同 server_ip 且全部观测零矛盾！
    if mapped_addrs_all.len() == 1
        && let Some((&single_addr, servers)) = mapped_addrs_all.iter().next()
    {
        let port_preserved = single_addr.port() == local_port;
        if servers.len() >= 2 {
            // 零矛盾 + 多异源确认：唯一允许判定 EndpointIndependent 的路径。
            let egress_idx = preferred_egress.unwrap_or(0) as usize;
            if let Some(egress) = egresses.get_mut(egress_idx) {
                egress.mapping = MappingBehavior::EndpointIndependent;
                egress.allocation = if port_preserved {
                    StunPortAllocationV3::Preserved
                } else {
                    StunPortAllocationV3::Unknown
                };
                egress.confidence = 90;
            }
            let evidence = StunV3Evidence {
                generation,
                global_mapping: MappingBehavior::EndpointIndependent,
                filtering: FilteringBehavior::Unknown,
                egress_behavior: StunEgressBehavior::SingleObserved,
                preferred_egress,
                egresses,
                ipv4_udp: StunReachability::Confirmed,
                ipv6_udp: StunReachability::Unknown,
                confidence: 90,
            };
            return StunTopologyProbe {
                local_port,
                topology: StunNatTopology::Cone,
                external_addr: Some(single_addr),
                confirmed_cone: true,
                port_preserved,
                port_stride: None,
                observations: legacy_obs,
                mapping: MappingBehavior::EndpointIndependent,
                filtering: FilteringBehavior::Unknown,
                allocation: if port_preserved {
                    PortAllocation::Preserved
                } else {
                    PortAllocation::Unknown
                },
                public_ipv4_count,
                confidence: 90,
                samples: valid_samples,
                v3_evidence: evidence,
            };
        }

        // 单服务器 IP（含单台双端口回送完全相同映射）：保持 Unknown，绝不升 EIM 也绝不误判 Symmetric。
        let confidence = if valid_samples.len() >= 2 { 25 } else { 20 };
        let evidence = StunV3Evidence {
            generation,
            global_mapping: MappingBehavior::Unknown,
            filtering: FilteringBehavior::Unknown,
            egress_behavior: StunEgressBehavior::SingleObserved,
            preferred_egress,
            egresses,
            ipv4_udp: StunReachability::Confirmed,
            ipv6_udp: StunReachability::Unknown,
            confidence,
        };
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Unknown,
            external_addr: Some(single_addr),
            confirmed_cone: false,
            port_preserved,
            port_stride: None,
            observations: legacy_obs,
            mapping: MappingBehavior::Unknown,
            filtering: FilteringBehavior::Unknown,
            allocation: PortAllocation::Unknown,
            public_ipv4_count,
            confidence,
            samples: valid_samples,
            v3_evidence: evidence,
        };
    }

    // 6) 存在矛盾映射（mapped_addrs_all.len() >= 2）：严禁判定 EndpointIndependent！
    if distinct_public_ip_count == 1 {
        let ports: Vec<u16> = valid_samples
            .iter()
            .map(|sample| sample.mapped_addr.port())
            .collect();
        let stride = detect_adaptive_stride(&ports);
        let legacy_allocation = match stride {
            Some((delta, confidence, deviation)) => PortAllocation::Sequential {
                stride: delta,
                confidence,
                deviation,
            },
            None => PortAllocation::Randomized,
        };
        let window_alloc = detect_sequential_window(&ports);
        // 有明确目的端口时精确区分 ADM 与 APDM；否则保守归为 APDM。
        let global_mapping = if has_same_ip_diff_port_diff_mapped {
            MappingBehavior::AddressPortDependent
        } else if has_same_ip_diff_port_same_mapped && has_diff_ip_diff_mapped {
            MappingBehavior::AddressDependent
        } else {
            MappingBehavior::AddressPortDependent
        };
        let confidence = if stride.is_some() || window_alloc.is_some() {
            75
        } else {
            60
        };
        if let Some(egress) = egresses.first_mut() {
            egress.mapping = global_mapping;
            if let Some(window) = window_alloc {
                egress.allocation = window;
            }
            egress.confidence = confidence;
        }
        let egress_behavior = if same_dest_mapped.values().any(|m| m.len() >= 2) {
            StunEgressBehavior::TimeVarying
        } else {
            StunEgressBehavior::SingleObserved
        };
        let evidence = StunV3Evidence {
            generation,
            global_mapping,
            filtering: FilteringBehavior::Unknown,
            egress_behavior,
            preferred_egress,
            egresses,
            ipv4_udp: StunReachability::Confirmed,
            ipv6_udp: StunReachability::Unknown,
            confidence,
        };
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Symmetric,
            external_addr: valid_samples.last().map(|s| s.mapped_addr),
            confirmed_cone: false,
            port_preserved: false,
            port_stride: stride.map(|(delta, _, _)| delta),
            observations: legacy_obs,
            mapping: global_mapping,
            filtering: FilteringBehavior::Unknown,
            allocation: legacy_allocation,
            public_ipv4_count,
            confidence,
            samples: valid_samples,
            v3_evidence: evidence,
        };
    }

    // 多公网出口（如 2 国内一致 + 1 海外矛盾，或 9 IP CGNAT 出口池）：
    // - global_mapping 严格保持 Unknown（绝不晋升全局 EIM，绝不凭地理猜测 VPN）；
    // - preferred_egress 保留共识最强的出口摘要供诊断与后续目标特定探测使用。
    let egress_behavior = if has_time_varying_ip {
        StunEgressBehavior::TimeVarying
    } else {
        StunEgressBehavior::DestinationDependent
    };
    let preferred_consensus = preferred_egress
        .and_then(|idx| egresses.get(idx as usize))
        .filter(|e| e.distinct_server_count >= 2)
        .and_then(|e| e.consistent_mapped_addr);

    let (topology, external_addr, confidence) = if let Some(consensus_addr) = preferred_consensus {
        // 存在局部多异源共识但同时存在矛盾出口：拓扑诚实标为 Unknown（非 Cone，非 confirmed_cone），
        // 保留 consensus_addr 为 external_addr 与 preferred_egress 供参考。
        (StunNatTopology::Unknown, Some(consensus_addr), 45)
    } else {
        // 多出口且无任何共识（典型按目的哈希的多 IP CGNAT 池）。
        (
            StunNatTopology::Symmetric,
            valid_samples.last().map(|s| s.mapped_addr),
            35,
        )
    };

    let evidence = StunV3Evidence {
        generation,
        global_mapping: MappingBehavior::Unknown,
        filtering: FilteringBehavior::Unknown,
        egress_behavior,
        preferred_egress,
        egresses,
        ipv4_udp: StunReachability::Confirmed,
        ipv6_udp: StunReachability::Unknown,
        confidence,
    };

    StunTopologyProbe {
        local_port,
        topology,
        external_addr,
        confirmed_cone: false,
        port_preserved: false,
        port_stride: None,
        observations: legacy_obs,
        mapping: MappingBehavior::Unknown,
        filtering: FilteringBehavior::Unknown,
        allocation: if preferred_consensus.is_some() {
            PortAllocation::Unknown
        } else {
            PortAllocation::Randomized
        },
        public_ipv4_count,
        confidence,
        samples: valid_samples,
        v3_evidence: evidence,
    }
}


