//! P2P 升级状态机的路径分类、等待期收敛、退避抖动与许可策略类型。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use futures_core::Stream as _;
use iroh::{
    TransportAddr,
    endpoint::{PathEvent, PathEventStream},
};
use nndesk_proto::{FEAT_OOB_P2P_UPGRADE, P2pUpgradeMessage as Signal};
use nndesk_proto::{TransportPathKind, TraversalResourceLimit};
use nndesk_session_core::AppError;
use tokio::{sync::mpsc, time::Instant};

use crate::{
    multiplexer_sidecar::SidecarMux, negotiated_traversal::NegotiatedTraversalState,
    p2p_upgrade_exec::upgrade_failure_reason, p2p_upgrade_round_types::V3RoundTelemetry,
    stats::inspect_active_path_kind, sync::FastMutex as Mutex,
};

/// 单轮升级总预算：信令、打洞、握手、切换与回退清理全部计入同一截止时间，
/// 保证「3s→10s→30s→120s」维护序列在控制流背压下仍有明确上界（审计 P1-07）。
pub(crate) const ROUND_BUDGET: Duration = Duration::from_secs(30);
/// 控制写端（切换/回退/中止信令）单次等待预算：超时即视为控制流不可用。
pub(crate) const CONTROL_WRITE_BUDGET: Duration = Duration::from_secs(5);
/// 网络变化最小重试冷却：VPN / 虚拟网卡 / 易变 IPv6 抖动不得反复重置维护进度（审计 P1-08）。
pub(crate) const NETWORK_CHANGE_MIN_COOLDOWN: Duration = Duration::from_secs(15);
/// Idle / Cooldown 等待期巡查原生直连接管的最短节拍，确保直连生效后及时清零历史退避预算。
const NATIVE_DIRECT_WAIT_RECONCILE_INTERVAL: Duration = Duration::from_millis(250);
/// 维护间隔与退避的有界抖动上限百分比（±15%），防止双端同步触发风暴。
const RETRY_JITTER_PCT: u64 = 15;

#[derive(Clone, Debug)]
pub struct OobUpgradeTimingConfig {
    /// 仅隔离环回端点可模拟中继触发条件，生产路径始终查询 Iroh。
    pub exercise_loopback_relay: bool,
    pub initial_delay: Duration,
    pub backoff: [Duration; 3],
    /// 连续失败超过三级退避后进入的长时间稳态维护间隔。
    pub maintenance_interval: Duration,
    pub direct_heartbeat_interval: Duration,
    pub direct_blackhole_timeout: Duration,
}
impl Default for OobUpgradeTimingConfig {
    /// V3 默认策略：快速首试，失败按 3s→10s→30s→120s 持续维护（叠加上下有界抖动），永不永久停摆。
    fn default() -> Self {
        Self {
            exercise_loopback_relay: false,
            initial_delay: Duration::from_millis(1200),
            backoff: [3, 10, 30].map(Duration::from_secs),
            maintenance_interval: Duration::from_secs(120),
            direct_heartbeat_interval: Duration::from_millis(250),
            direct_blackhole_timeout: Duration::from_millis(1500),
        }
    }
}

/// 对退避或维护间隔施加确定性有界抖动（±15%），防止双端同时到期产生信令风暴。
pub(crate) fn jittered_retry_delay(base: Duration, seed: u64) -> Duration {
    let base_ms = base.as_millis() as u64;
    if base_ms <= 20 {
        return base;
    }
    let span = (base_ms * RETRY_JITTER_PCT) / 100;
    if span == 0 {
        return base;
    }
    let hash = seed
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(0xbf58_476d_1ce4_e5b9);
    let offset = hash % (span * 2 + 1);
    let jittered = base_ms.saturating_sub(span).saturating_add(offset);
    Duration::from_millis(jittered.max(1))
}

