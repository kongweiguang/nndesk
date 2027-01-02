//! 隐私屏统一生命周期控制器与可验证资源账本。
//!
//! 设计原因：将状态机与资源账本收敛为无 I/O 的纯状态机，并严格区分「正常持有资源」与
//! 「撤销后尚未确认恢复的异常责任」；核心状态机拆离至 `controller.rs`，
//! 显示器拓扑覆盖与有界重试调度拆离至 `layout_sync.rs`。
//!
//! @author kongweiguang

mod controller;
mod layout_sync;

pub use controller::PrivacyLifecycleController;
pub use layout_sync::{
    CurtainSlotInitialVisibility, DisplayCoverageBounds, LayoutSyncFailureAction,
    MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS, MacLayoutResyncStateMachine,
    current_screens_covered_by, decide_curtain_slot_initial_visibility,
    decide_layout_sync_failure_action, plan_curtain_slot_initial_visibilities,
};

use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_domain::PrivacyScreenMode;

/// 隐私安全状态变化主动推送回调：本地紧急退出或恢复完成时通知活跃控制端权威状态。
pub type PrivacyStatePushCallback = Arc<dyn Fn() + Send + Sync>;

static PRIVACY_STATE_PUSH_CALLBACKS: OnceLock<Mutex<Vec<(u64, PrivacyStatePushCallback)>>> =
    OnceLock::new();
static NEXT_PUSH_CALLBACK_ID: AtomicU64 = AtomicU64::new(1);

/// 注册安全状态主动推送回调，返回唯一句柄供会话结束/换绑时注销。
pub fn register_privacy_state_push_callback(callback: PrivacyStatePushCallback) -> u64 {
    let id = NEXT_PUSH_CALLBACK_ID.fetch_add(1, Ordering::AcqRel);
    PRIVACY_STATE_PUSH_CALLBACKS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push((id, callback));
    id
}

/// 注销已结束会话的安全状态推送回调，避免向已断线对端堆积推送。
pub fn unregister_privacy_state_push_callback(id: u64) {
    if let Some(slot) = PRIVACY_STATE_PUSH_CALLBACKS.get() {
        slot.lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(cb_id, _)| *cb_id != id);
    }
}

/// 安全状态推送回调 RAII 注册句柄：宿主任务退出或 abort 时自动注销，避免向已断线对端推送。
#[derive(Debug)]
pub struct PrivacyStatePushRegistration {
    id: u64,
}

impl PrivacyStatePushRegistration {
    /// 注册回调并返回在 Drop 时自动注销的生命周期守卫。
    pub fn new(callback: PrivacyStatePushCallback) -> Self {
        Self {
            id: register_privacy_state_push_callback(callback),
        }
    }
}

impl Drop for PrivacyStatePushRegistration {
    fn drop(&mut self) {
        unregister_privacy_state_push_callback(self.id);
    }
}

/// 通知当前全部活跃控制端回调主动推送最新权威安全状态；先拷贝再回调避免持锁重入。
pub fn notify_privacy_state_push_callbacks() {
    let callbacks: Vec<_> = PRIVACY_STATE_PUSH_CALLBACKS
        .get()
        .map(|slot| {
            slot.lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .map(|(_, cb)| Arc::clone(cb))
                .collect()
        })
        .unwrap_or_default();
    for callback in callbacks {
        callback();
    }
}

/// 统一的隐私屏生命周期命令超时（GUI 命令与宿主命令共享同一上限）。
pub const PRIVACY_TRANSITION_TIMEOUT: Duration = Duration::from_secs(4);

/// 隐私屏显式生命周期阶段。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrivacyLifecyclePhase {
    #[default]
    Off,
    Enabling,
    Active,
    Disabling,
    RecoveryPending,
}

