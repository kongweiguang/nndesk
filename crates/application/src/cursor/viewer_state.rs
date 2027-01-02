//! 查看方光标状态模型与纯状态迁移辅助函数：有界形状缓存、epoch 提交与帧水位提升。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use nndesk_domain::{
    CursorCaptureMode, CursorFallbackReason, CursorMode, CursorPresentation,
};
use nndesk_protocol::{CursorBitmap, CursorPresentationUpdate, CursorStreamScope};

/// 查看方形状缓存上限；超过时优先淘汰非当前形状，防止长期会话内存无界增长。
pub(super) const MAX_CACHED_CURSOR_SHAPES: usize = 64;
/// 每个流保留的未来 epoch 数上限，避免异常对端强制无界缓存。
pub(super) const MAX_PENDING_CURSOR_EPOCHS: usize = 16;

/// 查看方本地窗口与原生隐藏能力上下文；远端状态由协调器按显示器填充。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewerDecisionContext {
    pub is_streaming: bool,
    pub window_active: bool,
    pub pointer_in_video: bool,
    pub pointer_over_local_ui: bool,
    pub view_only: bool,
    pub requested_mode: CursorMode,
    pub native_hide_supported: bool,
    pub native_hide_failed: bool,
    pub pointer_lock_active: bool,
}

/// 尚未到帧边界的未来 epoch 光标状态，序列号独立于当前 confirmed 状态。
#[derive(Clone, Debug)]
pub(super) struct PendingEpochCursorState {
    pub(super) sequence: u64,
    pub(super) visible: bool,
    pub(super) position_norm: (u16, u16),
    pub(super) shape_id: u64,
}

/// 单个显示器或应用流的已确认呈现、confirmed 光标状态及有界未来状态缓存。
#[derive(Clone, Debug)]
pub(super) struct ViewerDisplayState {
    pub(super) scope: CursorStreamScope,
    pub(super) binding_generation: u64,
    pub(super) confirmed_epoch: u64,
    pub(super) confirmed_presentation_epoch: Option<u64>,
    pub(super) confirmed_capture_mode: CursorCaptureMode,
    pub(super) confirmed_presentation: CursorPresentation,
    pub(super) has_legacy_cursor_evidence: bool,
    pub(super) fallback_reason: Option<CursorFallbackReason>,
    pub(super) pending_transitions: VecDeque<CursorPresentationUpdate>,
    pub(super) last_presented_frame_seq: Option<u64>,
    pub(super) confirmed_state_epoch: Option<u64>,
    pub(super) confirmed_state_seq: u64,
    pub(super) confirmed_visible: Option<bool>,
    pub(super) confirmed_position_norm: Option<(u16, u16)>,
    pub(super) confirmed_shape_id: Option<u64>,
    pub(super) pending_epoch_states: BTreeMap<u64, PendingEpochCursorState>,
    pub(super) shape_cache: BTreeMap<u64, Arc<CursorBitmap>>,
}

/// 返回流Scope对应的查看方槽位与绑定代次；独立应用使用其唯一 `stream_slot`。
pub(super) fn scope_identity(scope: &CursorStreamScope) -> (u16, u64) {
    match scope {
        CursorStreamScope::Display {
            display_id,
            binding_generation,
        } => (*display_id, *binding_generation),
        CursorStreamScope::AppWindow {
            stream_slot,
            generation,
            ..
        } => (*stream_slot, *generation),
    }
}

impl ViewerDisplayState {
    /// 创建空白流状态，任何旧 epoch、序列和形状都不得跨绑定继承。
    pub(super) fn new(scope: CursorStreamScope) -> Self {
        let (_, binding_generation) = scope_identity(&scope);
        Self {
            scope,
            binding_generation,
            confirmed_epoch: 0,
            confirmed_presentation_epoch: None,
            confirmed_capture_mode: CursorCaptureMode::Excluded,
            confirmed_presentation: CursorPresentation::NativeLocal,
            has_legacy_cursor_evidence: false,
            fallback_reason: None,
            pending_transitions: VecDeque::new(),
            last_presented_frame_seq: None,
            confirmed_state_epoch: None,
            confirmed_state_seq: 0,
            confirmed_visible: None,
            confirmed_position_norm: None,
            confirmed_shape_id: None,
            pending_epoch_states: BTreeMap::new(),
            shape_cache: BTreeMap::new(),
        }
    }

    /// 同代次能力刷新只作废旧 Ownership、形状与待提升证据，保留帧水位和旧 epoch 围栏。
    ///
    /// 保留 `confirmed_epoch` 可继续拒绝能力刷新前的迟到旧 epoch；保留帧水位则允许
    /// 已呈现帧之后到达的 presentation 在同一代次内立即提升，不会等待重复帧。
    pub(super) fn invalidate_for_capability_refresh(&mut self) {
        self.confirmed_presentation_epoch = None;
        self.confirmed_capture_mode = CursorCaptureMode::Excluded;
        self.confirmed_presentation = CursorPresentation::NativeLocal;
        self.has_legacy_cursor_evidence = false;
        self.fallback_reason = None;
        self.pending_transitions.clear();
        self.confirmed_state_epoch = None;
        self.confirmed_state_seq = 0;
        self.confirmed_visible = None;
        self.confirmed_position_norm = None;
        self.confirmed_shape_id = None;
        self.pending_epoch_states.clear();
        self.shape_cache.clear();
    }
}

