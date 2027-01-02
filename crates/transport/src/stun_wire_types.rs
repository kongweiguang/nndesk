//! STUN 观测报告、多出口档案与 NAT V3 证据值对象。
//!
//! @author kongweiguang

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use nndesk_domain::{FilteringBehavior, MappingBehavior, NatProfile, PortAllocation};

/// V3 多出口 CGNAT 观测汇总上限（从旧版 4 提升到 16，完整保留多运营商出口池证据）。
pub const MAX_STUN_EGRESS_SUMMARIES: usize = 16;

/// 多出口观测行为分类（与 `domain::traversal_v3::EgressBehavior` 一一对应，避免 Wave 1 编译竞态）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunEgressBehavior {
    #[default]
    Unknown,
    SingleObserved,
    MultipleObserved,
    DestinationDependent,
    TimeVarying,
}

/// 独立地址族 UDP 可达性状态（与 `domain::traversal_v3::Reachability` 一一对应）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunReachability {
    #[default]
    Unknown,
    Confirmed,
    Unavailable,
}

/// V3 端口分配证据（支持 `+2..+15` 带抖动顺序窗口，与 `domain::traversal_v3::PortAllocationV3` 一一对应）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunPortAllocationV3 {
    #[default]
    Unknown,
    Preserved,
    SequentialWindow {
        min_step: i16,
        max_step: i16,
        median_step: i16,
        /// bit0 (0x01) = 存在偶数映射端口，bit1 (0x02) = 存在奇数映射端口。
        parity_mask: u8,
        sample_count: u8,
        confidence: u8,
    },
    Randomized,
}

/// 单个公网 IPv4 出口的观测汇总证据。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunEgressObservation {
    pub public_ip: Ipv4Addr,
    pub mapping: MappingBehavior,
    pub allocation: StunPortAllocationV3,
    pub latest_port: u16,
    pub sample_count: u8,
    pub confidence: u8,
    /// 该出口内单一映射地址最多被多少个不同服务器 IP 观测到（用于排序首选出口，不代表全局 EIM）。
    pub distinct_server_count: u8,
    /// 若该出口所有观测均落在同一端口，则记录该共识地址。
    pub consistent_mapped_addr: Option<SocketAddr>,
}

/// 传输层 V3 观测证据汇总（Wave 2/3 可直接零损投影到 `domain::traversal_v3::NatProfileV3`）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StunV3Evidence {
    pub generation: u64,
    pub global_mapping: MappingBehavior,
    pub filtering: FilteringBehavior,
    pub egress_behavior: StunEgressBehavior,
    /// 指向 `egresses` 中共识最强的出口索引；即使存在其他矛盾出口导致 `global_mapping != EIM` 仍保留。
    pub preferred_egress: Option<u8>,
    pub egresses: Vec<StunEgressObservation>,
    pub ipv4_udp: StunReachability,
    pub ipv6_udp: StunReachability,
    pub confidence: u8,
}

/// 完整 STUN 观测样本（保留目的端口、逻辑事务 ID、发包顺序、RFC 5780 来源与 RTT）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunObservationSample {
    /// 实际发包目标服务器完整地址（IP + 端口），用于区分 ADM 与 APDM。
    pub server_addr: SocketAddr,
    /// 逻辑事务 ID（重传复用同一 ID，按此去重同时保持原始发包顺序）。
    pub logical_tx_id: [u8; 12],
    /// 原始发包顺序序号。
    pub send_order: usize,
    /// RFC 5780 `RESPONSE-ORIGIN`（若服务器提供）。
    pub response_origin: Option<SocketAddr>,
    /// RFC 5780 `OTHER-ADDRESS`（若服务器提供）。
    pub other_addr: Option<SocketAddr>,
    /// 本机公网映射地址。
    pub mapped_addr: SocketAddr,
    /// 观测 RTT（毫秒）。
    pub rtt_ms: u32,
}