/// Sticky healthy OOB 判断：已有活跃且健康的 OOB Direct QUIC 侧车时，
/// 禁止原生路径探测盲目切断当前直连。
pub(crate) fn should_yield_active_oob_to_native(
    stage: Stage,
    sidecar_healthy: bool,
    native_direct_confirmed: bool,
) -> bool {
    if !native_direct_confirmed {
        return false;
    }
    if stage == Stage::ActiveDirect && sidecar_healthy {
        return false;
    }
    true
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Stage {
    Idle,
    Probing,
    Handshaking,
    ActiveDirect,
    Cooldown,
}

#[derive(Clone, Copy)]
pub(crate) struct UpgradePolicy {
    pub(crate) local_force_relay: bool,
    pub(crate) remote_force_relay: bool,
    pub(crate) remote_bits: u64,
    pub(crate) revocation: u64,
}

impl UpgradePolicy {
    /// 双端能力与分域强制中继策略（本机域与远端域互相独立）共同决定是否仍有升级资格。
    pub(crate) fn enabled(self) -> bool {
        !self.local_force_relay
            && !self.remote_force_relay
            && self.remote_bits & FEAT_OOB_P2P_UPGRADE != 0
    }
}

/// 升级许可：携带策略代次，撤销后任何已排队切换栅栏与路由发布都立即失效。
#[derive(Clone)]
pub(crate) struct CutoverPermit {
    pub(crate) policy: tokio::sync::watch::Receiver<UpgradePolicy>,
    pub(crate) revocation: u64,
}

impl CutoverPermit {
    /// 在持锁发布临界区调用：策略被撤销或强制中继打开后立即返回 `None`。
    pub(crate) fn if_current<T>(&self, publish: impl FnOnce() -> T) -> Option<T> {
        let policy = self.policy.borrow();
        if !policy.enabled() || policy.revocation != self.revocation {
            return None;
        }
        Some(publish())
    }
}

pub(crate) struct State {
    pub(crate) stage: Mutex<Stage>,
    pub(crate) diagnostic: Mutex<String>,
    pub(crate) active_nonce: Mutex<Option<u64>>,
    pub(crate) last_telemetry: Mutex<Option<V3RoundTelemetry>>,
    pub(crate) resource_limit: Mutex<TraversalResourceLimit>,
}
pub(crate) enum Start {
    Manual,
    Offer(Signal),
}

/// 升级轮次正常收敛的两种结果：交付本端直连，或探测期间原生路径已直连接管。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RoundCompletion {
    Upgraded,
    NativeDirect,
}

/// 活跃路径三态分类：明确区分已选中直连、已选中中继与尚未选路的 `Connecting`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ActivePathClass {
    Relay,
    Direct,
    Connecting,
}

/// 等待期路径观察结果：区分无变化、原生直连接管与直连回落中继，避免中继状态误报直连接管。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WaitingPathOutcome {
    Unchanged,
    NativeDirect,
    ReturnedToRelay,
}

impl WaitingPathOutcome {
    /// 返回该结果对应的准确诊断文案；无变化时不更新诊断，返回中继时绝不使用原生直连接管文案。
    pub(crate) fn diagnostic(self) -> Option<&'static str> {
        match self {
            Self::Unchanged => None,
            Self::NativeDirect => Some("原生直连接管；等待回退自动维护"),
            Self::ReturnedToRelay => Some("直连已回退中继；等待自动维护"),
        }
    }
}

/// 等待期路径观察器：记录最后一次稳定观察到的 Relay / Direct，
/// `Connecting` 瞬态不覆盖历史证据，确保 Direct 快速回落到 Relay 时仍能发现期间发生过原生直连接管。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WaitingPathTracker {
    last_observed: Option<ActivePathClass>,
}

impl WaitingPathTracker {
    /// 观察一次等待期路径并返回三态结果：当前 Direct 为原生接管，此前 Direct 且现在 Relay 为回落中继。
    pub(crate) fn observe(&mut self, active: ActivePathClass) -> WaitingPathOutcome {
        let previous = self.last_observed;
        if matches!(active, ActivePathClass::Relay | ActivePathClass::Direct) {
            self.last_observed = Some(active);
        }
        match (previous, active) {
            (_, ActivePathClass::Direct) => WaitingPathOutcome::NativeDirect,
            (Some(ActivePathClass::Direct), ActivePathClass::Relay) => {
                WaitingPathOutcome::ReturnedToRelay
            }
            _ => WaitingPathOutcome::Unchanged,
        }
    }

    /// 进入探测轮次或新的等待窗口时清空旧证据，避免跨轮次误收敛。
    pub(crate) fn reset(&mut self) {
        self.last_observed = None;
    }
}

