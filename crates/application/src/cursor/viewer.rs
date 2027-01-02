//! 查看方光标协调器核心：连接/能力生命周期、已确认状态查询与单光标渲染裁决。
//!
//! @author kongweiguang

use std::collections::BTreeMap;
use std::sync::Arc;

use nndesk_domain::{
    CursorBackendCapabilities, CursorCaptureMode, CursorFallbackReason, CursorOverlayPlacement,
    CursorPresentation, CursorRenderDecision, ViewerCursorDecisionInput,
    resolve_viewer_cursor_decision,
};
use nndesk_protocol::{CursorBitmap, CursorStreamScope};

use super::viewer_state::{
    ConfirmedCursorPresentationIdentity, ViewerDecisionContext, ViewerDisplayState, scope_identity,
};

/// 查看方跨连接、跨显示器的光标状态协调器。
#[derive(Clone, Debug, Default)]
pub struct ViewerCursorCoordinator {
    pub(super) connection_generation: u64,
    pub(super) peer_supports_cursor_presentation: bool,
    pub(super) legacy_backend_label: Option<String>,
    pub(super) displays: BTreeMap<u16, ViewerDisplayState>,
}

impl ViewerCursorCoordinator {
    /// 创建空查看方协调器，等价于 `Default`。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前连接代次，供调用方核对异步回调归属。
    pub fn connection_generation(&self) -> u64 {
        self.connection_generation
    }

    /// 重连时原子清空能力、后端标签、全部流状态、未来 epoch 与形状缓存，等待全新握手。
    pub fn reset_for_connection(&mut self, connection_generation: u64) {
        self.connection_generation = connection_generation;
        self.peer_supports_cursor_presentation = false;
        self.legacy_backend_label = None;
        self.displays.clear();
    }

    /// 同代次刷新能力时作废旧 Ownership/形状/pending 证据，但逐显示器保留已呈现帧水位。
    ///
    /// 只有 `reset_for_connection` 才清空整个 map；能力消息晚于首帧到达不得让到期迁移永久待提升。
    pub fn set_peer_capabilities(
        &mut self,
        supports_cursor_presentation: bool,
        backend_label: Option<&str>,
    ) {
        let label = backend_label.map(str::to_owned);
        if self.peer_supports_cursor_presentation != supports_cursor_presentation
            || self.legacy_backend_label != label
        {
            self.peer_supports_cursor_presentation = supports_cursor_presentation;
            self.legacy_backend_label = label;
            for state in self.displays.values_mut() {
                state.invalidate_for_capability_refresh();
            }
        }
    }

    /// 推断旧端采集形态，未知标签保守返回 `Excluded`。
    pub(super) fn legacy_capture_mode(&self) -> CursorCaptureMode {
        self.legacy_backend_label
            .as_deref()
            .and_then(CursorBackendCapabilities::legacy_capture_mode_for_backend)
            .unwrap_or(CursorCaptureMode::Excluded)
    }

    /// 校验并准备流状态；低代次或相同代次的不同 Scope 一律拒绝。
    pub(super) fn prepare_display(
        &mut self,
        scope: &CursorStreamScope,
    ) -> Option<&mut ViewerDisplayState> {
        let (display_id, generation) = scope_identity(scope);
        let replace = match self.displays.get(&display_id) {
            None => true,
            Some(state) if generation < state.binding_generation => return None,
            Some(state) if generation > state.binding_generation => true,
            Some(state) if &state.scope != scope => return None,
            Some(_) => false,
        };
        if replace {
            // 同连接内重绑不得丢失 UI 已呈现的帧水位；只有显式清理或重连才清零。
            let last_presented_frame_seq = self
                .displays
                .get(&display_id)
                .and_then(|state| state.last_presented_frame_seq);
            let mut new_state = ViewerDisplayState::new(scope.clone());
            new_state.last_presented_frame_seq = last_presented_frame_seq;
            self.displays.insert(display_id, new_state);
        }
        self.displays.get_mut(&display_id)
    }

    /// 返回已确认采集形态；尚无现代呈现提交或旧版证据时始终使用协商后的旧后端推断。
    pub fn effective_capture_mode(&self, display_id: u16) -> CursorCaptureMode {
        self.displays.get(&display_id).map_or_else(
            || self.legacy_capture_mode(),
            |state| {
                if state.confirmed_presentation_epoch.is_none() && !state.has_legacy_cursor_evidence
                {
                    self.legacy_capture_mode()
                } else {
                    state.confirmed_capture_mode
                }
            },
        )
    }

    /// 返回首个及后续现代 CursorPresentationUpdate 的实际提交 epoch，默认占位状态为 `None`。
    pub fn confirmed_presentation_epoch(&self, display_id: u16) -> Option<u64> {
        self.displays
            .get(&display_id)
            .and_then(|state| state.confirmed_presentation_epoch)
    }

    /// 同一锁内从单个 display state 原子读取已确认呈现身份；未确认或不存在时返回 `None`。
    ///
    /// 约束：调用方不得把 `confirmed_presentation_epoch()` 与独立缓存的绑定代次拼成下限，
    /// 因为新绑定提交早于协调器回调时会导致 epoch 与旧 binding_generation 错配。
    pub fn confirmed_presentation_identity(
        &self,
        display_id: u16,
    ) -> Option<ConfirmedCursorPresentationIdentity> {
        let state = self.displays.get(&display_id)?;
        let epoch = state.confirmed_presentation_epoch?;
        Some(ConfirmedCursorPresentationIdentity {
            connection_generation: self.connection_generation,
            display_id,
            stream_binding_generation: state.binding_generation,
            epoch,
        })
    }