/// 解析后的完整 STUN Binding 响应（兼容 Success `0x0101` 与 Error `0x0111`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ParsedStunBindingResponse {
    pub mapped_addr: Option<SocketAddr>,
    pub response_origin: Option<SocketAddr>,
    pub other_addr: Option<SocketAddr>,
    pub error_code: Option<u16>,
    pub unknown_attributes: [u16; 4],
    pub unknown_attr_count: usize,
}

/// 四服 STUN 异源对比得出的本机 UDP NAT 拓扑分类。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunNatTopology {
    /// 多异源**无矛盾**确认的端点无关型锥形 NAT（或公网直通 / 1:1 端口保持）。
    Cone,
    /// 地址/端口相关型对称 NAT，每次访问不同目标分配不同外部端口或出口 IP。
    Symmetric,
    /// 本机套接字正常绑定但全部异源 STUN UDP 探测均无响应（且公网 TCP 可达）。
    UdpBlocked,
    /// 尚未探测、单次观测、或存在多出口矛盾未收敛。
    #[default]
    Unknown,
}

impl StunNatTopology {
    /// 返回与诊断报告、日志及协议侧一致的稳定小写分类码。
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Cone => "cone",
            Self::Symmetric => "symmetric",
            Self::UdpBlocked => "udp_blocked",
            Self::Unknown => "unknown",
        }
    }

    /// 转换为领域层统一的 `NatTopologyKind` 值对象。
    pub const fn into_domain(self) -> nndesk_domain::NatTopologyKind {
        match self {
            Self::Cone => nndesk_domain::NatTopologyKind::Cone,
            Self::Symmetric => nndesk_domain::NatTopologyKind::Symmetric,
            Self::UdpBlocked => nndesk_domain::NatTopologyKind::UdpBlocked,
            Self::Unknown => nndesk_domain::NatTopologyKind::Unknown,
        }
    }
}

impl From<StunNatTopology> for nndesk_domain::NatTopologyKind {
    fn from(value: StunNatTopology) -> Self {
        value.into_domain()
    }
}

/// 单台异源 STUN 服务器返回的公网映射观测样本（向后兼容旧构造与测试）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunServerObservation {
    /// 实际发送探测包的目标 STUN 服务器 IP（用于异源去重，防止同源两包伪造锥形确认）。
    pub server_ip: IpAddr,
    /// 该服务器观测到的本机出口 `IP:Port`。
    pub mapped_addr: SocketAddr,
}

/// STUN 异源探测完整报告（同时服务旧 V2 路径与 V3 证据投影）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StunTopologyProbe {
    pub local_port: u16,
    pub topology: StunNatTopology,
    pub external_addr: Option<SocketAddr>,
    pub confirmed_cone: bool,
    pub port_preserved: bool,
    pub port_stride: Option<i32>,
    pub observations: Vec<StunServerObservation>,
    /// 映射行为独立于拓扑概要保存；存在任何矛盾时绝不标记为 `EndpointIndependent`。
    pub mapping: MappingBehavior,
    /// 入站过滤行为（仅经独立未污染套接字完成 RFC 5780 `CHANGE-REQUEST` 探测后才会非 `Unknown`）。
    pub filtering: FilteringBehavior,
    /// V2 端口分配模型（保持/可预测步长/随机）。
    pub allocation: PortAllocation,
    /// 观测到的不同公网 IPv4 出口数量（上限 16，不再截断到 4）。
    pub public_ipv4_count: u8,
    pub confidence: u8,
    /// 带目的端口、事务 ID 与发包顺序的完整样本列表。
    pub samples: Vec<StunObservationSample>,
    /// V3 证据汇总（含最多 16 个逐出口档案与 `preferred_egress` 共识索引）。
    pub v3_evidence: StunV3Evidence,
}

