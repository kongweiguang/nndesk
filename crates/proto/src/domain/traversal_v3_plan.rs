//! Traversal V3 协同打洞计划、有效性校验与预算派生。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::domain::{
    traversal_policy::{PunchRole, TraversalStrategy},
    traversal_v3::{
        DEFAULT_NOMINATION_GRACE_MS, MAX_V3_GUESSES, MAX_V3_NOMINATION_GRACE_MS, MAX_V3_PPS,
        MAX_V3_PREDICTED_TARGETS, MAX_V3_PROBE_DURATION_MS, MAX_V3_SOCKETS,
        MIN_BIRTHDAY_DIFFICULT_SOCKETS, MIN_BIRTHDAY_GUESSES, NatProfileV3, TraversalResourceLimit,
        TraversalRole, tier_budget_v3,
    },
};

/// V3 四消息握手阶段下发的协同打洞计划（字段顺序线缆冻结）。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct TraversalPlanV3 {
    pub strategy: TraversalStrategy,
    pub initiator_role: TraversalRole,
    pub responder_role: TraversalRole,
    pub attempt_tier: u8,
    pub initiator_reserved_sockets: u16,
    pub requested_responder_sockets: u16,
    pub stable_guess_count: u16,
    pub max_packets_per_sec: u16,
    pub probe_duration_ms: u16,
    pub nomination_grace_ms: u16,
    pub max_predicted_targets: u16,
    pub initiator_profile_gen: u64,
    pub responder_profile_gen: u64,
}

impl TraversalPlanV3 {
    /// 校验计划全部字段边界及策略与角色/预算的一致性，防止恶意对端放大资源消耗。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.initiator_reserved_sockets == 0 || self.initiator_reserved_sockets > MAX_V3_SOCKETS
        {
            return Err("V3 发起方预留 socket 数超出范围");
        }
        if self.requested_responder_sockets == 0
            || self.requested_responder_sockets > MAX_V3_SOCKETS
        {
            return Err("V3 应答方请求 socket 数超出范围");
        }
        if self.max_packets_per_sec == 0 || self.max_packets_per_sec > MAX_V3_PPS {
            return Err("V3 打洞速率超出范围");
        }
        if self.probe_duration_ms == 0 || self.probe_duration_ms > MAX_V3_PROBE_DURATION_MS {
            return Err("V3 探测时长超出范围");
        }
        if self.nomination_grace_ms > MAX_V3_NOMINATION_GRACE_MS {
            return Err("V3 nomination grace 时长超出范围");
        }
        if self.stable_guess_count > MAX_V3_GUESSES {
            return Err("V3 稳定端猜测数量超出范围");
        }
        if self.max_predicted_targets > MAX_V3_PREDICTED_TARGETS {
            return Err("V3 预测目标数量超出范围");
        }
        match self.strategy {
            TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
                if self.initiator_role != PunchRole::Stable
                    || self.responder_role != PunchRole::Stable
                    || self.stable_guess_count != 0
                    || self.max_predicted_targets != 0
                {
                    return Err("V3 直探或中继维护策略不允许猜测或困难端角色");
                }
            }
            TraversalStrategy::AsymmetricBirthday => {
                if self.initiator_role == self.responder_role {
                    return Err("V3 非对称生日策略必须区分稳定端与困难端");
                }
                let difficult_sockets = if self.initiator_role == PunchRole::Difficult {
                    self.initiator_reserved_sockets
                } else {
                    self.requested_responder_sockets
                };
                if difficult_sockets < MIN_BIRTHDAY_DIFFICULT_SOCKETS
                    || self.stable_guess_count < MIN_BIRTHDAY_GUESSES
                {
                    return Err("V3 非对称生日策略预算不足");
                }
            }
            TraversalStrategy::PredictableStride => {
                if self.initiator_role == self.responder_role {
                    return Err("V3 可预测策略必须区分稳定端与困难端");
                }
            }
            TraversalStrategy::DualPredictable => {
                if self.initiator_role != PunchRole::Stable
                    || self.responder_role != PunchRole::Stable
                    || self.max_predicted_targets == 0
                {
                    return Err("V3 双侧可预测策略需要预测目标预算");
                }
            }
        }
        Ok(())
    }

    /// 仅允许实际预留减少；生日困难端不足时生成双方可验证的保守计划。
    pub fn with_initiator_allocation(mut self, actual: u16) -> Result<Self, &'static str> {
        self.validate()?;
        if actual == 0 || actual > self.initiator_reserved_sockets {
            return Err("V3 发起方实际 socket 数超出预留范围");
        }
        if self.strategy == TraversalStrategy::AsymmetricBirthday
            && self.initiator_role == PunchRole::Difficult
            && actual < MIN_BIRTHDAY_DIFFICULT_SOCKETS
        {
            return Ok(relay_maintenance_plan_v3(
                self.attempt_tier,
                self.max_packets_per_sec,
                self.initiator_profile_gen,
                self.responder_profile_gen,
            ));
        }
        self.initiator_reserved_sockets = actual;
        self.validate()?;
        Ok(self)
    }

    /// 从双方观测重建完整计划，仅接受发起方可证明的预留缩减。
    pub fn validate_against(&self, input: PlanV3Input<'_>) -> Result<(), &'static str> {
        self.validate()?;
        input.initiator_limit.validate()?;
        input.responder_limit.validate()?;
        let expected =
            plan_traversal_v3(input).with_initiator_allocation(self.initiator_reserved_sockets)?;
        if *self != expected {
            return Err("V3 计划与双方观测或资源上限不一致");
        }
        Ok(())
    }

    /// 按本端是否为发起方返回对应角色。
    pub const fn role_for(&self, initiator: bool) -> TraversalRole {
        if initiator {
            self.initiator_role
        } else {
            self.responder_role
        }
    }
}