/// 某次 presentation 真正提升为 confirmed 状态时返回的精确迁移，不等价于消息受理结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommittedCursorPresentation {
    pub display_id: u16,
    /// 与本次 promotion 原子绑定的连接代次和流绑定代次，供锁外回调拒绝迟到 reconcile。
    pub connection_generation: u64,
    pub stream_binding_generation: u64,
    pub epoch: u64,
    pub requested_mode: CursorMode,
    pub capture_mode: CursorCaptureMode,
    pub presentation: CursorPresentation,
}

/// 从同一份已确认显示状态原子读取的呈现身份，避免回调锁外混用旧缓存绑定代次。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfirmedCursorPresentationIdentity {
    pub connection_generation: u64,
    pub display_id: u16,
    pub stream_binding_generation: u64,
    pub epoch: u64,
}

/// 将位图放入有界缓存，保护 confirmed 及各未来 epoch 最新形状，避免提升时缺纹理。
pub(super) fn cache_shape(state: &mut ViewerDisplayState, shape_id: u64, shape: CursorBitmap) {
    if !state.shape_cache.contains_key(&shape_id)
        && state.shape_cache.len() >= MAX_CACHED_CURSOR_SHAPES
    {
        let evict = state
            .shape_cache
            .keys()
            .find(|&&candidate| {
                Some(candidate) != state.confirmed_shape_id
                    && !state
                        .pending_epoch_states
                        .values()
                        .any(|pending| pending.shape_id == candidate)
            })
            .copied();
        if let Some(evict) = evict {
            state.shape_cache.remove(&evict);
        }
    }
    state.shape_cache.insert(shape_id, Arc::new(shape));
}

/// 原子提交呈现及同 epoch 光标状态；没有对应未来状态时清空旧 epoch，绝不沿用到新画面。
pub(super) fn commit_presentation(
    state: &mut ViewerDisplayState,
    update: &CursorPresentationUpdate,
) {
    let previous_epoch = state.confirmed_epoch;
    let new_epoch = update.epoch;
    state.confirmed_epoch = new_epoch;
    state.confirmed_presentation_epoch = Some(new_epoch);
    state.confirmed_capture_mode = update.capture_mode;
    state.confirmed_presentation = update.effective_mode;
    state.fallback_reason = update.fallback_reason;

    // 同 epoch 的重复呈现通知只更新呈现元数据，不能清掉已经确认的光标状态。
    if new_epoch == previous_epoch {
        state
            .pending_epoch_states
            .retain(|epoch, _| *epoch > new_epoch);
        return;
    }

    if let Some(pending) = state.pending_epoch_states.remove(&new_epoch) {
        state.confirmed_state_epoch = Some(new_epoch);
        state.confirmed_state_seq = pending.sequence;
        state.confirmed_visible = Some(pending.visible);
        state.confirmed_position_norm = Some(pending.position_norm);
        state.confirmed_shape_id = Some(pending.shape_id);
    } else {
        state.confirmed_state_epoch = None;
        state.confirmed_state_seq = 0;
        state.confirmed_visible = None;
        state.confirmed_position_norm = None;
        state.confirmed_shape_id = None;
    }
    state
        .pending_epoch_states
        .retain(|epoch, _| *epoch > new_epoch);
}

/// 合并调用方观察到的帧号与协调器内部水位，并把较新的 Some 值持久化到同一 display 锁内。
pub(super) fn merge_presented_frame(state: &mut ViewerDisplayState, presented: Option<u64>) -> u64 {
    if let Some(sequence) = presented {
        state.last_presented_frame_seq = Some(
            state
                .last_presented_frame_seq
                .map_or(sequence, |current| current.max(sequence)),
        );
    }
    state.last_presented_frame_seq.unwrap_or(0)
}

/// 在当前权威帧水位下提交到期迁移中 epoch 最高者，并返回这次真实提交的精确内容。
pub(super) fn promote_eligible_transitions(
    state: &mut ViewerDisplayState,
    presented_frame_seq: u64,
    connection_generation: u64,
) -> Option<CommittedCursorPresentation> {
    state
        .pending_transitions
        .retain(|pending| pending.epoch >= state.confirmed_epoch);
    let next = state
        .pending_transitions
        .iter()
        .filter(|pending| pending.effective_from_frame_seq <= presented_frame_seq)
        .max_by_key(|pending| pending.epoch)
        .cloned();
    let update = next?;
    let transition = CommittedCursorPresentation {
        display_id: scope_identity(&update.stream).0,
        connection_generation,
        stream_binding_generation: state.binding_generation,
        epoch: update.epoch,
        requested_mode: update.requested_mode,
        capture_mode: update.capture_mode,
        presentation: update.effective_mode,
    };
    let epoch = update.epoch;
    commit_presentation(state, &update);
    state
        .pending_transitions
        .retain(|pending| pending.epoch > epoch);
    Some(transition)
}