impl StunTopologyProbe {
    /// 提取可安全注入的 Reflexive 候选；对称 NAT 与 UDP 封禁严格返回 `None`。
    /// 存在矛盾的局部共识虽非 `confirmed_cone`，仍保留 `external_addr` 作为低置信 Reflexive 候选。
    pub fn to_cone_probe_result(&self) -> Option<StunNatProbeResult> {
        if self.topology == StunNatTopology::Symmetric
            || self.topology == StunNatTopology::UdpBlocked
        {
            return None;
        }
        let addr = self.external_addr?;
        Some(StunNatProbeResult {
            local_port: self.local_port,
            external_addr: addr,
            confirmed_cone: self.confirmed_cone,
        })
    }

    /// 仅对已**一致证实**的 EIM 或可预测步长产生预测候选；矛盾样本绝不输出虚假 EIM 预测。
    pub fn predicted_external_addrs(&self) -> Vec<SocketAddr> {
        let Some(last) = self.external_addr else {
            return Vec::new();
        };
        if self.mapping == MappingBehavior::EndpointIndependent {
            return vec![last];
        }
        let PortAllocation::Sequential { stride, .. } = self.allocation else {
            return Vec::new();
        };
        if stride == 0 || stride.unsigned_abs() > 2048 {
            return Vec::new();
        }
        (0..=2)
            .filter_map(|step| {
                let port = u16::try_from(i32::from(last.port()) + step * stride).ok()?;
                (port != 0).then(|| SocketAddr::new(last.ip(), port))
            })
            .collect()
    }

    /// 本套接字实测 Reflexive 映射候选（单观测或局部共识也保留，但不冒充全局 EIM）。
    pub fn reflexive_candidate_addrs(&self) -> Vec<SocketAddr> {
        self.external_addr.into_iter().collect()
    }

    /// 端点初始化与候选注入共用：保留实测 Reflexive 映射并附加已验证的预测窗口。
    pub fn initial_candidate_addrs(&self) -> Vec<SocketAddr> {
        let mut addrs = self.reflexive_candidate_addrs();
        for addr in self.predicted_external_addrs() {
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        if self.public_ipv4_count > 1 {
            for obs in &self.observations {
                if !addrs.contains(&obs.mapped_addr) {
                    addrs.push(obs.mapped_addr);
                }
            }
        }
        addrs.truncate(8);
        addrs
    }

    /// 将 STUN 观测事实投影为 V2 领域 NAT 档案（受 `MAX_OBSERVED_PUBLIC_ADDRS = 4` 兼容约束）。
    pub fn to_nat_profile(&self) -> NatProfile {
        let mut observed = Vec::new();
        if self.mapping == MappingBehavior::EndpointIndependent {
            if let Some(confirmed) = self.external_addr {
                observed.push(confirmed);
            }
            for obs in &self.observations {
                if !observed.contains(&obs.mapped_addr) {
                    observed.push(obs.mapped_addr);
                }
            }
        } else {
            for obs in &self.observations {
                if !observed.contains(&obs.mapped_addr) {
                    observed.push(obs.mapped_addr);
                }
            }
            if observed.is_empty()
                && let Some(addr) = self.external_addr
            {
                observed.push(addr);
            }
        }
        let mut profile = NatProfile {
            generation: self.v3_evidence.generation,
            mapping: self.mapping,
            filtering: self.filtering,
            allocation: self.allocation,
            observed_public_addrs: observed,
            ipv4_udp_reachable: self.external_addr.is_some(),
            ipv6_udp_reachable: self.v3_evidence.ipv6_udp == StunReachability::Confirmed,
            gateway_mapping_available: false,
            hairpin_supported: None,
            confidence: self.confidence,
        };
        profile.sanitize();
        profile
    }
}

/// 国内 STUN 并发探测确认的可注入公网映射结果（保持与既有调用方 100% 兼容）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunNatProbeResult {
    pub local_port: u16,
    pub external_addr: SocketAddr,
    pub confirmed_cone: bool,
}

