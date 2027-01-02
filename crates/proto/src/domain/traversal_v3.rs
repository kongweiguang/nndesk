//! NAT Traversal V3 领域模型、多出口档案、资源上限与确定性四消息协同规划器（零 I/O）。
//!
//! 冻结契约：所有结构体与枚举的字段顺序、位宽与判别值严格对齐设计文档第 2.3 节；
//! 国内/局部出口共识与全局 EIM 严格分离，只有零矛盾全量观测才允许声明全局 EIM。
//!
//! @author kongweiguang

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use crate::domain::{
    nat_profile::{FilteringBehavior, MappingBehavior},
    traversal_policy::PunchRole,
};

/// V3 档案允许携带的最大观测 IPv4 出口数量，覆盖多出口 CGNAT 池同时约束帧体积。
pub const MAX_V3_EGRESS_PROFILES: usize = 16;
/// V3 桌面端默认/全局硬上限：最大 IPv4 打洞 socket 数。
pub const MAX_V3_SOCKETS: u16 = 160;
/// V3 桌面端默认/全局硬上限：最大发送速率（包/秒）。
pub const MAX_V3_PPS: u16 = 240;
/// V3 移动端默认上限：最大 IPv4 打洞 socket 数。
pub const MOBILE_DEFAULT_MAX_SOCKETS: u16 = 64;
/// V3 移动端默认上限：最大发送速率（包/秒）。
pub const MOBILE_DEFAULT_MAX_PPS: u16 = 120;
/// V3 最大稳定端猜测目标端口数（对应 Tier 2+）。
pub const MAX_V3_GUESSES: u16 = 640;
/// V3 最大探测阶段持续时长（毫秒，对应 Tier 2+）。
pub const MAX_V3_PROBE_DURATION_MS: u16 = 5_500;
/// V3 nomination grace 默认时长（毫秒），与探测时长共享同一总墙钟截止时间。
pub const DEFAULT_NOMINATION_GRACE_MS: u16 = 400;
/// V3 nomination grace 允许的协议上界（毫秒），防止恶意对端拖长轮次。
pub const MAX_V3_NOMINATION_GRACE_MS: u16 = 1_000;
/// V3 可预测策略最大目标端口数。
pub const MAX_V3_PREDICTED_TARGETS: u16 = 64;
/// 非对称生日策略允许的困难端最小 socket 池下限；不足时确定性降级。
pub const MIN_BIRTHDAY_DIFFICULT_SOCKETS: u16 = 16;
/// 非对称生日策略允许的稳定端最小猜测数量下限。
pub const MIN_BIRTHDAY_GUESSES: u16 = 16;
/// 可预测步长窗口生效的最小置信度阈值。
pub const MIN_PREDICTABLE_CONFIDENCE: u8 = 40;
/// 可预测步长窗口生效的最小样本数阈值（至少两次观测才能形成步长）。
pub const MIN_PREDICTABLE_SAMPLES: u8 = 2;
/// 奇偶掩码：偶数端口位。
pub const PARITY_EVEN_BIT: u8 = 0b01;
/// 奇偶掩码：奇数端口位。
pub const PARITY_ODD_BIT: u8 = 0b10;

/// 与 V2 领域层 `PunchRole` 保持同一类型定义，避免重复枚举导致线缆语义漂移。
pub type TraversalRole = PunchRole;

/// 单端公网 IPv4 出口一致性分类（判别值 0..=4 线缆冻结）。
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum EgressBehavior {
    /// 观测不足，尚无法判断出口行为。
    #[default]
    Unknown = 0,
    /// 所有有效观测收敛至同一公网 IP。
    SingleObserved = 1,
    /// 存在多个公网 IP，但尚无充分证据区分目的分流或时间轮转。
    MultipleObserved = 2,
    /// 同一时间窗内按目的地址分流至不同公网出口（如多运营商 CGNAT 出口池）。
    DestinationDependent = 3,
    /// 同一目的地址在不同时间切换了公网出口。
    TimeVarying = 4,
}

/// 协议族 UDP 可达性三态（判别值 0..=2 线缆冻结）。
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum Reachability {
    #[default]
    Unknown = 0,
    Confirmed = 1,
    Unavailable = 2,
}