/// 双方基于 `TraversalPlanV3` 与应答方 `Ready.actual_sockets` 确定性推导出的最终执行计划。
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct EffectiveTraversalPlanV3 {
    pub strategy: TraversalStrategy,
    pub initiator_role: TraversalRole,
    pub responder_role: TraversalRole,
    pub attempt_tier: u8,
    pub initiator_sockets: u16,
    pub responder_sockets: u16,
    pub stable_guess_count: u16,
    pub max_packets_per_sec: u16,
    pub probe_duration_ms: u16,
    pub nomination_grace_ms: u16,
    pub max_predicted_targets: u16,
    pub downgraded: bool,
}

impl EffectiveTraversalPlanV3 {
    /// 按本端是否为发起方返回最终角色。
    pub const fn role_for(&self, initiator: bool) -> TraversalRole {
        if initiator {
            self.initiator_role
        } else {
            self.responder_role
        }
    }

    /// 按本端是否为发起方返回最终获批的 IPv4 打洞 socket 池总数（含主 socket）。
    pub const fn sockets_for(&self, initiator: bool) -> u16 {
        if initiator {
            self.initiator_sockets
        } else {
            self.responder_sockets
        }
    }
}

/// 确定性推导 `EffectiveTraversalPlanV3` 失败时的明确中止原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TraversalV3AbortReason {
    InvalidPlan(&'static str),
    InsufficientSockets,
}

/// V3 规划输入参数包，避免调用处多参数位置混淆。
#[derive(Clone, Debug)]
pub struct PlanV3Input<'a> {
    pub initiator: &'a NatProfileV3,
    pub responder: &'a NatProfileV3,
    pub initiator_limit: TraversalResourceLimit,
    pub responder_limit: TraversalResourceLimit,
    pub attempt_tier: u8,
}

