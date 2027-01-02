//! 物理显示器覆盖边界判定、拓扑热插拔回滚守卫与 SCK 排除有界重试调度状态机。
//!
//! @author kongweiguang

use std::time::Duration;

/// 物理显示器与防窥遮罩窗口的逻辑覆盖矩形描述（用于跨平台纯状态机判定拓扑变化覆盖关系）。
///
/// 设计原因：仅靠窗口数量比较（`windows.count < screens.count`）无法识别「拔掉旧屏同时接入新屏」
/// 或「单屏分辨率扩大」等覆盖缺口；按 `display_id` 与矩形包含关系联合判定可避免漏遮。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct DisplayCoverageBounds {
    pub display_id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl DisplayCoverageBounds {
    /// 构造仅以 `CGDirectDisplayID` 标识的覆盖描述符（宽高为 0 表示按屏幕 ID 集合等价覆盖）。
    pub const fn by_display_id(display_id: u32) -> Self {
        Self {
            display_id,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }
    }

    /// 构造包含逻辑坐标与尺寸的完整显示器覆盖描述符。
    pub const fn new(display_id: u32, x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            display_id,
            x,
            y,
            width,
            height,
        }
    }

    /// 判断当前窗口覆盖边界是否完整覆盖目标物理屏幕边界。
    ///
    /// 约束：当 `display_id` 均非 0 时要求 ID 匹配；若未提供显式尺寸（`width == 0 && height == 0`）
    /// 则退化为纯 ID 集合覆盖判定，否则严格校逻辑矩形包含关系（防溢出使用 `i64` 计算边界）。
    pub fn covers(&self, target: &Self) -> bool {
        let id_matches =
            self.display_id == 0 || target.display_id == 0 || self.display_id == target.display_id;
        if !id_matches {
            return false;
        }
        if (self.width == 0 && self.height == 0) || (target.width == 0 && target.height == 0) {
            return true;
        }
        let self_left = i64::from(self.x);
        let self_top = i64::from(self.y);
        let self_right = self_left + i64::from(self.width);
        let self_bottom = self_top + i64::from(self.height);
        let target_left = i64::from(target.x);
        let target_top = i64::from(target.y);
        let target_right = target_left + i64::from(target.width);
        let target_bottom = target_top + i64::from(target.height);
        self_left <= target_left
            && self_top <= target_top
            && self_right >= target_right
            && self_bottom >= target_bottom
    }
}

/// 屏幕拓扑变化后 SCK 排除窗口同步失败时的布局处置决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutSyncFailureAction {
    /// 旧窗口集合已能完整覆盖当前全部物理显示器（如拔出副屏或同屏无扩张重排）：允许回滚至旧窗口集合。
    RollbackToPreviousWindows,
    /// 旧窗口集合无法覆盖当前全部物理显示器（如热插拔新增扩展屏或屏幕扩张）：
    /// 严禁缩回旧窗口集合让新增屏幕裸露，必须保留全屏新遮罩并显影，同时标记需重试同步 SCK 排除。
    PreserveFullCoverageAndResync,
}

/// 判定给定幕布集合是否完整覆盖当前所有物理显示器。
///
/// 约束：空屏幕列表返回 `false`，避免在显示器短暂重配置空窗期误判为覆盖满足而撤销保护幕。
pub fn current_screens_covered_by(
    current_screens: &[DisplayCoverageBounds],
    covered_windows: &[DisplayCoverageBounds],
) -> bool {
    if current_screens.is_empty() || covered_windows.is_empty() {
        return false;
    }
    current_screens
        .iter()
        .all(|screen| covered_windows.iter().any(|window| window.covers(screen)))
}

/// 屏幕拓扑热插拔导致 SCK 排除同步失败时，决策是否允许回滚到旧幕布集合。
///
/// 设计取舍：安全防泄密优先于旧窗口复用。只要旧幕布无法完整覆盖当前物理屏幕集合，
/// 就禁止回滚缩回旧集合，改由调用方保留全屏新幕布、显影黑屏遮罩并异步有界重试排除同步。
pub fn decide_layout_sync_failure_action(
    old_covered: &[DisplayCoverageBounds],
    current_screens: &[DisplayCoverageBounds],
) -> LayoutSyncFailureAction {
    if current_screens_covered_by(current_screens, old_covered) {
        LayoutSyncFailureAction::RollbackToPreviousWindows
    } else {
        LayoutSyncFailureAction::PreserveFullCoverageAndResync
    }
}

/// macOS 屏幕拓扑排除同步有界重试的默认最大重试次数。
pub const MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS: u32 = 6;

/// 屏幕拓扑 SCK 排除同步失败后的纯状态机有界重试调度模型。
///
/// 设计意图：将重试次数上限、代次作废判定与指数退避间隔收敛为无 I/O 状态机，
/// 既供 `MacPowerControl` 后台恢复线程驱动，也可在任意平台通过单元测试确定性校验边界。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MacLayoutResyncStateMachine {
    pending: bool,
    target_epoch: u64,
    window_ids: Vec<u32>,
    attempts: u32,
    max_attempts: u32,
    base_backoff: Duration,
    max_backoff: Duration,
    last_error: Option<String>,
}

impl Default for MacLayoutResyncStateMachine {
    fn default() -> Self {
        Self::new(
            MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS,
            Duration::from_millis(50),
            Duration::from_secs(1),
        )
    }
}

