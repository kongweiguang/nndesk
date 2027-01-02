//! 远程会话生命周期状态查询与快照辅助（自 `session/lifecycle.rs` 拆离）。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::Context;
use nndesk_domain::{AccessMode, SessionPhase};

use crate::session::{
        RemoteSessionView,
        capabilities::resolve_effective_access_mode,
        video_canvas::ScaleMode,
    };


impl RemoteSessionView {
    pub fn is_streaming(&self) -> bool {
        self.snapshot.phase == SessionPhase::Streaming
    }

    /// 返回考虑本地观看覆盖后的实际访问模式，供所有控制类门禁共用。
    pub fn effective_access_mode(&self) -> AccessMode {
        resolve_effective_access_mode(self.snapshot.access_mode, self.local_view_only_override)
    }

    /// 返回当前是否允许向远端注入键鼠输入（仅推流中且为完全控制模式）。
    pub fn can_control_remote(&self) -> bool {
        self.snapshot.phase == SessionPhase::Streaming
            && self.effective_access_mode() == AccessMode::FullControl
    }

    /// 返回当前画布是否存在遮挡型本地菜单、确认弹窗或等待首帧覆盖层。
    pub(crate) fn has_blocking_overlay(&self) -> bool {
        self.control_center.open
            || self.active_topbar_popover.is_some()
            || self.has_modal_dialog()
            || self.is_waiting_first_frame_overlay_visible()
    }

    /// 返回当前是否打开了模态对话框（危险电源确认框或端口映射弹窗），用于严格隔离非 `Esc` 本地快捷键。
    pub(crate) fn has_modal_dialog(&self) -> bool {
        self.pending_power_confirm.is_some() || self.port_forward_modal_open
    }

    /// 本地浮栏遮住画布时交还系统光标，即使底层画布尚未收到离开事件。
    ///
    /// 已废弃：请改用 `resolve_cursor_render_decision()` 获取完整的单光标渲染决策，
    /// 该方法仅保留为旧调用方兼容，内部转发到新裁决路径。
    pub fn should_render_custom_cursor(&self) -> bool {
        self.resolve_cursor_render_decision().overlay.is_some()
    }

    /// 计算当前帧唯一的权威光标渲染决策：合并本地窗口状态与桥接轮询到的远端光标快照，
    /// 通过领域层 `resolve_viewer_cursor_decision` 输出 `CursorRenderDecision`。
    ///
    /// 设计约束：绘制叠加层与同步原生光标显隐必须共用同一份决策结果，
    /// 绝不允许两处各自推导导致「隐藏了原生光标却没画叠加」或「画了叠加却没隐藏原生」的双光标。
    pub fn resolve_cursor_render_decision(&self) -> nndesk_application::CursorRenderDecision {
        let active_display_id = self.snapshot.active_display_id.unwrap_or(0);
        let remote = self
            .bridge
            .poll_viewer_cursor_snapshot(active_display_id)
            .unwrap_or_default();
        let pointer_in_video = self
            .local_pointer_canvas
            .and_then(|(x, y)| {
                let bounds = self.canvas_bounds?;
                let resolution = self.effective_resolution();
                let geometry =
                    crate::session::video_canvas::ViewportGeometry::new_with_scale_factor(
                        f32::from(bounds.size.width),
                        f32::from(bounds.size.height),
                        resolution.0,
                        resolution.1,
                        self.scale_mode,
                        self.window_scale_factor,
                    );
                let geometry = if self.scale_mode == ScaleMode::NativeOneToOne {
                    geometry.with_native_scroll(self.native_scroll)
                } else {
                    geometry
                };
                geometry.map_to_normalized(x, y)
            })
            .is_some();
        let pointer_over_local_ui =
            self.has_blocking_overlay() || self.fullscreen_hud.is_pointer_over_bar();
        let local = crate::session::cursor_presentation::LocalCursorContext {
            is_streaming: self.is_streaming(),
            window_active: self.window_active,
            pointer_in_video,
            pointer_over_local_ui,
            view_only: self.snapshot.access_mode == AccessMode::ViewOnly,
            requested_mode: self.snapshot.profile.cursor_mode,
            native_hide_supported: self.bridge.supports_local_cursor_hiding(),
            native_hide_failed: self.native_hide_failed,
            pointer_lock_active: self.last_pointer_lock_state.unwrap_or(false),
        };
        crate::session::cursor_presentation::resolve_cursor_decision(&local, &remote)
    }

    /// 将桥接轮询到的最新光标快照同步进视图状态，并按内容变化更新叠加纹理。
    ///
    /// 在每帧渲染前与快照应用时调用，确保 `resolve_cursor_render_decision` 读到的是最新远端状态。
    /// 连接代次变化必须清空旧代次位图，防止重连后上一代光标纹理残留。
    pub fn sync_cursor_snapshot_from_bridge(&mut self, cx: &mut Context<Self>) {
        let active_display_id = self.snapshot.active_display_id.unwrap_or(0);
        let Some(snapshot) = self.bridge.poll_viewer_cursor_snapshot(active_display_id) else {
            return;
        };
        if snapshot.generation != self.cursor_snapshot.generation {
            self.cursor_overlay.clear();
            self.cursor_overlay_shape_key = 0;
        }
        // 直接比较 Arc 身份与内容，相同位图零拷贝复用既有 RenderImage。
        let shape_changed = match (&snapshot.active_shape, self.cursor_overlay.current_bitmap()) {
            (Some(new), Some(old)) => !Arc::ptr_eq(new, &old) && new.as_ref() != old.as_ref(),
            (Some(_), None) => true,
            (None, Some(_)) => true,
            (None, None) => false,
        };
        if shape_changed {
            self.cursor_overlay_shape_key = self.cursor_overlay_shape_key.wrapping_add(1);
            if let Some(shape) = &snapshot.active_shape {
                if let Err(err) = self.cursor_overlay.apply_bitmap(
                    snapshot.generation,
                    self.cursor_overlay_shape_key,
                    Arc::clone(shape),
                ) {
                    self.show_error_banner(err, cx);
                }
            } else {
                self.cursor_overlay.clear();
            }
        }
        self.cursor_snapshot = snapshot;
        self.native_hide_failed = self.bridge.native_hide_failed();
    }
}