/// V3 端口分配模型（内层判别值 0..=3 线缆冻结），支持带抖动递增窗口与奇偶偏好。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PortAllocationV3 {
    /// 观测不足或无法归类（tag 0）。
    #[default]
    Unknown,
    /// 端口保持不变（tag 1）。
    Preserved,
    /// 带抖动线性递增/递减窗口，覆盖实测 `+2..+15` 等 CGNAT 分配特征（tag 2）。
    SequentialWindow {
        min_step: i16,
        max_step: i16,
        median_step: i16,
        parity_mask: u8,
        sample_count: u8,
        confidence: u8,
    },
    /// 无法以有界步长窗口解释的随机分配（tag 3）。
    Randomized,
}

impl PortAllocationV3 {
    /// 判断该端口分配模型是否具备可用于预测窗口的最小证据。
    pub const fn is_predictable(&self) -> bool {
        matches!(
            self,
            Self::SequentialWindow {
                min_step,
                max_step,
                sample_count,
                confidence,
                ..
            } if *confidence >= MIN_PREDICTABLE_CONFIDENCE
                && *sample_count >= MIN_PREDICTABLE_SAMPLES
                && (*min_step != 0 || *max_step != 0)
        )
    }

    /// 校验步长上下界、样本数、奇偶掩码与置信度范围。
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Self::SequentialWindow {
            min_step,
            max_step,
            median_step,
            parity_mask,
            sample_count,
            confidence,
        } = *self
        {
            if min_step > median_step || median_step > max_step {
                return Err("V3 端口步长窗口上下界非法");
            }
            if parity_mask > (PARITY_EVEN_BIT | PARITY_ODD_BIT) {
                return Err("V3 端口奇偶掩码非法");
            }
            if sample_count == 0 {
                return Err("V3 端口步长窗口样本数不能为零");
            }
            if confidence > 100 {
                return Err("V3 端口步长窗口置信度超出范围");
            }
        }
        Ok(())
    }

    /// 按中位步长优先、窗口内抖动偏移其次推导合法单播候选端口，严格受预算上限约束。
    ///
    /// 设计约束：仅当 `is_predictable()` 成立且 `last_observed_port != 0` 时生成候选；
    /// `parity_mask` 为 `0` 或 `0b11` 时允许奇偶全部端口。
    pub fn predicted_ports(
        &self,
        last_observed_port: u16,
        steps: usize,
        budget: usize,
    ) -> Vec<u16> {
        let Self::SequentialWindow {
            min_step,
            max_step,
            median_step,
            parity_mask,
            ..
        } = *self
        else {
            return Vec::new();
        };
        if !self.is_predictable() || last_observed_port == 0 || steps == 0 || budget == 0 {
            return Vec::new();
        }
        let max_jitter = (i32::from(median_step) - i32::from(min_step))
            .max(i32::from(max_step) - i32::from(median_step))
            .clamp(0, 16);
        let anchor_step = if median_step != 0 {
            i64::from(median_step)
        } else if max_step != 0 {
            i64::from(max_step)
        } else {
            i64::from(min_step)
        };
        let allow_even = parity_mask == 0 || (parity_mask & PARITY_EVEN_BIT) != 0;
        let allow_odd = parity_mask == 0 || (parity_mask & PARITY_ODD_BIT) != 0;

        let mut out = Vec::with_capacity(budget.min(MAX_V3_PREDICTED_TARGETS as usize));
        let base = i64::from(last_observed_port);
        for step in 1..=steps {
            let center = base + step as i64 * anchor_step;
            if !(1024..=65535).contains(&center) {
                break;
            }
            for delta in 0..=max_jitter {
                let offsets: [i64; 2] = if delta == 0 {
                    [0, 0]
                } else {
                    [i64::from(delta), -i64::from(delta)]
                };
                let count = if delta == 0 { 1 } else { 2 };
                for &offset in &offsets[..count] {
                    let candidate = center + offset;
                    if !(1024..=65535).contains(&candidate) {
                        continue;
                    }
                    let port = candidate as u16;
                    let is_even = port.is_multiple_of(2);
                    if (is_even && !allow_even) || (!is_even && !allow_odd) {
                        continue;
                    }
                    if !out.contains(&port) {
                        out.push(port);
                        if out.len() >= budget {
                            return out;
                        }
                    }
                }
            }
        }
        out
    }
}