impl MacLayoutResyncStateMachine {
    /// 构造有界重试状态机；`max_attempts` 至少为 1，防止错误配置导致完全不重试。
    pub fn new(max_attempts: u32, base_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            pending: false,
            target_epoch: 0,
            window_ids: Vec::new(),
            attempts: 0,
            max_attempts: max_attempts.max(1),
            base_backoff,
            max_backoff: max_backoff.max(base_backoff),
            last_error: None,
        }
    }

    /// 登记一次新的布局排除重同步任务；新代次会重置已消耗的重试预算。
    pub fn schedule(&mut self, epoch: u64, window_ids: Vec<u32>, reason: Option<String>) {
        if epoch == 0 {
            return;
        }
        self.pending = true;
        self.target_epoch = epoch;
        self.window_ids = window_ids;
        self.attempts = 0;
        self.last_error = reason;
    }

    /// 判断当前是否仍有待执行的有界重试任务。
    pub const fn is_pending(&self) -> bool {
        self.pending && self.attempts < self.max_attempts
    }

    /// 返回当前待重同步的布局代次。
    pub const fn target_epoch(&self) -> u64 {
        self.target_epoch
    }

    /// 返回已执行的重试次数。
    pub const fn attempts(&self) -> u32 {
        self.attempts
    }

    /// 返回配置的最大重试次数。
    pub const fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    /// 返回最近一次失败原因。
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// 返回当前需要重同步的窗口 ID 列表。
    pub fn window_ids(&self) -> &[u32] {
        &self.window_ids
    }

    /// 计算下一次重试前的退避等待时长（按指数退避并封顶至 `max_backoff`）。
    pub fn next_backoff(&self) -> Duration {
        let shift = self.attempts.min(16);
        let factor = 1u32 << shift;
        self.base_backoff
            .saturating_mul(factor)
            .min(self.max_backoff)
    }

    /// 记录指定代次重同步成功并清空待重试状态；过期代次调用静默忽略。
    pub fn mark_succeeded(&mut self, epoch: u64) -> bool {
        if !self.pending || epoch != self.target_epoch {
            return false;
        }
        self.pending = false;
        self.attempts = 0;
        self.window_ids.clear();
        self.last_error = None;
        true
    }

    /// 记录指定代次一次重试失败；返回 `true` 表示仍有剩余预算可继续重试，`false` 表示已耗尽预算或代次过期。
    pub fn mark_failed(&mut self, epoch: u64, error: impl Into<String>) -> bool {
        if !self.pending || epoch != self.target_epoch {
            return false;
        }
        self.attempts = self.attempts.saturating_add(1);
        self.last_error = Some(error.into());
        if self.attempts >= self.max_attempts {
            self.pending = false;
            return false;
        }
        true
    }

    /// 因切换至 `Off`、紧急退出或新事务接管而取消当前待重试任务。
    pub fn cancel(&mut self) {
        self.pending = false;
        self.target_epoch = 0;
        self.attempts = 0;
        self.window_ids.clear();
        self.last_error = None;
    }
}

/// 重建防窥幕布槽位时的初始可见性策略。
///
/// 设计原因：首次开启防窥必须以 `alphaValue = 0.0` 延迟显影，等待 SCK 完成窗口排除后再显影，
/// 避免采集端录到黑幕造成黑屏自锁；而在防窥已显影状态下发生热插拔/拓扑换代时，只有已被
/// 上一代已显影幕布完整覆盖的屏幕可以 `0.0` 延迟切换（无缝覆盖在旧幕布之上），任何未被
/// 旧幕布覆盖的新增或扩容屏幕必须立即 `alphaValue = 1.0` 遮挡并置前，防止同步窗口期内泄密。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CurtainSlotInitialVisibility {
    /// 以 `alphaValue = 0.0` 创建并等待 SCK 排除同步提交后再显影。
    DeferredHidden,
    /// 立即以 `alphaValue = 1.0` 显影并置前遮挡，防止新屏或扩容区域裸露。
    ImmediateOpaque,
}

impl CurtainSlotInitialVisibility {
    /// 返回对应策略的窗口初始透明度（`0.0` 或 `1.0`）。
    pub const fn alpha_value(self) -> f64 {
        match self {
            Self::DeferredHidden => 0.0,
            Self::ImmediateOpaque => 1.0,
        }
    }
}

/// 判定单个重建防窥槽位的初始透明度/可见性策略。
///
/// 约束：
/// - `curtain_already_revealed == false` 表示处于首次开启两阶段准备期，必须全部延迟显影；
/// - `curtain_already_revealed == true` 时，仅当 `previously_covered` 中存在能完整覆盖
///   `screen` 的已显影旧槽位才延迟显影（使用 `DisplayCoverageBounds::by_display_id` 时按
///   display ID 集合匹配，使用完整矩形时联合核验 ID 与包含关系），其余新增或扩容屏幕一律立即置为不透明。
pub fn decide_curtain_slot_initial_visibility(
    curtain_already_revealed: bool,
    previously_covered: &[DisplayCoverageBounds],
    screen: &DisplayCoverageBounds,
) -> CurtainSlotInitialVisibility {
    if !curtain_already_revealed {
        return CurtainSlotInitialVisibility::DeferredHidden;
    }
    if previously_covered.iter().any(|prev| prev.covers(screen)) {
        CurtainSlotInitialVisibility::DeferredHidden
    } else {
        CurtainSlotInitialVisibility::ImmediateOpaque
    }
}

/// 批量规划当前所有物理屏幕的重建防窥槽位初始可见性策略。
pub fn plan_curtain_slot_initial_visibilities(
    curtain_already_revealed: bool,
    previously_covered: &[DisplayCoverageBounds],
    current_screens: &[DisplayCoverageBounds],
) -> Vec<(DisplayCoverageBounds, CurtainSlotInitialVisibility)> {
    current_screens
        .iter()
        .copied()
        .map(|screen| {
            let policy = decide_curtain_slot_initial_visibility(
                curtain_already_revealed,
                previously_covered,
                &screen,
            );
            (screen, policy)
        })
        .collect()
}
