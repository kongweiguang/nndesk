//! STUN 多出口观测摘要构建、ADM/APDM 区分与抖动顺序端口窗口识别。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use nndesk_domain::MappingBehavior;

use crate::stun_wire_types::{
    StunEgressObservation, StunObservationSample, StunPortAllocationV3,
};

/// 统计同一目的 IP 在不同目的端口上的映射是否变化（区分 ADM 与 APDM 的核心证据）。
pub(crate) fn detect_same_ip_port_sensitivity(samples: &[StunObservationSample]) -> (bool, bool) {
    let mut by_server_ip: HashMap<IpAddr, Vec<(u16, SocketAddr)>> = HashMap::new();
    for s in samples {
        if s.server_addr.port() == 0 {
            continue;
        }
        by_server_ip
            .entry(s.server_addr.ip())
            .or_default()
            .push((s.server_addr.port(), s.mapped_addr));
    }
    let mut diff_port_diff_mapped = false;
    let mut diff_port_same_mapped = false;
    for entries in by_server_ip.values() {
        for i in 0..entries.len() {
            for j in (i + 1)..entries.len() {
                let (p1, m1) = entries[i];
                let (p2, m2) = entries[j];
                if p1 != p2 {
                    if m1 != m2 {
                        diff_port_diff_mapped = true;
                    } else {
                        diff_port_same_mapped = true;
                    }
                }
            }
        }
    }
    (diff_port_diff_mapped, diff_port_same_mapped)
}

/// 检查不同目的 IP 之间是否出现映射差异。
pub(crate) fn detect_diff_ip_mapped_divergence(samples: &[StunObservationSample]) -> bool {
    for i in 0..samples.len() {
        for j in (i + 1)..samples.len() {
            if samples[i].server_addr.ip() != samples[j].server_addr.ip()
                && samples[i].mapped_addr != samples[j].mapped_addr
            {
                return true;
            }
        }
    }
    false
}

/// 构建单个公网 IPv4 出口的汇总档案（含 `SequentialWindow` 与出口内共识统计）。
pub(crate) fn build_egress_observation(
    local_port: u16,
    public_ip: Ipv4Addr,
    samples: &[StunObservationSample],
    global_same_ip_diff_port_diff: bool,
    global_same_ip_diff_port_same: bool,
    global_diff_ip_diff: bool,
) -> StunEgressObservation {
    let mut by_addr: HashMap<SocketAddr, HashSet<IpAddr>> = HashMap::new();
    let mut ports = Vec::with_capacity(samples.len());
    for s in samples {
        by_addr
            .entry(s.mapped_addr)
            .or_default()
            .insert(s.server_addr.ip());
        ports.push(s.mapped_addr.port());
    }
    let (best_addr, best_servers) = by_addr
        .iter()
        .max_by_key(|(_, servers)| servers.len())
        .map(|(&addr, servers)| (addr, servers.len()))
        .unwrap_or((SocketAddr::from((public_ip, 0)), 0));
    let consistent_mapped_addr = (by_addr.len() == 1).then_some(best_addr);
    let latest_port = samples.last().map(|s| s.mapped_addr.port()).unwrap_or(0);
    let sample_count = samples.len().min(u8::MAX as usize) as u8;
    let distinct_server_count = best_servers.min(u8::MAX as usize) as u8;

    let (mapping, allocation, confidence) = if by_addr.len() == 1 {
        let preserved = best_addr.port() == local_port;
        let alloc = if preserved {
            StunPortAllocationV3::Preserved
        } else {
            StunPortAllocationV3::Unknown
        };
        if best_servers >= 2 {
            (MappingBehavior::EndpointIndependent, alloc, 80)
        } else {
            (MappingBehavior::Unknown, alloc, 25)
        }
    } else {
        let window = detect_sequential_window(&ports);
        let (alloc, conf) = match window {
            Some(w @ StunPortAllocationV3::SequentialWindow { confidence, .. }) => (w, confidence),
            Some(other) => (other, 50),
            None => (StunPortAllocationV3::Randomized, 45),
        };
        let mapping = if global_same_ip_diff_port_diff {
            MappingBehavior::AddressPortDependent
        } else if global_same_ip_diff_port_same && global_diff_ip_diff {
            MappingBehavior::AddressDependent
        } else {
            MappingBehavior::AddressPortDependent
        };
        (mapping, alloc, conf)
    };

    StunEgressObservation {
        public_ip,
        mapping,
        allocation,
        latest_port,
        sample_count,
        confidence,
        distinct_server_count,
        consistent_mapped_addr,
    }
}