/// 单个公网 IPv4 出口的独立 NAT 行为观测（字段顺序线缆冻结）。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct EgressNatProfile {
    pub public_ip: Ipv4Addr,
    pub mapping: MappingBehavior,
    pub allocation: PortAllocationV3,
    pub latest_port: u16,
    pub sample_count: u8,
    pub confidence: u8,
}

impl EgressNatProfile {
    /// 校验单出口观测的 IP、端口、分配模型与置信度边界。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.public_ip.is_unspecified()
            || self.public_ip.is_multicast()
            || self.public_ip == Ipv4Addr::BROADCAST
        {
            return Err("V3 出口公网 IP 非法");
        }
        if self.latest_port == 0 {
            return Err("V3 出口观测端口不能为零");
        }
        if self.confidence > 100 {
            return Err("V3 出口置信度超出范围");
        }
        self.allocation.validate()
    }
}

/// V3 单端多出口 NAT 观测档案（字段顺序线缆冻结）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct NatProfileV3 {
    pub generation: u64,
    pub global_mapping: MappingBehavior,
    pub filtering: FilteringBehavior,
    pub egress_behavior: EgressBehavior,
    pub preferred_egress: Option<u8>,
    pub egresses: Vec<EgressNatProfile>,
    pub ipv4_udp: Reachability,
    pub ipv6_udp: Reachability,
    pub confidence: u8,
}

impl NatProfileV3 {
    /// 校验多出口列表长度、`preferred_egress` 索引与全部子条目边界。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.egresses.len() > MAX_V3_EGRESS_PROFILES {
            return Err("V3 NAT 出口观测数量超出上限");
        }
        if self.confidence > 100 {
            return Err("V3 NAT 档案置信度超出范围");
        }
        if let Some(index) = self.preferred_egress
            && usize::from(index) >= self.egresses.len()
        {
            return Err("V3 preferred_egress 索引越界");
        }
        for egress in &self.egresses {
            egress.validate()?;
        }
        Ok(())
    }

    /// 返回优先观测出口档案（用于诊断或同目标簇参考，绝不等价于全局 EIM）。
    pub fn preferred_egress_profile(&self) -> Option<&EgressNatProfile> {
        self.preferred_egress
            .and_then(|idx| self.egresses.get(usize::from(idx)))
    }

    /// 严格判定全局 EIM：要求 `global_mapping` 为 EIM、不存在多出口分流/时间抖动，
    /// 且全部已观测出口零矛盾并指向同一公网 IPv4（杜绝把局部共识当成全局 EIM）。
    pub fn is_global_eim(&self) -> bool {
        if self.global_mapping != MappingBehavior::EndpointIndependent {
            return false;
        }
        if matches!(
            self.egress_behavior,
            EgressBehavior::DestinationDependent
                | EgressBehavior::TimeVarying
                | EgressBehavior::MultipleObserved
        ) {
            return false;
        }
        let Some((first, rest)) = self.egresses.split_first() else {
            return false;
        };
        if first.mapping != MappingBehavior::EndpointIndependent {
            return false;
        }
        rest.iter().all(|egress| {
            egress.mapping == MappingBehavior::EndpointIndependent
                && egress.public_ip == first.public_ip
        })
    }

    /// 判断端点是否属于目的相关映射或多出口分流/轮转等困难 NAT。
    pub fn is_difficult(&self) -> bool {
        matches!(
            self.global_mapping,
            MappingBehavior::AddressDependent | MappingBehavior::AddressPortDependent
        ) || matches!(
            self.egress_behavior,
            EgressBehavior::DestinationDependent
                | EgressBehavior::TimeVarying
                | EgressBehavior::MultipleObserved
        )
    }

    /// 仅在单一/非分流出口场景下承认局部步长可用于稳定侧预测，避免多出口池误判目标 IP。
    pub fn predictable_egress(&self) -> Option<&EgressNatProfile> {
        if matches!(
            self.egress_behavior,
            EgressBehavior::DestinationDependent | EgressBehavior::TimeVarying
        ) {
            return None;
        }
        if let Some(preferred) = self.preferred_egress_profile()
            && preferred.allocation.is_predictable()
        {
            return Some(preferred);
        }
        if self.egresses.len() == 1 && self.egresses[0].allocation.is_predictable() {
            return Some(&self.egresses[0]);
        }
        None
    }

    /// 返回当前档案是否具有可用于协同预测的步长模型。
    pub fn has_predictable_allocation(&self) -> bool {
        self.predictable_egress().is_some()
    }

    /// 从可预测出口生成有界目标端口序列。
    pub fn predicted_ports(&self, steps: usize, budget: usize) -> Vec<u16> {
        let Some(egress) = self.predictable_egress() else {
            return Vec::new();
        };
        egress
            .allocation
            .predicted_ports(egress.latest_port, steps, budget)
    }
}

