//! OOB 打洞候选地址调度器（PunchSchedule）与对称/可除端口目标生成器。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use nndesk_domain::{MAX_V3_EGRESS_PROFILES, PunchRole, TraversalStrategy};
use nndesk_protocol::PunchMode;

use crate::{
    oob_punch_engine::{
        NOMINATION_GRACE_MAX, NOMINATION_GRACE_MIN, NOMINATION_GRACE_TICKS, OobPunchConfig,
        direct_target_priority, is_expansion_ip,
    },
    oob_punch_schedule::{
        build_two_phase_difficult_sequence, interleaved_birthday_targets,
        interleaved_divisible_targets,
    },
    oob_punch_wire::BIRTHDAY_TARGETS,
};

/// 有序探测路径计划：在绑定时一次性生成确定序列，纯测试可直接遍历同一计划统计预算。
#[derive(Clone, Debug, Default)]
pub struct PunchSchedule {
    sequence: Vec<(usize, SocketAddr)>,
    cursor: usize,
    /// 双侧可预测时承担逐序号预测的套接字：映射序号必须严格 = 预测序号。
    prediction_socket: Option<usize>,
    /// IPv4 备用套接字：仅承载 IPv4 直连候选/挑战/非窗口回复，避免污染预测序号。
    aux_socket: Option<usize>,
    /// IPv6 套接字：仅承载 IPv6 直连候选与回复，绝不混用 IPv4 备用套接字。
    aux_v6_socket: Option<usize>,
    /// 预测步骤目标集合，用于区分“序号内”与“序号外”发送。
    prediction_targets: HashSet<SocketAddr>,
}