/// 轮次结算后的统一调度结果：驱动失败预算、诊断文案、撤销信令与退避节奏。
pub(crate) struct RoundSettlement {
    pub(crate) reason: &'static str,
    pub(crate) started_direct: bool,
    pub(crate) send_abort: bool,
    pub(crate) reset_trigger: bool,
}
pub(crate) struct P2pUpgradeController {
    pub(crate) state: Arc<State>,
    pub(crate) start: mpsc::Sender<(Start, u64)>,
    pub(crate) signals: mpsc::Sender<Signal>,
    pub(crate) abort_tx: tokio::sync::watch::Sender<Option<u64>>,
    /// 专用切换栅栏通道（镜像 `abort_tx`）：避免 32 槽 `signals` 队列被 trickle 候选打满时丢失 `DirectSwitchReady`。
    pub(crate) switch_ready_tx: tokio::sync::watch::Sender<Option<(u64, u32)>>,
    pub(crate) initiator: bool,
    pub(crate) force: bool,
    pub(crate) policy: tokio::sync::watch::Sender<UpgradePolicy>,
    pub(crate) traversal: Arc<NegotiatedTraversalState>,
    pub(crate) mux: Arc<SidecarMux>,
    pub(crate) exercise_relay: bool,
    pub(crate) task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// 将活跃路径类型与隔离演练开关归约为三态，禁止把 `Connecting` 误判为原生直连。
pub(crate) fn classify_active_path_kind(
    path_kind: TransportPathKind,
    exercise_relay: bool,
) -> ActivePathClass {
    if exercise_relay {
        return ActivePathClass::Relay;
    }
    match path_kind {
        TransportPathKind::Relay => ActivePathClass::Relay,
        TransportPathKind::DirectLan | TransportPathKind::DirectWan => ActivePathClass::Direct,
        TransportPathKind::Connecting => ActivePathClass::Connecting,
    }
}

/// 读取当前已选活跃路径并分类：仅将 `is_selected()` 的直连视为原生直连接管，
/// 未选中候选路径本身归约为 `Connecting`。
pub(crate) fn classify_active_path(session: &SidecarMux, exercise_relay: bool) -> ActivePathClass {
    classify_active_path_kind(inspect_active_path_kind(&session.primary), exercise_relay)
}

/// 判断当前是否仍处于可执行 OOB 升级的中继态。
pub(crate) fn is_relayed_now(session: &SidecarMux, exercise_relay: bool) -> bool {
    classify_active_path(session, exercise_relay) == ActivePathClass::Relay
}

/// 统一评估 `activate()` 两处切换栅栏检查点：
/// 已选直连返回 `NativeDirect` 成功收敛，已选中继继续，`Connecting` 视为本轮取消而非直连接管。
pub(crate) fn evaluate_activation_checkpoint(
    active: ActivePathClass,
) -> Result<Option<RoundCompletion>, AppError> {
    match active {
        ActivePathClass::Relay => Ok(None),
        ActivePathClass::Direct => Ok(Some(RoundCompletion::NativeDirect)),
        ActivePathClass::Connecting => Err(AppError::Cancelled("原生路径连接中".into())),
    }
}

/// 对端点当前通告地址做确定性签名：只有真实集合变化才算一次网络变化。
pub(crate) fn address_signature(addr: &iroh::EndpointAddr) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut items: Vec<String> = addr.addrs.iter().map(ToString::to_string).collect();
    items.sort_unstable();
    items.dedup();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    items.hash(&mut hasher);
    hasher.finish()
}

/// 网络变化是否已过最小冷却：冷却期内只合并通知，不改写维护节拍。
pub(crate) fn network_change_allowed(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|previous| {
        now.saturating_duration_since(previous) >= NETWORK_CHANGE_MIN_COOLDOWN
    })
}

/// 等待期重试状态的可变视图：把失败计数、触发文案与下一轮时刻打包，
/// 避免收敛函数参数膨胀，同时保持 actor 局部变量的所有权不变。
pub(crate) struct WaitingRetryBudget<'a> {
    pub(crate) failures: &'a mut usize,
    pub(crate) trigger: &'a mut &'static str,
    pub(crate) next: &'a mut Instant,
}

/// 等待期原生直连接管收敛：清零旧失败预算与退避节拍，将下一轮恢复为自动首试，
/// 避免未来回退 Relay 时继承历史惩罚；`initial_delay` 至少保留 1ms 防止 `next` 立即过期空转。
pub(crate) fn converge_waiting_retry_budget(
    budget: WaitingRetryBudget<'_>,
    now: Instant,
    initial_delay: Duration,
) {
    *budget.failures = 0;
    *budget.trigger = "自动首试";
    *budget.next = now + initial_delay.max(Duration::from_millis(1));
}