/// 单端在 V3 `Offer/Answer` 中宣告的本轮打洞资源上限（字段顺序线缆冻结）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct TraversalResourceLimit {
    pub max_sockets: u16,
    pub max_pps: u16,
}

impl TraversalResourceLimit {
    /// 桌面端默认资源上限（160 sockets / 240 pps）。
    pub const DESKTOP_DEFAULT: Self = Self {
        max_sockets: MAX_V3_SOCKETS,
        max_pps: MAX_V3_PPS,
    };

    /// 移动端默认资源上限（64 sockets / 120 pps）。
    pub const MOBILE_DEFAULT: Self = Self {
        max_sockets: MOBILE_DEFAULT_MAX_SOCKETS,
        max_pps: MOBILE_DEFAULT_MAX_PPS,
    };

    /// 校验资源上限非零且不突破 V3 协议全局天花板。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_sockets == 0 || self.max_sockets > MAX_V3_SOCKETS {
            return Err("V3 资源上限 socket 数超出范围");
        }
        if self.max_pps == 0 || self.max_pps > MAX_V3_PPS {
            return Err("V3 资源上限 PPS 超出范围");
        }
        Ok(())
    }

    /// 将资源上限收敛到非零的协议范围，供内部预算安全使用。
    pub const fn clamped_to_protocol_max(self) -> Self {
        let sockets = if self.max_sockets == 0 {
            1
        } else if self.max_sockets > MAX_V3_SOCKETS {
            MAX_V3_SOCKETS
        } else {
            self.max_sockets
        };
        let pps = if self.max_pps == 0 {
            1
        } else if self.max_pps > MAX_V3_PPS {
            MAX_V3_PPS
        } else {
            self.max_pps
        };
        Self {
            max_sockets: sockets,
            max_pps: pps,
        }
    }
}

impl Default for TraversalResourceLimit {
    fn default() -> Self {
        Self::DESKTOP_DEFAULT
    }
}

/// V3 档位预算（对齐设计文档第 3 节第 8 项）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TraversalTierBudget {
    pub difficult_sockets: u16,
    pub stable_guesses: u16,
    pub max_pps: u16,
    pub probe_duration_ms: u16,
}

/// 按 `attempt_tier` 返回冻结的 V3 预算档位：
/// - Tier 0: 64 sockets / 320 guesses / 140 pps / 4200 ms
/// - Tier 1: 128 sockets / 512 guesses / 200 pps / 4800 ms
/// - Tier 2+: 160 sockets / 640 guesses / 240 pps / 5500 ms
pub const fn tier_budget_v3(attempt_tier: u8) -> TraversalTierBudget {
    match attempt_tier {
        0 => TraversalTierBudget {
            difficult_sockets: 64,
            stable_guesses: 320,
            max_pps: 140,
            probe_duration_ms: 4_200,
        },
        1 => TraversalTierBudget {
            difficult_sockets: 128,
            stable_guesses: 512,
            max_pps: 200,
            probe_duration_ms: 4_800,
        },
        _ => TraversalTierBudget {
            difficult_sockets: 160,
            stable_guesses: 640,
            max_pps: 240,
            probe_duration_ms: 5_500,
        },
    }
}

pub use crate::domain::traversal_v3_plan::{
    EffectiveTraversalPlanV3, PlanV3Input, TraversalPlanV3, TraversalV3AbortReason,
    derive_effective_plan_v3, plan_traversal_v3,
};
