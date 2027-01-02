//! 宿主端光标协调器：协商采集形态、准备非破坏性更新并按回执单调提交发送状态。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nndesk_domain::{
    CursorBackendCapabilities, CursorCaptureMode, CursorFallbackReason, CursorMode,
    CursorPresentation, HostCursorResolution, resolve_host_cursor_capture,
};
use nndesk_protocol::{
    CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate, CursorStateUpdate, CursorStreamScope,
};

use crate::ports::media::CursorObservation;

/// 已准备但尚未确认入队的光标更新；其中仅携带消息和提交回执，不修改协调器游标。
#[derive(Clone, Debug)]
pub struct PreparedCursorUpdate {
    modern: Option<CursorStateUpdate>,
    legacy: Option<CursorShapeUpdate>,
    epoch: u64,
    delivery_generation: u64,
    peer_supports_cursor_presentation: bool,
    next_sequence: Option<u64>,
    shape_id: u64,
    visible: bool,
    position: (u16, u16),
    observed_shape: Option<(u64, Arc<CursorBitmap>)>,
    receipt_id: u64,
}

impl PreparedCursorUpdate {
    /// 返回准备中的现代消息，供发布前检查而不推进发送状态。
    pub fn modern(&self) -> Option<&CursorStateUpdate> {
        self.modern.as_ref()
    }

    /// 返回准备中的旧版消息，供发布前检查而不推进发送状态。
    pub fn legacy(&self) -> Option<&CursorShapeUpdate> {
        self.legacy.as_ref()
    }

    /// 取出待入队消息；回执元数据保留，发送成功后仍须调用 `commit_state_update`。
    pub fn take_messages(&mut self) -> (Option<CursorStateUpdate>, Option<CursorShapeUpdate>) {
        (self.modern.take(), self.legacy.take())
    }
}

/// 单条宿主流的光标协商与发送去重状态。
#[derive(Debug)]
pub struct HostCursorCoordinator {
    stream: CursorStreamScope,
    epoch: u64,
    state_sequence: u64,
    delivery_generation: u64,
    requested_mode: CursorMode,
    backend_caps: CursorBackendCapabilities,
    privacy_active: bool,
    view_only: bool,
    peer_supports_cursor_presentation: bool,
    effective_capture_mode: CursorCaptureMode,
    effective_presentation: CursorPresentation,
    fallback_reason: Option<CursorFallbackReason>,
    last_sent_shape_id: Option<u64>,
    last_sent_visible: Option<bool>,
    last_sent_position: Option<(u16, u16)>,
    last_observed_shape: Option<(u64, Arc<CursorBitmap>)>,
    next_receipt_id: AtomicU64,
    latest_committed_receipt_id: u64,
}

impl Clone for HostCursorCoordinator {
    /// 克隆时复制协商与发送状态，但回执计数器独立，避免两个协调器互相消耗 ID。
    fn clone(&self) -> Self {
        Self {
            stream: self.stream.clone(),
            epoch: self.epoch,
            state_sequence: self.state_sequence,
            delivery_generation: self.delivery_generation,
            requested_mode: self.requested_mode,
            backend_caps: self.backend_caps,
            privacy_active: self.privacy_active,
            view_only: self.view_only,
            peer_supports_cursor_presentation: self.peer_supports_cursor_presentation,
            effective_capture_mode: self.effective_capture_mode,
            effective_presentation: self.effective_presentation,
            fallback_reason: self.fallback_reason,
            last_sent_shape_id: self.last_sent_shape_id,
            last_sent_visible: self.last_sent_visible,
            last_sent_position: self.last_sent_position,
            last_observed_shape: self.last_observed_shape.clone(),
            next_receipt_id: AtomicU64::new(self.next_receipt_id.load(Ordering::Relaxed)),
            latest_committed_receipt_id: self.latest_committed_receipt_id,
        }
    }
}

impl HostCursorCoordinator {
    /// 为一条媒体流创建协调器，初始呈现由后端能力纯函数推导。
    pub fn new(
        stream: CursorStreamScope,
        requested_mode: CursorMode,
        backend_caps: CursorBackendCapabilities,
        view_only: bool,
    ) -> Self {
        let initial = resolve_host_cursor_capture(requested_mode, view_only, backend_caps, false);
        Self {
            stream,
            epoch: 0,
            state_sequence: 0,
            delivery_generation: 0,
            requested_mode,
            backend_caps,
            privacy_active: false,
            view_only,
            peer_supports_cursor_presentation: false,
            effective_capture_mode: initial.capture_mode,
            effective_presentation: initial.presentation,
            fallback_reason: initial.fallback_reason,
            last_sent_shape_id: None,
            last_sent_visible: None,
            last_sent_position: None,
            last_observed_shape: None,
            next_receipt_id: AtomicU64::new(1),
            latest_committed_receipt_id: 0,
        }
    }