/// 在 Idle / Cooldown 等待期统一观察路径并执行收敛：
/// 只有等待阶段才消费路径证据；Active round 由 `RoundCompletion::NativeDirect` 结算负责。
pub(crate) fn reconcile_waiting_path(
    stage: Stage,
    tracker: &mut WaitingPathTracker,
    active: ActivePathClass,
    budget: WaitingRetryBudget<'_>,
    now: Instant,
    initial_delay: Duration,
) -> WaitingPathOutcome {
    if !matches!(stage, Stage::Idle | Stage::Cooldown) {
        return WaitingPathOutcome::Unchanged;
    }
    let outcome = tracker.observe(active);
    if matches!(
        outcome,
        WaitingPathOutcome::NativeDirect | WaitingPathOutcome::ReturnedToRelay
    ) {
        converge_waiting_retry_budget(budget, now, initial_delay);
    }
    outcome
}

/// 将等待期路径结果写入诊断文案：仅 NativeDirect / ReturnedToRelay 更新，且各自使用准确措辞。
pub(crate) fn update_waiting_path_diagnostic(
    diagnostic: &Mutex<String>,
    outcome: WaitingPathOutcome,
) {
    if let Some(message) = outcome.diagnostic() {
        *diagnostic.lock() = message.to_owned();
    }
}

/// 将路径事件映射为等待期可观察的活跃路径分类；Selected 事件优先使用事件携带地址,
/// 避免事件已经回落到 Relay 后再用当前快照丢失刚才发生的 Direct 选路。
pub(crate) fn classify_path_event(
    event: &PathEvent,
    session: &SidecarMux,
    exercise_relay: bool,
) -> ActivePathClass {
    match event {
        PathEvent::Selected { remote_addr, .. } => {
            let kind = match remote_addr {
                TransportAddr::Ip(addr) => crate::stats::classify_ip_path_kind(addr.ip()),
                TransportAddr::Relay(_) => TransportPathKind::Relay,
                _ => TransportPathKind::Connecting,
            };
            classify_active_path_kind(kind, exercise_relay)
        }
        _ => classify_active_path(session, exercise_relay),
    }
}

/// 拉取下一条路径事件供 `select!` 竞争；流结束返回 `None`，调用方须关闭该分支避免立即就绪空转。
pub(crate) async fn next_path_event(
    stream: &mut std::pin::Pin<Box<PathEventStream>>,
) -> Option<PathEvent> {
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

/// 创建等待期巡检节拍：必须持久持有并设置 `MissedTickBehavior::Delay`，
/// 防止其他高优先级分支 `continue` 时反复重建 timer 导致巡检饥饿。
pub(crate) fn waiting_path_reconcile_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval(NATIVE_DIRECT_WAIT_RECONCILE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// 原生直连接管：提升撤销代次，令已排队或被占用的切换许可立即失效，
/// 防止过时 `WriteOp::Cutover` 在回退前安装直连写端（审计 P1-09）。
pub(crate) fn revoke_pending_cutover(policy: &tokio::sync::watch::Sender<UpgradePolicy>) {
    policy.send_modify(|policy| {
        policy.revocation = policy.revocation.wrapping_add(1);
    });
}

/// 统一结算升级轮次结果。
///
/// 设计原因：原生直连接管意味着目标已收敛，不得按错误累加 `failures` 或发送 `Abort`，
/// 否则后续从直连回退到 Relay 时会陷入 30s/90s/300s 长退避；策略撤销导致的失败不计入预算。
pub(crate) fn settle_round_result(
    result: Result<RoundCompletion, AppError>,
    failures: &mut usize,
    policy_enabled: bool,
) -> RoundSettlement {
    match result {
        Ok(RoundCompletion::NativeDirect) => {
            *failures = 0;
            RoundSettlement {
                reason: "原生直连接管",
                started_direct: true,
                send_abort: false,
                reset_trigger: true,
            }
        }
        Ok(RoundCompletion::Upgraded) => {
            *failures = 0;
            RoundSettlement {
                reason: "直连回退",
                started_direct: true,
                send_abort: false,
                reset_trigger: true,
            }
        }
        Err(err) => {
            if policy_enabled {
                *failures = failures.saturating_add(1);
            }
            RoundSettlement {
                reason: upgrade_failure_reason(&err),
                started_direct: false,
                send_abort: true,
                reset_trigger: false,
            }
        }
    }
}