/// 识别带抖动的同向顺序端口分配窗口（例如实测 `111.48.134.218` 的 `+2..+15` 递增）。
///
/// 约束：
/// - 至少 2 个端口，且所有相邻差值同号、非零、可放入 `i16`；
/// - 常数步长上限 2048；带抖动递增要求最大步长 `<= 64` 且步长跨度 `<= 32`，
///   既能覆盖运营商 CGNAT 并发噪声，也能拒绝随机跳变端口。
pub fn detect_sequential_window(ports: &[u16]) -> Option<StunPortAllocationV3> {
    if ports.len() < 2 {
        return None;
    }
    let deltas: Vec<i32> = ports
        .windows(2)
        .map(|w| i32::from(w[1]) - i32::from(w[0]))
        .collect();
    if deltas.contains(&0) {
        return None;
    }
    let all_pos = deltas.iter().all(|&d| d > 0);
    let all_neg = deltas.iter().all(|&d| d < 0);
    if !all_pos && !all_neg {
        return None;
    }
    let mut sorted = deltas.clone();
    sorted.sort_unstable();
    let min_step_i32 = sorted[0];
    let max_step_i32 = sorted[sorted.len() - 1];
    let max_abs = min_step_i32.unsigned_abs().max(max_step_i32.unsigned_abs());
    if max_abs == 0 || max_abs > 2048 {
        return None;
    }
    let is_constant = min_step_i32 == max_step_i32;
    let spread = (max_step_i32 - min_step_i32) as u32;
    if !is_constant {
        if deltas.len() == 1 || max_abs > 64 || spread > 32 {
            return None;
        }
    } else if deltas.len() == 1 && max_abs > 16 {
        return None;
    }
    let median_step_i32 = if sorted.len().is_multiple_of(2) {
        let hi = sorted.len() / 2;
        (sorted[hi - 1] + sorted[hi]) / 2
    } else {
        sorted[sorted.len() / 2]
    };
    // 线缆掩码表示映射端口本身的奇偶性，与预测端的绝对端口检查一致。
    let mut parity_mask = 0u8;
    for &port in ports {
        if port.is_multiple_of(2) {
            parity_mask |= 0x01;
        } else {
            parity_mask |= 0x02;
        }
    }
    let confidence = if is_constant {
        match deltas.len() {
            1 => 55,
            2 => 72,
            _ => 85,
        }
    } else {
        match deltas.len() {
            2 => 55,
            3..=4 => 65,
            _ => 75,
        }
    };
    Some(StunPortAllocationV3::SequentialWindow {
        min_step: i16::try_from(min_step_i32).ok()?,
        max_step: i16::try_from(max_step_i32).ok()?,
        median_step: i16::try_from(median_step_i32).ok()?,
        parity_mask,
        sample_count: ports.len().min(u8::MAX as usize) as u8,
        confidence,
    })
}

/// 从观测序列提取旧版 V2 自适应主步长（保持与既有 `PortAllocation::Sequential` 兼容）。
pub(crate) fn detect_adaptive_stride(ports: &[u16]) -> Option<(i32, u8, u16)> {
    if ports.len() < 2 {
        return None;
    }
    let deltas: Vec<i32> = ports
        .windows(2)
        .map(|pair| i32::from(pair[1]) - i32::from(pair[0]))
        .collect();
    match deltas.len() {
        1 => {
            let delta = deltas[0];
            (1..=8).contains(&delta.abs()).then_some((delta, 55, 0))
        }
        2 => {
            let first = deltas[0];
            let second = deltas[1];
            if first != 0 && first == second && (1..=2048).contains(&first.abs()) {
                Some((first, 72, 0))
            } else if (first > 0) == (second > 0) && (first - second).abs() <= 2 {
                let average = (f64::from(first) + f64::from(second)) / 2.0;
                let stride = average.round_ties_even() as i32;
                let magnitude = stride.abs();
                if (8..=2048).contains(&magnitude) {
                    let deviation = first
                        .abs_diff(stride)
                        .max(second.abs_diff(stride))
                        .min(u16::MAX as u32) as u16;
                    Some((stride, 60, deviation))
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => {
            let n = ports.len() as f64;
            let mean_index = (n - 1.0) / 2.0;
            let mean_port = ports.iter().map(|port| f64::from(*port)).sum::<f64>() / n;
            let mut covariance = 0.0;
            let mut variance = 0.0;
            for (index, port) in ports.iter().enumerate() {
                let centered = index as f64 - mean_index;
                covariance += centered * (f64::from(*port) - mean_port);
                variance += centered * centered;
            }
            if variance <= 0.0 {
                return None;
            }
            let slope = covariance / variance;
            let stride = slope.round_ties_even() as i32;
            let magnitude = stride.unsigned_abs();
            if magnitude == 0 || magnitude > 2048 {
                return None;
            }
            let intercept = mean_port - f64::from(stride) * mean_index;
            let deviation = ports
                .iter()
                .enumerate()
                .map(|(index, port)| {
                    (f64::from(*port) - (intercept + f64::from(stride) * index as f64)).abs()
                })
                .fold(0.0_f64, f64::max)
                .ceil();
            let tolerance = (magnitude / 8).clamp(2, 8);
            if !deviation.is_finite() || deviation > f64::from(tolerance) {
                return None;
            }
            let confidence = if deviation == 0.0 { 85 } else { 65 };
            Some((stride, confidence, deviation as u16))
        }
    }
}

