//! 查看方光标协议消息摄入：呈现迁移排队/提升、状态帧同步与旧端形状降级。
//!
//! @author kongweiguang

use nndesk_domain::{CursorCaptureMode, CursorPresentation};
use nndesk_protocol::{
    CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate, CursorStateUpdate, CursorStreamScope,
};

use super::{
    viewer::ViewerCursorCoordinator,
    viewer_state::{
        CommittedCursorPresentation, MAX_PENDING_CURSOR_EPOCHS, PendingEpochCursorState,
        ViewerDisplayState, cache_shape, merge_presented_frame, promote_eligible_transitions,
    },
};

impl ViewerCursorCoordinator {
    /// 受理 presentation，并仅在当前调用真实提交迁移时返回该迁移的精确内容。
    ///
    /// 返回 `(accepted, committed_transition)`；仅排队等待未来帧时为 `(true, None)`。
    /// 调用方传 `None` 时完全依赖协调器内帧水位，消除跨 mutex 的 presented-frame lost wakeup。
    pub fn on_presentation_changed_committed(
        &mut self,
        update: CursorPresentationUpdate,
        presented_frame_seq: Option<u64>,
    ) -> (bool, Option<CommittedCursorPresentation>) {
        let connection_generation = self.connection_generation;
        let Some(state) = self.prepare_display(&update.stream) else {
            return (false, None);
        };
        let effective_presented = merge_presented_frame(state, presented_frame_seq);
        if update.epoch < state.confirmed_epoch {
            return (false, None);
        }
        let epoch = update.epoch;
        state
            .pending_transitions
            .retain(|pending| pending.epoch != epoch);
        state.pending_transitions.push_back(update);
        let committed =
            promote_eligible_transitions(state, effective_presented, connection_generation);
        (true, committed)
    }

    /// 兼容旧调用方的受理结果包装；需要区分排队与提交的调用方应使用 `.._committed`。
    pub fn on_presentation_changed(
        &mut self,
        update: CursorPresentationUpdate,
        presented_frame_seq: Option<u64>,
    ) -> bool {
        self.on_presentation_changed_committed(update, presented_frame_seq)
            .0
    }

    /// 兼容旧调用方：显式帧号仍会与内部最大值合并后走同一条无竞态路径。
    pub fn on_presentation_update(
        &mut self,
        update: CursorPresentationUpdate,
        current_presented_frame_seq: u64,
    ) -> bool {
        self.on_presentation_changed(update, Some(current_presented_frame_seq))
    }

    /// 单调推进帧水位，仅在本次帧呈现真实提升了 pending migration 时返回精确迁移。
    pub fn on_frame_presented_committed(
        &mut self,
        display_id: u16,
        presented_frame_seq: u64,
    ) -> Option<CommittedCursorPresentation> {
        let connection_generation = self.connection_generation;
        let state = self.displays.entry(display_id).or_insert_with(|| {
            ViewerDisplayState::new(CursorStreamScope::Display {
                display_id,
                binding_generation: 0,
            })
        });
        let effective_presented = merge_presented_frame(state, Some(presented_frame_seq));
        promote_eligible_transitions(state, effective_presented, connection_generation)
    }

    /// 兼容旧调用方的布尔包装；帧号即使没有迁移可提升也会照常持久化。
    pub fn on_frame_presented(&mut self, display_id: u16, presented_frame_seq: u64) -> bool {
        self.on_frame_presented_committed(display_id, presented_frame_seq)
            .is_some()
    }

    /// 当前 epoch 直接更新 confirmed 状态；未来 epoch 只进入有界待提升表，绝不覆盖当前画面。
    pub fn on_cursor_state(&mut self, update: CursorStateUpdate) -> bool {
        if update.validate().is_err() {
            return false;
        }
        let Some(state) = self.prepare_display(&update.stream) else {
            return false;
        };
        if update.epoch < state.confirmed_epoch {
            return false;
        }

        if update.epoch == state.confirmed_epoch {
            if state.confirmed_state_epoch == Some(update.epoch)
                && update.sequence <= state.confirmed_state_seq
            {
                return false;
            }
            state.confirmed_state_epoch = Some(update.epoch);
            state.confirmed_state_seq = update.sequence;
            state.confirmed_visible = Some(update.visible);
            state.confirmed_position_norm = Some((update.x_norm, update.y_norm));
            state.confirmed_shape_id = Some(update.shape_id);
            if let Some(shape) = update.shape {
                cache_shape(state, update.shape_id, shape);
            }
            return true;
        }

        if let Some(pending) = state.pending_epoch_states.get(&update.epoch)
            && update.sequence <= pending.sequence
        {
            return false;
        }
        if !state.pending_epoch_states.contains_key(&update.epoch)
            && state.pending_epoch_states.len() >= MAX_PENDING_CURSOR_EPOCHS
        {
            // 保留最接近当前 epoch 的 16 个未来状态，拒绝更远的溢出 epoch。
            let Some((&farthest_epoch, _)) = state.pending_epoch_states.iter().next_back() else {
                return false;
            };
            if update.epoch > farthest_epoch {
                return false;
            }
            state.pending_epoch_states.remove(&farthest_epoch);
        }
        state.pending_epoch_states.insert(
            update.epoch,
            PendingEpochCursorState {
                sequence: update.sequence,
                visible: update.visible,
                position_norm: (update.x_norm, update.y_norm),
                shape_id: update.shape_id,
            },
        );
        if let Some(shape) = update.shape {
            cache_shape(state, update.shape_id, shape);
        }
        true
    }

    /// 处理旧端形状消息；现代协议已协商时拒绝混入，避免双 Ownership。
    pub fn on_legacy_cursor_shape(&mut self, display_id: u16, shape: CursorShapeUpdate) -> bool {
        if self.peer_supports_cursor_presentation || shape.validate().is_err() {
            return false;
        }
        let scope = CursorStreamScope::Display {
            display_id,
            binding_generation: 0,
        };
        let legacy_capture_mode = self.legacy_capture_mode();
        let Some(state) = self.prepare_display(&scope) else {
            return false;
        };
        state.has_legacy_cursor_evidence = true;
        state.confirmed_capture_mode = legacy_capture_mode;
        state.confirmed_presentation = match state.confirmed_capture_mode {
            CursorCaptureMode::Embedded => CursorPresentation::EmbeddedVideo,
            CursorCaptureMode::Separate => CursorPresentation::LocalOverlay,
            CursorCaptureMode::Excluded => CursorPresentation::NativeLocal,
        };
        let CursorShapeUpdate {
            shape_id,
            visible,
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba_pixels,
        } = shape;
        state.confirmed_state_epoch = Some(state.confirmed_epoch);
        state.confirmed_state_seq = 0;
        state.confirmed_visible = Some(visible);
        state.confirmed_position_norm = None;
        state.confirmed_shape_id = (width > 0 && height > 0).then_some(shape_id);
        state.pending_epoch_states.clear();
        if width > 0 && height > 0 {
            cache_shape(
                state,
                shape_id,
                CursorBitmap {
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    rgba_pixels,
                },
            );
        } else {
            state.confirmed_shape_id = None;
            state.shape_cache.remove(&shape_id);
        }
        true
    }

    /// 移除指定显示器的全部迁移、位置、可见性与形状缓存。
    pub fn clear_display(&mut self, display_id: u16) {
        self.displays.remove(&display_id);
    }
}