/// 可验证的隐私屏运行资源类别。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum PrivacyResource {
    /// 防窥保护幕 GUI 线程与窗口集合（含待回收句柄）。
    CurtainWindows,
    /// 真熄屏虚拟屏接管与原始物理拓扑恢复责任。
    PhysicalDisplayTakeover,
    /// 防窥占用的虚拟屏槽位。
    VirtualDisplaySlot,
    /// 系统物理光标隐藏会话。
    CursorHidden,
    /// 物理键鼠锁定引用。
    InputLockReference,
    /// CCD 熄屏看门狗保护位。
    CcdWatchdog,
    /// 系统光标隐藏看门狗保护位。
    CursorWatchdog,
}

/// 资源账本：`active` 为当前正常持有并将在退出时释放的资源；`recovery` 为已撤销但尚未确认恢复的资源。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PrivacyResourceLedger {
    active: BTreeSet<PrivacyResource>,
    recovery: BTreeSet<PrivacyResource>,
}

impl PrivacyResourceLedger {
    /// 构造空账本常量。
    pub const fn empty() -> Self {
        Self {
            active: BTreeSet::new(),
            recovery: BTreeSet::new(),
        }
    }

    /// 登记正常持有资源；重复登记幂等，并清除同类的历史恢复责任。
    pub fn activate(&mut self, resource: PrivacyResource) {
        self.recovery.remove(&resource);
        self.active.insert(resource);
    }

    /// 在撤销/破坏性恢复动作前把资源从正常持有转入待确认恢复集合。
    pub fn begin_recovery(&mut self, resource: PrivacyResource) {
        self.active.remove(&resource);
        self.recovery.insert(resource);
    }

    /// 将全部正常持有资源转为待确认恢复（Off/超时/失败路径使用）。
    pub fn begin_all_recovery(&mut self) {
        self.recovery.append(&mut self.active);
    }

    /// 仅在资源经确认已恢复/确认从未创建后解除恢复与持有记录。
    pub fn confirm_recovered(&mut self, resource: PrivacyResource) {
        self.active.remove(&resource);
        self.recovery.remove(&resource);
    }

    /// 判断某资源当前是否正常持有。
    pub fn has_active_resource(&self, resource: PrivacyResource) -> bool {
        self.active.contains(&resource)
    }

    /// 当前是否仍正常持有任意资源。
    pub fn has_active(&self) -> bool {
        !self.active.is_empty()
    }

    /// 是否仍有已撤销但未确认恢复的资源责任。
    pub fn has_recovery(&self) -> bool {
        !self.recovery.is_empty()
    }

    /// 进程/会话退出时是否需要清理（正常持有或恢复责任任一存在）。
    pub fn needs_cleanup_on_exit(&self) -> bool {
        self.has_active() || self.has_recovery()
    }

    /// 返回正常持有的资源列表。
    pub fn active_resources(&self) -> Vec<PrivacyResource> {
        self.active.iter().copied().collect()
    }

    /// 返回待确认恢复的资源列表。
    pub fn pending_recovery_resources(&self) -> Vec<PrivacyResource> {
        self.recovery.iter().copied().collect()
    }

    /// 清空全部记录（仅应在显式核对所有资源均不存在后调用）。
    pub fn clear_confirmed(&mut self) {
        self.active.clear();
        self.recovery.clear();
    }
}

/// 一次生命周期命令代次令牌；迟到完成必须携带原令牌以便识别过期。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrivacyTransitionToken {
    pub generation: u64,
    pub requested: PrivacyScreenMode,
}

/// 命令完成后的控制决策：调用方据此决定直接落地还是立即执行 `Off` 补偿。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrivacyCompletionDecision {
    /// 正常进入目标状态。
    Applied {
        phase: PrivacyLifecyclePhase,
        effective: PrivacyScreenMode,
    },
    /// 令牌已过期或目标已被切为 `Off`，必须立即执行补偿恢复。
    CompensateOff { generation: u64, reason: String },
    /// 本次操作失败，目标已切换为 `Off`；若仍有资源责任则保持 `RecoveryPending`。
    Failed {
        phase: PrivacyLifecyclePhase,
        error: String,
    },
}