/// 根据双方 `NatProfileV3`、资源上限与档位纯确定性生成 `TraversalPlanV3`。
///
/// 设计约束：
/// - 只有 `is_global_eim()` 才允许担任 `Stable` 端与对端配对生日/预测；
/// - 任何多出口分流或时间轮转（`DestinationDependent` / `TimeVarying`）均不被视为稳定端，
///   也不强行跨未知目的 IP 套用单一出口步长；
/// - 资源上限不足 `MIN_BIRTHDAY_DIFFICULT_SOCKETS` 时直接降级为 `RelayMaintenance`，
///   保证双方不进入无意义的高开销失败轮次。
pub fn plan_traversal_v3(input: PlanV3Input<'_>) -> TraversalPlanV3 {
    let init_lim = input.initiator_limit.clamped_to_protocol_max();
    let resp_lim = input.responder_limit.clamped_to_protocol_max();
    let clamped_pps = init_lim.max_pps.min(resp_lim.max_pps).max(1);
    let init_cap = init_lim.max_sockets.max(1);
    let resp_cap = resp_lim.max_sockets.max(1);

    let init_gen = input.initiator.generation;
    let resp_gen = input.responder.generation;
    let tier = input.attempt_tier;
    let budget = tier_budget_v3(tier);

    let init_stable = input.initiator.is_global_eim();
    let resp_stable = input.responder.is_global_eim();

    if init_stable && resp_stable {
        return direct_plan_v3(tier, clamped_pps, init_gen, resp_gen);
    }

    if init_stable || resp_stable {
        let (initiator_role, responder_role, difficult, difficult_cap) = if init_stable {
            (
                PunchRole::Stable,
                PunchRole::Difficult,
                input.responder,
                resp_cap,
            )
        } else {
            (
                PunchRole::Difficult,
                PunchRole::Stable,
                input.initiator,
                init_cap,
            )
        };
        if difficult.has_predictable_allocation() {
            let difficult_sockets = 4_u16.min(difficult_cap).max(1);
            let (init_sockets, resp_sockets) = if initiator_role == PunchRole::Difficult {
                (difficult_sockets, 1)
            } else {
                (1, difficult_sockets)
            };
            return TraversalPlanV3 {
                strategy: TraversalStrategy::PredictableStride,
                initiator_role,
                responder_role,
                attempt_tier: tier,
                initiator_reserved_sockets: init_sockets,
                requested_responder_sockets: resp_sockets,
                stable_guess_count: 64,
                max_packets_per_sec: budget.max_pps.min(clamped_pps).clamp(1, 120),
                probe_duration_ms: 2_500,
                nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
                max_predicted_targets: MAX_V3_PREDICTED_TARGETS,
                initiator_profile_gen: init_gen,
                responder_profile_gen: resp_gen,
            };
        }
        let difficult_sockets = budget.difficult_sockets.min(difficult_cap);
        let stable_guesses = budget.stable_guesses.min(MAX_V3_GUESSES);
        if difficult_sockets < MIN_BIRTHDAY_DIFFICULT_SOCKETS
            || stable_guesses < MIN_BIRTHDAY_GUESSES
        {
            return relay_maintenance_plan_v3(tier, clamped_pps, init_gen, resp_gen);
        }
        let (init_sockets, resp_sockets) = if initiator_role == PunchRole::Difficult {
            (difficult_sockets, 1)
        } else {
            (1, difficult_sockets)
        };
        return TraversalPlanV3 {
            strategy: TraversalStrategy::AsymmetricBirthday,
            initiator_role,
            responder_role,
            attempt_tier: tier,
            initiator_reserved_sockets: init_sockets,
            requested_responder_sockets: resp_sockets,
            stable_guess_count: stable_guesses,
            max_packets_per_sec: budget.max_pps.min(clamped_pps).max(1),
            probe_duration_ms: budget.probe_duration_ms,
            nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
            max_predicted_targets: 0,
            initiator_profile_gen: init_gen,
            responder_profile_gen: resp_gen,
        };
    }

    let init_predictable = input.initiator.has_predictable_allocation();
    let resp_predictable = input.responder.has_predictable_allocation();
    if init_predictable && resp_predictable {
        return TraversalPlanV3 {
            strategy: TraversalStrategy::DualPredictable,
            initiator_role: PunchRole::Stable,
            responder_role: PunchRole::Stable,
            attempt_tier: tier,
            initiator_reserved_sockets: 1,
            requested_responder_sockets: 1,
            stable_guess_count: 64,
            max_packets_per_sec: 60_u16.min(clamped_pps).max(1),
            probe_duration_ms: 1_400,
            nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
            max_predicted_targets: MAX_V3_PREDICTED_TARGETS,
            initiator_profile_gen: init_gen,
            responder_profile_gen: resp_gen,
        };
    }
    if init_predictable || resp_predictable {
        let initiator_role = if init_predictable {
            PunchRole::Difficult
        } else {
            PunchRole::Stable
        };
        let difficult_cap = if init_predictable { init_cap } else { resp_cap };
        let difficult_sockets = 2_u16.min(difficult_cap).max(1);
        let (init_sockets, resp_sockets) = if init_predictable {
            (difficult_sockets, 1)
        } else {
            (1, difficult_sockets)
        };
        return TraversalPlanV3 {
            strategy: TraversalStrategy::PredictableStride,
            initiator_role,
            responder_role: initiator_role.opposite(),
            attempt_tier: tier,
            initiator_reserved_sockets: init_sockets,
            requested_responder_sockets: resp_sockets,
            stable_guess_count: 64,
            max_packets_per_sec: 40_u16.min(clamped_pps).max(1),
            probe_duration_ms: 2_000,
            nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
            max_predicted_targets: MAX_V3_PREDICTED_TARGETS,
            initiator_profile_gen: init_gen,
            responder_profile_gen: resp_gen,
        };
    }
    if input.initiator.is_difficult() || input.responder.is_difficult() {
        return relay_maintenance_plan_v3(tier, clamped_pps, init_gen, resp_gen);
    }
    direct_plan_v3(tier, clamped_pps, init_gen, resp_gen)
}