    /// 返回已确认呈现方式，供 UI 展示真实降级状态。
    pub fn confirmed_presentation(&self, display_id: u16) -> CursorPresentation {
        self.displays
            .get(&display_id)
            .map_or(CursorPresentation::NativeLocal, |state| {
                state.confirmed_presentation
            })
    }

    /// 仅返回 confirmed epoch 的形状，未来或旧 epoch 状态不得提前渲染。
    pub fn current_shape(&self, display_id: u16) -> Option<Arc<CursorBitmap>> {
        self.displays.get(&display_id).and_then(|state| {
            if state.confirmed_state_epoch != Some(state.confirmed_epoch) {
                return None;
            }
            let shape_id = state.confirmed_shape_id?;
            state.shape_cache.get(&shape_id).cloned()
        })
    }

    /// 仅在 confirmed bitmap 真实存在时返回配对 shape_id，避免移动端缓存出现像素/ID错配。
    pub fn confirmed_shape_id(&self, display_id: u16) -> Option<u64> {
        self.displays.get(&display_id).and_then(|state| {
            if state.confirmed_state_epoch != Some(state.confirmed_epoch) {
                return None;
            }
            let shape_id = state.confirmed_shape_id?;
            state
                .shape_cache
                .contains_key(&shape_id)
                .then_some(shape_id)
        })
    }

    /// 返回 confirmed epoch 的远端可见性；未知或未确认时为 `None`。
    pub fn remote_visibility(&self, display_id: u16) -> Option<bool> {
        self.displays.get(&display_id).and_then(|state| {
            (state.confirmed_state_epoch == Some(state.confirmed_epoch))
                .then_some(state.confirmed_visible)
                .flatten()
        })
    }

    /// 返回 confirmed epoch 的远端归一化坐标。
    pub fn remote_position_norm(&self, display_id: u16) -> Option<(u16, u16)> {
        self.displays.get(&display_id).and_then(|state| {
            (state.confirmed_state_epoch == Some(state.confirmed_epoch))
                .then_some(state.confirmed_position_norm)
                .flatten()
        })
    }

    /// 返回当前呈现降级原因。
    pub fn fallback_reason(&self, display_id: u16) -> Option<CursorFallbackReason> {
        self.displays
            .get(&display_id)
            .and_then(|state| state.fallback_reason)
    }

    /// 合并本地上下文与 confirmed 远端状态；已确认 Hidden/RemoteOverlay 不被乐观 requested_mode 覆盖。
    pub fn decide(&self, display_id: u16, input: ViewerDecisionContext) -> CursorRenderDecision {
        let capture_mode = self.effective_capture_mode(display_id);
        let confirmed_presentation = self.confirmed_presentation(display_id);
        let remote_visible = self.remote_visibility(display_id);
        let remote_position = self.remote_position_norm(display_id);
        let has_active_shape = self.current_shape(display_id).is_some();
        let decision_input = ViewerCursorDecisionInput {
            is_streaming: input.is_streaming,
            window_active: input.window_active,
            pointer_in_video: input.pointer_in_video,
            pointer_over_local_ui: input.pointer_over_local_ui,
            view_only: input.view_only,
            requested_mode: input.requested_mode,
            effective_capture_mode: capture_mode,
            remote_cursor_visible: remote_visible,
            has_active_shape,
            remote_position_norm: remote_position,
            native_hide_supported: input.native_hide_supported,
            native_hide_failed: input.native_hide_failed,
            pointer_lock_active: input.pointer_lock_active,
        };
        let native = CursorRenderDecision {
            presentation: CursorPresentation::NativeLocal,
            hide_native: false,
            overlay: None,
        };
        let outside_full_control_canvas =
            !input.view_only && !input.pointer_in_video && !input.pointer_lock_active;
        if !input.is_streaming
            || !input.window_active
            || input.pointer_over_local_ui
            || outside_full_control_canvas
            || input.pointer_lock_active
            || (capture_mode == CursorCaptureMode::Separate && remote_visible == Some(false))
        {
            return resolve_viewer_cursor_decision(decision_input);
        }

        match confirmed_presentation {
            CursorPresentation::Hidden => {
                return CursorRenderDecision {
                    presentation: CursorPresentation::Hidden,
                    hide_native: if input.view_only {
                        false
                    } else {
                        input.native_hide_supported
                    },
                    overlay: None,
                };
            }
            CursorPresentation::RemoteOverlay if capture_mode == CursorCaptureMode::Separate => {
                // view-only 的观察叠加由领域层统一裁决，原生导航指针始终保留。
                if input.view_only {
                    return resolve_viewer_cursor_decision(decision_input);
                }
                if has_active_shape
                    && let Some((x_norm, y_norm)) = remote_position
                    && input.native_hide_supported
                    && !input.native_hide_failed
                {
                    return CursorRenderDecision {
                        presentation: CursorPresentation::RemoteOverlay,
                        hide_native: true,
                        overlay: Some(CursorOverlayPlacement::RemoteNormalized { x_norm, y_norm }),
                    };
                }
                return native;
            }
            _ => {}
        }
        resolve_viewer_cursor_decision(decision_input)
    }
}
