//! 主控端期望配置与运行态协商解耦模型（B14）及快照同步门控策略（P1）。
//!
//! 设计原因与约束：
//! - **B14**：严格物理隔离不可变用户期望 `desired_profile` 与运行期协商态 `negotiated` / 乐观过渡窗口
//!   `optimistic_profile`。临时软解钳制、远端不支持 HEVC/4:4:4 或 ABR 降速绝不得回写 `desired_profile`，
//!   避免用户仅调节音量等无关操作时把降级配置永久落盘；
//! - **P1**：稳态视频帧到达时，仅在 `force_refresh`、UI 外壳修订号（`chrome_revision`）变更、
//!   会话代次变更或空闲轮询到期时才克隆并同步 `ViewerSessionSnapshot`，彻底消除 60–144Hz 整棵 GPUI 树重排。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::StreamNegotiation;
use nndesk_domain::{SessionGeneration, StreamProfile};

/// 会话窗口空闲轮询快照间隔（毫秒）。
pub const SNAPSHOT_POLL_INTERVAL_MS: u64 = 240;

/// 判定本轮是否必须先同步会话快照（保留旧版 3 参兼容签名，但推荐调用 `should_sync_snapshot_for_event`）。
///
/// 设计约束（P1）：
/// 新帧到达本身不再无条件触发整棵 UI 树快照克隆；仅在强制刷新或轮询周期到达时返回 `true`。
/// 涉及代次切换或 UI 外壳变化时，必须传入修订号至 `should_sync_snapshot_for_event`。
pub const fn should_sync_snapshot_before_frame(
    force_refresh: bool,
    _has_latest_frame: bool,
    elapsed_since_last_snapshot_ms: u64,
) -> bool {
    force_refresh || elapsed_since_last_snapshot_ms >= SNAPSHOT_POLL_INTERVAL_MS
}

/// 精确判定本轮是否必须克隆并应用 `ViewerSessionSnapshot` 的输入条件集合（P1）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnapshotSyncInput {
    /// 外部显式请求强制刷新（如阶段切换、协商更新、拓扑/端口映射变更）。
    pub force_refresh: bool,
    /// 当前会话的 UI 外壳修订号（仅 chrome 状态变化时递增）。
    pub chrome_revision: u64,
    /// 窗口泵上一次成功应用的 UI 外壳修订号。
    pub last_synced_chrome_revision: u64,
    /// 当前已知会话代次（若本帧属于新代次则必须先应用快照清理旧残帧）。
    pub current_generation: SessionGeneration,
    /// 窗口泵上一次成功同步快照时的会话代次。
    pub last_synced_generation: Option<SessionGeneration>,
    /// 距离上次同步快照经过的毫秒数。
    pub elapsed_since_last_snapshot_ms: u64,
}

/// P1 零冗余快照同步判据：稳态视频帧（同代次、`chrome_revision` 未变且未到轮询周期）
/// 返回 `false`，避免每帧克隆 `ViewerSessionSnapshot` 与触发整棵 GPUI 树 `cx.notify()`。
pub const fn should_sync_snapshot_for_event(input: SnapshotSyncInput) -> bool {
    if input.force_refresh {
        return true;
    }
    if input.chrome_revision != input.last_synced_chrome_revision {
        return true;
    }
    match input.last_synced_generation {
        None => true,
        Some(prev) if prev.0 != input.current_generation.0 => true,
        Some(_) => input.elapsed_since_last_snapshot_ms >= SNAPSHOT_POLL_INTERVAL_MS,
    }
}

/// 严格隔离用户期望配置与运行期协商态的会话画质状态容器（B14）。
#[derive(Clone, Debug)]
pub struct SessionProfileState {
    desired: StreamProfile,
    negotiated: Option<StreamNegotiation>,
    optimistic: Option<(Instant, StreamProfile)>,
    optimistic_window: Duration,
}

impl SessionProfileState {
    /// 以用户初始期望配置构造状态容器。
    pub fn new(initial_desired: StreamProfile, optimistic_window: Duration) -> Self {
        Self {
            desired: initial_desired,
            negotiated: None,
            optimistic: None,
            optimistic_window,
        }
    }

    /// 读取不可被协商降级污染的用户期望 `desired_profile`。
    pub fn desired(&self) -> &StreamProfile {
        &self.desired
    }

    /// 读取最近一次权威远端协商结果（可能因能力限制低于 `desired`）。
    pub fn negotiated(&self) -> Option<&StreamNegotiation> {
        self.negotiated.as_ref()
    }

    /// 用户显式调整配置时更新 `desired_profile` 并打开乐观防闪回窗口。
    pub fn set_user_desired(&mut self, profile: StreamProfile, now: Instant) {
        self.desired = profile.clone();
        self.optimistic = Some((now, profile));
    }

    /// 记录远端权威协商结果并解除乐观保护锁；**绝不修改 `desired`**（B14 铁律）。
    pub fn apply_negotiated(&mut self, negotiated: StreamNegotiation) {
        self.optimistic = None;
        self.negotiated = Some(negotiated);
    }

    /// 清除乐观窗口（热更新发送失败时调用）。
    pub fn clear_optimistic(&mut self) {
        self.optimistic = None;
    }

    /// 解析当前向 UI 展示的期望配置：保护期内返回乐观值，否则始终返回 `desired`。
    pub fn effective_ui_profile(&self, now: Instant) -> StreamProfile {
        if let Some((started_at, ref opt)) = self.optimistic
            && now.saturating_duration_since(started_at) < self.optimistic_window
        {
            return opt.clone();
        }
        self.desired.clone()
    }

    /// 基于用户期望生成软解钳制后的瞬态拨号配置副本；**绝不修改内部 `desired`**（B14）。
    pub fn clamped_for_software_decoder(&self) -> StreamProfile {
        let mut dial_profile = self.desired.clone();
        dial_profile.preferred_codec = nndesk_domain::VideoCodecKind::H264;
        dial_profile.chroma = nndesk_domain::ChromaSubsampling::Yuv420;
        dial_profile.color_depth = nndesk_domain::ColorDepth::Bit8;
        dial_profile
    }
}