impl PunchSchedule {
    /// 按配置与套接字地址族生成有序计划；调用方与测试共用同一调度真值源。
    pub fn new(config: &OobPunchConfig, socket_is_ipv6: &[bool]) -> Self {
        let strategy = effective_strategy(config);
        let role = effective_role(config);
        let first_v4 = socket_is_ipv6.iter().position(|v6| !*v6);
        let first_v6 = socket_is_ipv6.iter().position(|v6| *v6);
        let direct_pairs = build_direct_pairs(config, socket_is_ipv6, first_v4, first_v6);
        let mut sequence = Vec::new();
        let expansion_ips = expansion_ips(config);
        let v4_socket = first_v4.or(first_v6);
        let mut prediction_targets = HashSet::new();

        match strategy {
            TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
                sequence.extend(direct_pairs);
            }
            TraversalStrategy::PredictableStride => {
                if role == PunchRole::Difficult {
                    let pool: Vec<usize> = socket_is_ipv6
                        .iter()
                        .enumerate()
                        .filter_map(|(index, v6)| (!*v6).then_some(index))
                        .collect();
                    append_pool_sequence(
                        &mut sequence,
                        &direct_pairs,
                        &pool,
                        &stable_peer_targets(config, &expansion_ips),
                    );
                } else if let Some(socket) = v4_socket {
                    let predicted = divisible_targets(config, &expansion_ips);
                    append_single_socket_sequence(&mut sequence, &direct_pairs, socket, &predicted);
                } else {
                    sequence.extend(direct_pairs);
                }
            }
            TraversalStrategy::DualPredictable => {
                // 严格按地址族分离辅助套接字：绝不把 IPv6 候选路由到 IPv4 备用套接字。
                let aux_v4 = socket_is_ipv6
                    .iter()
                    .enumerate()
                    .filter_map(|(index, v6)| (!*v6).then_some(index))
                    .nth(1);
                if let Some(socket) = first_v4 {
                    // 双向可预测的根因修复（审计 P0-04）：预测目标按计划顺序**独占**主 IPv4 套接字，
                    // 一步一条新映射；IPv4 直连候选改由备用 IPv4 套接字发送，IPv6 直连候选走 first_v6。
                    let predicted = divisible_targets(config, &expansion_ips);
                    if predicted.is_empty() {
                        sequence.extend(direct_pairs);
                        return Self {
                            sequence,
                            cursor: 0,
                            prediction_socket: None,
                            aux_socket: None,
                            aux_v6_socket: first_v6,
                            prediction_targets,
                        };
                    }
                    for addr in &predicted {
                        prediction_targets.insert(*addr);
                    }
                    sequence.extend(predicted.iter().map(|addr| (socket, *addr)));
                    for (_, addr) in &direct_pairs {
                        if addr.is_ipv6() {
                            if let Some(v6) = first_v6 {
                                sequence.push((v6, *addr));
                            }
                        } else if let Some(aux) = aux_v4 {
                            sequence.push((aux, *addr));
                        }
                    }
                    return Self {
                        sequence,
                        cursor: 0,
                        prediction_socket: Some(socket),
                        aux_socket: aux_v4,
                        aux_v6_socket: first_v6,
                        prediction_targets,
                    };
                }
                sequence.extend(direct_pairs);
            }
            TraversalStrategy::AsymmetricBirthday => {
                if role == PunchRole::Difficult {
                    let pool: Vec<usize> = socket_is_ipv6
                        .iter()
                        .enumerate()
                        .filter_map(|(index, v6)| (!*v6).then_some(index))
                        .collect();
                    let targets = stable_peer_targets(config, &expansion_ips);
                    // V3 两阶段：困难端 Phase 1 严格先向单个最佳已验证 EIM 稳定端点每 socket 发 1 Ping。
                    build_two_phase_difficult_sequence(
                        &mut sequence,
                        &direct_pairs,
                        &pool,
                        &targets,
                    );
                } else if let Some(socket) = v4_socket {
                    let guesses = birthday_targets(config, &expansion_ips);
                    append_single_socket_sequence(&mut sequence, &direct_pairs, socket, &guesses);
                } else {
                    sequence.extend(direct_pairs);
                }
            }
        }
        Self {
            sequence,
            cursor: 0,
            prediction_socket: None,
            aux_socket: None,
            aux_v6_socket: first_v6,
            prediction_targets,
        }
    }

    /// 暴露完整有序计划供统计回归直接验证映射创建与互异端口预算。
    pub fn sequence(&self) -> &[(usize, SocketAddr)] {
        &self.sequence
    }

    /// 该套接字是否承担逐序号预测（映射序号敏感）。
    pub fn is_prediction_socket(&self, socket: usize) -> bool {
        self.prediction_socket == Some(socket)
    }

    /// 该目标是否属于计划内的预测步骤。
    pub fn is_prediction_target(&self, target: SocketAddr) -> bool {
        self.prediction_targets.contains(&target)
    }

    /// 备用 IPv4 套接字；没有备用套接字时返回 `None`。
    pub fn aux_socket(&self) -> Option<usize> {
        self.aux_socket
    }

    /// 预测窗口总步数：窗口内每步必须恰好消耗一条新映射。
    pub fn prediction_window(&self) -> usize {
        self.prediction_targets.len()
    }

    /// 把一次发送重定向到不污染预测序号且**地址族匹配**的套接字。
    ///
    /// 约束：
    /// - 只要预测窗口未走完，任何非预测目标的发送都会让本机 NAT 多消耗一条顺手分配，
    ///   使后续预测端口整体错位（审计 P0-04），所以窗口内直接返回 `None`（绝不丢弃回复，由调用方保留在队列）；
    /// - IPv6 目标绝不路由到 IPv4 备用套接字，IPv4 目标绝不路由到 IPv6 套接字。
    pub fn route_off_prediction(
        &self,
        socket: usize,
        target: SocketAddr,
        window_open: bool,
    ) -> Option<usize> {
        if !self.is_prediction_socket(socket) || self.is_prediction_target(target) {
            return Some(socket);
        }
        if window_open {
            return None;
        }
        let candidate_aux = if target.is_ipv6() {
            self.aux_v6_socket
        } else {
            self.aux_socket
        };
        Some(candidate_aux.filter(|aux| *aux != socket).unwrap_or(socket))
    }
}

