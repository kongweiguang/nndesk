//! 宿主光标运行器快照、流状态与耐久发布队列数据模型。
//!
//! @author kongweiguang

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use nndesk_application::{
    CursorBackendCapabilities, CursorCaptureMode, CursorMode, CursorObservation,
    CursorStreamScope, HostCursorCoordinator,
};
use nndesk_media::{CursorBoundaryFeed, CursorCaptureBoundary, CursorMailbox, HostMediaRunner};
use nndesk_protocol::CursorBitmap;

use super::{CursorPublisher, PreparedWireReservation};

/// 运行器替换时迁移的真实邮箱、同步边界 FIFO 和 Move不变身份。
#[derive(Clone)]
pub struct CursorRunnerSnapshot {
    pub mailbox: Arc<CursorMailbox>,
    pub boundary_feed: CursorBoundaryFeed,
    pub identity: u64,
    pub applied_revision: u64,
    pub applied_mode: CursorCaptureMode,
}

impl CursorRunnerSnapshot {
    /// 从真实运行器读取 Move 不变 ID、平台已应用状态和同步边界 Feed。
    pub fn from_runner(runner: &HostMediaRunner) -> Self {
        let (applied_revision, applied_mode) = runner.applied_cursor_capture_state();
        Self::from_parts(
            runner.cursor_mailbox(),
            runner.cursor_boundary_feed(),
            runner.runner_id(),
            applied_revision,
            applied_mode,
        )
    }

    /// 契约测试注入独立 Feed 和身份；初始已应用状态必须显式提供。
    pub fn from_parts(
        mailbox: Arc<CursorMailbox>,
        boundary_feed: CursorBoundaryFeed,
        identity: u64,
        applied_revision: u64,
        applied_mode: CursorCaptureMode,
    ) -> Self {
        Self {
            mailbox,
            boundary_feed,
            identity,
            applied_revision,
            applied_mode,
        }
    }
}

/// 在途捕获命令只跟踪平台命令目标；已编码帧边界由独立的呈现水位排序。
#[derive(Clone, Copy)]
pub struct InFlightCommand {
    pub target_mode: CursorCaptureMode,
}

/// 每流有界待呈现队列上限；视频发送前预留槽位，满时在转发前背压而非覆盖旧边界。
pub const MAX_PENDING_PRESENTATIONS: usize = 128;

/// 耐久待呈现事务；`wire_frame_seq == None` 表示仍在等待合格视频帧。
#[derive(Clone)]
pub struct PendingPresentation {
    pub requested_mode: CursorMode,
    pub actual_mode: CursorCaptureMode,
    pub revision: u64,
    pub first_runner_frame_seq: u64,
    pub wire_frame_seq: Option<u64>,
    /// 生产侧预编码帧序号；用于提交线缆序号或传输失败时精确回收本帧新增项。
    pub wire_runner_frame_seq: Option<u64>,
    pub runner_generation: u64,
    pub force_epoch: bool,
}

/// 每流耐久出版状态；呈现优先，强制快照失败后必须可独立重试。
#[derive(Default)]
pub struct PendingPublication {
    pub presentations: VecDeque<PendingPresentation>,
    pub needs_forced_snapshot: bool,
}

pub struct CursorStreamState {
    pub coordinator: HostCursorCoordinator,
    pub backend_label: String,
    pub requested_mode: CursorMode,
    pub applied_revision: u64,
    pub applied_mode: CursorCaptureMode,
    pub in_flight: Option<InFlightCommand>,
    pub presented: CursorCaptureBoundary,
    pub presented_requested_mode: CursorMode,
    pub presented_privacy_active: bool,
    pub presented_wire_frame_seq: u64,
    pub mailbox: Option<Arc<CursorMailbox>>,
    pub boundary_feed: Option<CursorBoundaryFeed>,
    pub runner_identity: u64,
    pub runner_generation: u64,
    pub publication: PendingPublication,
    /// 已完成 FIFO 预留但尚未提交线缆序号的 runner 帧；防止发送期间重复排空或扩容。
    pub prepared_wire_frame_seq: Option<u64>,
    pub prepared_wire_generation: u64,
    /// 本帧从 Feed 排空的边界；传输取消时按原顺序归还，提交成功后随队列保留。
    pub prepared_wire_boundaries: Vec<CursorCaptureBoundary>,
    /// 本条流当前运行器已确认收敛到的策略代次。
    pub reconciled_policy_revision: u64,
    /// 替换代次已通过传输的预留；保留到旧回调提交或取消，不阻塞新代次。
    pub superseded_preparations: Vec<PreparedWireReservation>,
    /// 128 项满载时替换运行器的初始所有权呈现，绝不因队列满而丢失。
    pub pending_initial_presentation: Option<PendingPresentation>,
    pub last_observation: Option<CursorObservation>,
    pub cached_shape: Option<(u64, Arc<CursorBitmap>)>,
}