/// 双方在交换 `Plan` 与 `Ready { actual_sockets }` 后调用的纯确定性收敛函数（无 `TraversalV3Go`）。
///
/// 设计原因：相同 `(plan, responder_actual_sockets)` 在两端必然产生逐字段一致的
/// `EffectiveTraversalPlanV3`；若实际 socket 不满足生日策略最小下限，则双方同时降级为
/// `RelayMaintenance`（`downgraded = true`），绝不出现一侧生日喷射、一侧直探的不对称行为。
pub fn derive_effective_plan_v3(
    plan: &TraversalPlanV3,
    responder_actual_sockets: u16,
) -> Result<EffectiveTraversalPlanV3, TraversalV3AbortReason> {
    if let Err(reason) = plan.validate() {
        return Err(TraversalV3AbortReason::InvalidPlan(reason));
    }
    if responder_actual_sockets == 0 {
        return Err(TraversalV3AbortReason::InsufficientSockets);
    }
    if responder_actual_sockets > plan.requested_responder_sockets {
        return Err(TraversalV3AbortReason::InvalidPlan(
            "V3 应答方实际 socket 数超出请求范围",
        ));
    }
    let responder_sockets = responder_actual_sockets;

    let difficult_sockets = if plan.initiator_role == PunchRole::Difficult {
        plan.initiator_reserved_sockets
    } else {
        responder_sockets
    };

    if plan.strategy == TraversalStrategy::AsymmetricBirthday
        && difficult_sockets < MIN_BIRTHDAY_DIFFICULT_SOCKETS
    {
        return Ok(EffectiveTraversalPlanV3 {
            strategy: TraversalStrategy::RelayMaintenance,
            initiator_role: PunchRole::Stable,
            responder_role: PunchRole::Stable,
            attempt_tier: plan.attempt_tier,
            initiator_sockets: 1,
            responder_sockets: 1,
            stable_guess_count: 0,
            max_packets_per_sec: plan.max_packets_per_sec.clamp(1, 40),
            probe_duration_ms: plan.probe_duration_ms.min(1_200),
            nomination_grace_ms: plan.nomination_grace_ms,
            max_predicted_targets: 0,
            downgraded: true,
        });
    }

    Ok(EffectiveTraversalPlanV3 {
        strategy: plan.strategy,
        initiator_role: plan.initiator_role,
        responder_role: plan.responder_role,
        attempt_tier: plan.attempt_tier,
        initiator_sockets: plan.initiator_reserved_sockets,
        responder_sockets,
        stable_guess_count: plan.stable_guess_count,
        max_packets_per_sec: plan.max_packets_per_sec,
        probe_duration_ms: plan.probe_duration_ms,
        nomination_grace_ms: plan.nomination_grace_ms,
        max_predicted_targets: plan.max_predicted_targets,
        downgraded: false,
    })
}

/// 构造快速直探 V3 计划（零端口扩张、零猜测）。
fn direct_plan_v3(
    attempt_tier: u8,
    clamped_pps: u16,
    initiator_profile_gen: u64,
    responder_profile_gen: u64,
) -> TraversalPlanV3 {
    TraversalPlanV3 {
        strategy: TraversalStrategy::DirectCandidates,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        attempt_tier,
        initiator_reserved_sockets: 1,
        requested_responder_sockets: 1,
        stable_guess_count: 0,
        max_packets_per_sec: 80_u16.min(clamped_pps).max(1),
        probe_duration_ms: 1_200,
        nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
        max_predicted_targets: 0,
        initiator_profile_gen,
        responder_profile_gen,
    }
}

/// 构造保守中继维护 V3 计划（零端口扩张、零猜测，仅维持有界直探）。
fn relay_maintenance_plan_v3(
    attempt_tier: u8,
    clamped_pps: u16,
    initiator_profile_gen: u64,
    responder_profile_gen: u64,
) -> TraversalPlanV3 {
    TraversalPlanV3 {
        strategy: TraversalStrategy::RelayMaintenance,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        attempt_tier,
        initiator_reserved_sockets: 1,
        requested_responder_sockets: 1,
        stable_guess_count: 0,
        max_packets_per_sec: 40_u16.min(clamped_pps).max(1),
        probe_duration_ms: 1_200,
        nomination_grace_ms: DEFAULT_NOMINATION_GRACE_MS,
        max_predicted_targets: 0,
        initiator_profile_gen,
        responder_profile_gen,
    }
}