/// 提名后的离场宽限：必须跨过一个对端提名重传周期，让丢包的一侧仍能再收到一次提名。
pub fn nomination_grace(interval: Duration) -> Duration {
    interval
        .saturating_mul(NOMINATION_GRACE_TICKS)
        .clamp(NOMINATION_GRACE_MIN, NOMINATION_GRACE_MAX)
}

impl Iterator for PunchSchedule {
    type Item = (usize, SocketAddr);

    /// 顺序取下一项；序列循环使用但稳定端第一遍保证覆盖全部互异猜测端口。
    fn next(&mut self) -> Option<Self::Item> {
        if self.sequence.is_empty() {
            return None;
        }
        let item = self.sequence[self.cursor % self.sequence.len()];
        self.cursor = self.cursor.wrapping_add(1);
        Some(item)
    }
}

fn effective_strategy(config: &OobPunchConfig) -> TraversalStrategy {
    if let Some(plan) = &config.effective_plan_v3 {
        return plan.strategy;
    }
    if let Some(plan) = &config.plan {
        return plan.strategy;
    }
    match config.mode {
        PunchMode::ConeDirect => TraversalStrategy::DirectCandidates,
        PunchMode::LinearStride => TraversalStrategy::PredictableStride,
        PunchMode::BirthdaySpray => TraversalStrategy::AsymmetricBirthday,
    }
}

fn effective_role(config: &OobPunchConfig) -> PunchRole {
    config.role.unwrap_or(PunchRole::Stable)
}

/// 提取远端可扩张公网 IPv4；显式字段优先，其次仅取公网单播/测试允许的环回别名，绝不含 LAN 与 IPv6。
fn expansion_ips(config: &OobPunchConfig) -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();
    for ip in &config.remote_public_ipv4 {
        if is_expansion_ip(IpAddr::V4(*ip), config.allow_loopback)
            && !ips.contains(ip)
            && ips.len() < MAX_V3_EGRESS_PROFILES
        {
            ips.push(*ip);
        }
    }
    if !ips.is_empty() {
        return ips;
    }
    let mut sorted = config.remote_candidates.clone();
    sorted.sort_by_key(|addr| direct_target_priority(addr.ip()));
    for addr in sorted {
        if let IpAddr::V4(v4) = addr.ip()
            && is_expansion_ip(addr.ip(), config.allow_loopback)
            && !ips.contains(&v4)
            && ips.len() < MAX_V3_EGRESS_PROFILES
        {
            ips.push(v4);
        }
    }
    ips
}

/// 直接候选去重排序并按地址族匹配持久套接字；IPv6/LAN 永不附加端口预测。
fn build_direct_pairs(
    config: &OobPunchConfig,
    _socket_is_ipv6: &[bool],
    first_v4: Option<usize>,
    first_v6: Option<usize>,
) -> Vec<(usize, SocketAddr)> {
    let mut targets = config.remote_candidates.clone();
    targets.sort_by_key(|addr| (direct_target_priority(addr.ip()), addr.port()));
    targets.dedup();
    let mut pairs = Vec::with_capacity(targets.len());
    for addr in targets {
        let socket = if addr.is_ipv6() { first_v6 } else { first_v4 };
        if let Some(socket) = socket {
            pairs.push((socket, addr));
        }
    }
    pairs
}

/// 稳定端向远端公网 IPv4 **交错**发送预测窗口（修复 IP#0 独占全部 64 槽位缺陷）。
fn divisible_targets(config: &OobPunchConfig, expansion_ips: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let limit = config
        .effective_plan_v3
        .as_ref()
        .map(|p| usize::from(p.max_predicted_targets))
        .filter(|c| *c > 0)
        .unwrap_or(64);
    let fallback_bases: Vec<SocketAddr> = config
        .remote_candidates
        .iter()
        .copied()
        .filter(|base| is_expansion_ip(base.ip(), config.allow_loopback))
        .collect();
    interleaved_divisible_targets(
        expansion_ips,
        &config.remote_predicted_ports,
        config.remote_port_stride,
        &fallback_bases,
        limit,
    )
}