impl CursorStreamState {
    /// 按后端能力创建流状态，分别保存请求、平台应用和最后呈现三类值。
    pub(super) fn new(
        scope: CursorStreamScope,
        requested_mode: CursorMode,
        backend_label: &str,
        view_only: bool,
        peer_supported: bool,
        privacy_active: bool,
    ) -> Self {
        let mut coordinator = HostCursorCoordinator::new(
            scope,
            requested_mode,
            CursorBackendCapabilities::for_backend_label(backend_label),
            view_only,
        );
        coordinator.set_peer_supports_cursor_presentation(peer_supported);
        let planned = coordinator
            .plan_capture_mode(requested_mode, privacy_active)
            .capture_mode;
        Self {
            coordinator,
            backend_label: backend_label.to_owned(),
            requested_mode,
            applied_revision: 0,
            applied_mode: planned,
            in_flight: None,
            presented: CursorCaptureBoundary {
                revision: 0,
                capture_mode: planned,
                first_runner_frame_seq: 1,
            },
            presented_requested_mode: requested_mode,
            presented_privacy_active: privacy_active,
            presented_wire_frame_seq: 0,
            mailbox: None,
            boundary_feed: None,
            runner_identity: 0,
            runner_generation: 0,
            publication: PendingPublication::default(),
            prepared_wire_frame_seq: None,
            prepared_wire_generation: 0,
            prepared_wire_boundaries: Vec::new(),
            reconciled_policy_revision: 0,
            superseded_preparations: Vec::new(),
            pending_initial_presentation: None,
            last_observation: None,
            cached_shape: None,
        }
    }

    /// 非破坏性读取完整快照，耐久重试不得提前确认 mailbox 的脏标记。
    pub fn snapshot(&self) -> Option<CursorObservation> {
        let mut observation = self
            .mailbox
            .as_ref()
            .and_then(|mailbox| mailbox.snapshot())
            .or_else(|| self.last_observation.clone())?;
        if observation.shape.is_none()
            && let Some((shape_id, shape)) = &self.cached_shape
            && *shape_id == observation.shape_id
        {
            observation.shape = Some(Arc::clone(shape));
        }
        Some(observation)
    }

    /// 缓存当前代次观察，供能力补发和帧边界快照使用。
    pub fn cache_observation(&mut self, observation: &CursorObservation) {
        if let Some(shape) = &observation.shape {
            self.cached_shape = Some((observation.shape_id, Arc::clone(shape)));
        }
        self.last_observation = Some(observation.clone());
    }
}

pub struct PendingDisplaySwitch {
    pub display_id: u16,
    pub backend_label: String,
    pub binding_generation: u64,
    pub runner_generation: u64,
    pub snapshot: CursorRunnerSnapshot,
}

#[derive(Default)]
pub struct CursorRegistryState {
    pub primary_display_id: Option<u16>,
    pub primary: Option<CursorStreamState>,
    pub displays: HashMap<u16, CursorStreamState>,
    pub peer_supported: bool,
    pub privacy_active: bool,
    pub view_only: bool,
    pub next_binding_generation: u64,
    pub publisher: Option<CursorPublisher>,
    pub pending_display_switch: Option<PendingDisplaySwitch>,
    /// 待切屏期间被延迟的捕获命令必须在目标首帧安装后针对新绑定重放。
    pub pending_capture_reconcile: bool,
    /// 单调递增的期望捕获策略代次；策略变更与主屏运行器安装都会推进。
    pub desired_policy_revision: u64,
}

/// 主屏初始化参数包；保持配置项显式，避免组合根出现易错的长参数列表。
pub struct PrimaryCursorConfig<'a> {
    pub display_id: u16,
    pub binding_generation: u64,
    pub requested_mode: CursorMode,
    pub backend_label: &'a str,
    pub view_only: bool,
    pub peer_supported: bool,
    pub privacy_active: bool,
}