    /// 清空“已发送”标记而不回退序列号，能力或模式变化后首帧重新全量同步。
    fn reset_delivery_history(&mut self) {
        self.delivery_generation = self.delivery_generation.wrapping_add(1);
        self.last_sent_shape_id = None;
        self.last_sent_visible = None;
        self.last_sent_position = None;
    }

    /// 设置对端现代光标协议能力；切换能力时保留单调序列但强制下一帧快照。
    pub fn set_peer_supports_cursor_presentation(&mut self, supported: bool) {
        if self.peer_supports_cursor_presentation != supported {
            self.peer_supports_cursor_presentation = supported;
            self.reset_delivery_history();
        }
    }

    /// 热更新观看权限，并在下次提交前强制重新同步光标状态。
    pub fn set_view_only(&mut self, view_only: bool) {
        if self.view_only != view_only {
            self.view_only = view_only;
            self.reset_delivery_history();
        }
    }

    /// 按当前后端能力规划采集形态，不修改已提交状态。
    pub fn plan_capture_mode(
        &self,
        requested: CursorMode,
        privacy_active: bool,
    ) -> HostCursorResolution {
        resolve_host_cursor_capture(requested, self.view_only, self.backend_caps, privacy_active)
    }
}

/// 只保留实际采集形态对应的能力，确保提交结果描述真实后端而非计划后端。
fn capabilities_for_actual(mode: CursorCaptureMode) -> CursorBackendCapabilities {
    CursorBackendCapabilities {
        supports_embedded: mode == CursorCaptureMode::Embedded,
        supports_separate_shape: mode == CursorCaptureMode::Separate,
        supports_excluded: mode == CursorCaptureMode::Excluded,
    }
}

impl HostCursorCoordinator {
    /// 提交采集器真实形态并推进 epoch；仅现代对端返回呈现迁移消息。
    pub fn commit_capture_mode(
        &mut self,
        requested: CursorMode,
        actual_capture_mode: CursorCaptureMode,
        effective_from_frame_seq: u64,
        privacy_active: bool,
    ) -> Option<CursorPresentationUpdate> {
        let resolution = resolve_host_cursor_capture(
            requested,
            self.view_only,
            capabilities_for_actual(actual_capture_mode),
            privacy_active,
        );
        let transition_changed = self.requested_mode != requested
            || self.privacy_active != privacy_active
            || self.effective_capture_mode != actual_capture_mode
            || self.effective_presentation != resolution.presentation
            || self.fallback_reason != resolution.fallback_reason;
        if transition_changed {
            self.reset_delivery_history();
        }
        self.requested_mode = requested;
        self.privacy_active = privacy_active;
        self.effective_capture_mode = actual_capture_mode;
        self.effective_presentation = resolution.presentation;
        self.fallback_reason = resolution.fallback_reason;
        self.epoch = self.epoch.wrapping_add(1);

        self.peer_supports_cursor_presentation
            .then(|| CursorPresentationUpdate {
                stream: self.stream.clone(),
                epoch: self.epoch,
                requested_mode: requested,
                capture_mode: actual_capture_mode,
                effective_mode: resolution.presentation,
                effective_from_frame_seq,
                fallback_reason: resolution.fallback_reason,
            })
    }

    /// 将旧版可见性更新编码为空隐藏消息，或将缓存位图编码为完整形状。
    fn legacy_shape(
        shape_id: u64,
        visible: bool,
        shape: Option<&CursorBitmap>,
    ) -> Option<CursorShapeUpdate> {
        if !visible {
            return Some(CursorShapeUpdate {
                shape_id,
                visible: false,
                width: 0,
                height: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba_pixels: Vec::new(),
            });
        }
        shape.map(|shape| CursorShapeUpdate {
            shape_id,
            visible: true,
            width: shape.width,
            height: shape.height,
            hotspot_x: shape.hotspot_x,
            hotspot_y: shape.hotspot_y,
            rgba_pixels: shape.rgba_pixels.clone(),
        })
    }