/// 稳定端有界互素步长猜端口；跨公网 IP 交错喷射且每个 IP 使用独立置换种子 `seed ^ hash(ip)`。
fn birthday_targets(config: &OobPunchConfig, expansion_ips: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let total = config
        .effective_plan_v3
        .as_ref()
        .map(|plan| usize::from(plan.stable_guess_count))
        .or_else(|| {
            config
                .plan
                .as_ref()
                .map(|plan| usize::from(plan.stable_guess_count))
        })
        .filter(|count| *count > 0)
        .unwrap_or(BIRTHDAY_TARGETS);
    interleaved_birthday_targets(config.session_nonce, total, expansion_ips)
}

/// 困难端瞄准的同一批稳定对端精确端点：远端公网 IPv4 的观测候选地址，按预算截断。
fn stable_peer_targets(config: &OobPunchConfig, expansion_ips: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let matches_public = |addr: &SocketAddr| {
        expansion_ips.is_empty()
            || matches!(addr.ip(), IpAddr::V4(v4) if expansion_ips.contains(&v4))
    };
    let mut candidates = config.remote_candidates.clone();
    candidates.sort_by_key(|addr| (direct_target_priority(addr.ip()), addr.port()));
    for addr in &candidates {
        if addr.is_ipv4() && matches_public(addr) && seen.insert(*addr) {
            targets.push(*addr);
            if targets.len() >= 4 {
                return targets;
            }
        }
    }
    if targets.is_empty() {
        for addr in candidates {
            if addr.is_ipv4() && seen.insert(addr) {
                targets.push(addr);
                if targets.len() >= 4 {
                    break;
                }
            }
        }
    }
    targets
}

/// 单持久套接字：先快速覆盖直接候选，再覆盖互异猜测/预测，两者交错保留 LAN/IPv6 自愈机会。
fn append_single_socket_sequence(
    sequence: &mut Vec<(usize, SocketAddr)>,
    direct_pairs: &[(usize, SocketAddr)],
    socket: usize,
    expansion_targets: &[SocketAddr],
) {
    for &pair in direct_pairs {
        sequence.push(pair);
    }
    if expansion_targets.is_empty() {
        return;
    }
    for (index, addr) in expansion_targets.iter().enumerate() {
        sequence.push((socket, *addr));
        if (index + 1) % 16 == 0 && !direct_pairs.is_empty() {
            sequence.push(direct_pairs[(index / 16) % direct_pairs.len()]);
        }
    }
}

/// 困难端：每个池套接字轮流瞄准同一批稳定端点，并保留低频直接候选探测。
fn append_pool_sequence(
    sequence: &mut Vec<(usize, SocketAddr)>,
    direct_pairs: &[(usize, SocketAddr)],
    pool: &[usize],
    stable_targets: &[SocketAddr],
) {
    for &pair in direct_pairs {
        sequence.push(pair);
    }
    if pool.is_empty() || stable_targets.is_empty() {
        return;
    }
    let mut emitted = 0usize;
    for round in 0..4 {
        for &socket in pool {
            for &target in stable_targets {
                if let Some(&pair) = direct_pairs.get(emitted % direct_pairs.len().max(1))
                    && emitted % 32 == 31
                    && !direct_pairs.is_empty()
                {
                    sequence.push(pair);
                }
                sequence.push((socket, target));
                emitted += 1;
            }
        }
        if round == 3 {
            break;
        }
    }
    // 循环边界再补一次池首套接字，保证短预算轮也能让每个套接字至少创建映射。
    if let (Some(&socket), Some(&target)) = (pool.first(), stable_targets.first())
        && !sequence.contains(&(socket, target))
    {
        sequence.push((socket, target));
    }
}

/// 对端身份候选或观测公网 IP 的任意端口均视为已通告可达端点；跨 IP 别名走认证 peer-reflexive。
pub(crate) fn is_known_remote(source: SocketAddr, config: &OobPunchConfig) -> bool {
    config.remote_candidates.contains(&source)
}