    /// 非破坏性准备状态更新；只有 Separate 采集具备可发布的可靠光标元数据。
    ///
    /// 重复调用会得到相同 sequence，未确认入队时不会推进任何 `last_sent_*` 或状态序列。
    pub fn prepare_state_update(
        &self,
        obs: &CursorObservation,
        force_snapshot: bool,
    ) -> Option<PreparedCursorUpdate> {
        if self.effective_capture_mode != CursorCaptureMode::Separate {
            return None;
        }
        let position = (obs.x_norm, obs.y_norm);
        let position_changed = self.last_sent_position != Some(position);
        let visibility_changed = self.last_sent_visible != Some(obs.visible);
        let shape_id_changed = self.last_sent_shape_id != Some(obs.shape_id);
        let observed_shape = obs
            .shape
            .as_ref()
            .map(|shape| (obs.shape_id, Arc::clone(shape)));
        let receipt = |modern, legacy, next_sequence| PreparedCursorUpdate {
            modern,
            legacy,
            epoch: self.epoch,
            delivery_generation: self.delivery_generation,
            peer_supports_cursor_presentation: self.peer_supports_cursor_presentation,
            next_sequence,
            shape_id: obs.shape_id,
            visible: obs.visible,
            position,
            observed_shape: observed_shape.clone(),
            receipt_id: self.next_receipt_id.fetch_add(1, Ordering::Relaxed),
        };

        if self.peer_supports_cursor_presentation {
            if !force_snapshot && !position_changed && !visibility_changed && !shape_id_changed {
                return None;
            }
            let sequence = self.state_sequence.wrapping_add(1);
            return Some(receipt(
                Some(CursorStateUpdate {
                    stream: self.stream.clone(),
                    epoch: self.epoch,
                    sequence,
                    visible: obs.visible,
                    x_norm: obs.x_norm,
                    y_norm: obs.y_norm,
                    shape_id: obs.shape_id,
                    shape: obs.shape.as_ref().map(|shape| (**shape).clone()),
                }),
                None,
                Some(sequence),
            ));
        }

        let shape_changed = obs.shape.is_some() && shape_id_changed;
        if !force_snapshot && !shape_changed && !visibility_changed {
            return None;
        }
        let shape = match (&obs.shape, &self.last_observed_shape) {
            (Some(shape), _) => Some(shape.as_ref()),
            (None, Some((shape_id, shape))) if *shape_id == obs.shape_id => Some(shape.as_ref()),
            _ => None,
        };
        let legacy = Self::legacy_shape(obs.shape_id, obs.visible, shape)?;
        Some(receipt(None, Some(legacy), None))
    }

    /// 在出站入队成功后按回执 ID 单调提交；过期 epoch/能力/代次及乱序旧回执都会被拒绝。
    pub fn commit_state_update(&mut self, receipt: &PreparedCursorUpdate) -> bool {
        if receipt.epoch != self.epoch
            || receipt.delivery_generation != self.delivery_generation
            || receipt.peer_supports_cursor_presentation != self.peer_supports_cursor_presentation
        {
            return false;
        }
        match receipt.receipt_id.cmp(&self.latest_committed_receipt_id) {
            std::cmp::Ordering::Equal => return true,
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Greater => {}
        }
        self.latest_committed_receipt_id = receipt.receipt_id;
        if let Some(sequence) = receipt.next_sequence {
            self.state_sequence = sequence;
        }
        self.last_sent_shape_id = Some(receipt.shape_id);
        self.last_sent_visible = Some(receipt.visible);
        self.last_sent_position = Some(receipt.position);
        if let Some((shape_id, shape)) = &receipt.observed_shape {
            self.last_observed_shape = Some((*shape_id, Arc::clone(shape)));
        }
        true
    }

    /// 兼容旧调用方：立即执行“准备 + 提交”；新发布器应改为成功入队后再提交回执。
    pub fn build_state_update(
        &mut self,
        obs: &CursorObservation,
        force_snapshot: bool,
    ) -> (Option<CursorStateUpdate>, Option<CursorShapeUpdate>) {
        let Some(mut prepared) = self.prepare_state_update(obs, force_snapshot) else {
            return (None, None);
        };
        let messages = prepared.take_messages();
        self.commit_state_update(&prepared);
        messages
    }
}
