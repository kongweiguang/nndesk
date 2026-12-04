//! 远程桌面会话窗口的帧推送、光标更新、系统控制回执消费、快照同步与轻状态 Toast 生命周期管理。
//!
//! 拆离自 `session/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{App, Bounds, Context, Pixels, Window};
use nndesk_application::{
    CursorShapeUpdate, MacKeyMapping, ViewerSessionSnapshot,
    ports::media::{DecodedFrame, VirtualDisplaySpec},
};
use nndesk_domain::{AccessMode, SessionPhase};

use crate::{
    bridge::{SessionCommandBridge, SystemControlAck},
    session::{
        RemoteSessionView, ResolutionPreset,
        capabilities::{
            BannerTone, ControlCapabilityDecision, CustomCursorGateInput, SessionFeature,
            evaluate_custom_cursor_render, evaluate_feature_capability, resolve_local_display_spec,
            sync_input_bridge_from_snapshot,
        },
        video_canvas::ViewportGeometry,
    },
};

impl RemoteSessionView {
    /// 以零拷贝所有权方式推送最新解码 BGRA 帧到画布缓存，并返回共享 `Arc<RenderImage>` 供按需截屏复用。
    pub fn push_decoded_frame_owned(
        &mut self,
        frame: DecodedFrame,
        cx: &mut Context<Self>,
    ) -> Option<Arc<gpui_pre::RenderImage>> {
        match self.frame_store.push_decoded_frame_owned(frame) {
            Ok(image) => {
                cx.notify();
                Some(image)
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                None
            }
        }
    }

    /// 推送最新解码 BGRA 帧到画布缓存，旧帧自动排队等待下一帧 `window.drop_image(...)` 回收。
    pub fn push_decoded_frame(&mut self, frame: &DecodedFrame, cx: &mut Context<Self>) {
        if let Err(err) = self.frame_store.push_decoded_frame(frame) {
            self.show_error_banner(err, cx);
            return;
        }
        cx.notify();
    }

    /// 消费来自 Plane 0 的 `CursorShapeUpdate`（RGBA32 + 热点），更新 0ms 本地硬件光标叠加层。
    pub fn push_cursor_shape(&mut self, update: &CursorShapeUpdate, cx: &mut Context<Self>) {
        if let Err(err) = self.cursor_overlay.apply_update(update) {
            self.show_error_banner(err, cx);
            return;
        }
        self.sync_local_cursor_visibility();
        cx.notify();
    }

    /// 消费被控端返回的 `ControlMessage::SystemControlAck` 真实回执，仅以真实 Ack 更新开关状态。
    pub fn apply_system_control_ack(&mut self, ack: SystemControlAck, cx: &mut Context<Self>) {
        let outcome = self.control_ack.apply_ack(&ack);
        if outcome.virtual_display_accepted {
            if let Some(preset) = self.pending_virtual_display_preset.take() {
                self.resolution_preset = preset;
            }
        } else if matches!(
            ack.action,
            nndesk_application::SystemControlKind::VirtualDisplay
                | nndesk_application::SystemControlKind::AttachVirtualDisplay
                | nndesk_application::SystemControlKind::DetachVirtualDisplay
        ) {
            self.pending_virtual_display_preset = None;
        }
        if outcome.displays_restored {
            self.resolution_preset = ResolutionPreset::Auto;
            self.pending_virtual_display_preset = None;
            self.adaptive_window_resolution = false;
            self.last_adaptive_target = None;
        }
        self.show_banner_with_tone(outcome.tone, outcome.message, cx);
    }

    /// 批量拉取并应用桥接队列中待处理的 `SystemControlAck` 回执，并巡检 8 秒超时挂起项。
    pub fn drain_and_apply_system_control_acks(&mut self, cx: &mut Context<Self>) {
        let polled_acks = self.bridge.poll_system_control_acks();
        for ack in polled_acks {
            self.apply_system_control_ack(ack, cx);
        }
        self.expire_stale_pending_acks(cx);
    }

    /// 热更新会话的跨平台 macOS 修饰键映射配置。
    pub fn set_mac_key_mapping(&mut self, mapping: MacKeyMapping) {
        self.input_bridge.set_mac_key_mapping(mapping);
    }

    /// 返回当前会话生效的跨平台 macOS 修饰键映射配置。
    pub const fn mac_key_mapping(&self) -> MacKeyMapping {
        self.input_bridge.mac_key_mapping()
    }

    /// 按当前快照的 `remote_os` 与 `remote_capabilities` 判定指定功能是否支持。
    pub fn feature_capability(&self, feature: SessionFeature) -> ControlCapabilityDecision {
        evaluate_feature_capability(
            feature,
            self.snapshot.remote_os,
            self.snapshot.remote_capabilities.as_ref(),
        )
    }

    /// 接收应用层推送的最新只读会话快照，同步修饰键映射，并在发生 4:4:4/HDR 硬件互斥降级时主动弹 Toast 提示。
    pub fn apply_snapshot(&mut self, next: ViewerSessionSnapshot, cx: &mut Context<Self>) {
        let gen_changed = next.generation != self.snapshot.generation;
        let left_streaming =
            self.snapshot.phase == SessionPhase::Streaming && next.phase != SessionPhase::Streaming;
        if gen_changed || left_streaming {
            self.reset_os_input_hooks();
            self.release_input_guard(cx);
        }
        if gen_changed {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
            self.control_ack.reset_for_new_session();
            self.pending_virtual_display_preset = None;
            self.adaptive_window_resolution = false;
            self.last_adaptive_target = None;
            self.display_modes_requested_for = None;
            self.last_negotiation_reasons.clear();
        } else if next.phase.is_terminal() {
            if self.frozen_elapsed_secs.is_none() {
                self.frozen_elapsed_secs = Some(self.started_at.elapsed().as_secs());
            }
        } else if self.frozen_elapsed_secs.is_some() {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
        }
        self.granted_access_mode = next.access_mode;
        if next.phase != self.snapshot.phase || gen_changed {
            self.reconnect_in_flight = false;
        }
        self.force_relay_enabled = next.force_relay;
        let adjustment_toast = next
            .negotiated
            .as_ref()
            .filter(|neg| {
                !neg.adjustment_reasons.is_empty()
                    && neg.adjustment_reasons != self.last_negotiation_reasons
            })
            .map(|neg| neg.adjustment_reasons.clone());
        self.snapshot = next;
        if self.local_view_only_override {
            self.snapshot.access_mode = AccessMode::ViewOnly;
        }
        sync_input_bridge_from_snapshot(
            &mut self.input_bridge,
            self.bridge.as_ref(),
            &self.snapshot,
            self.snapshot.access_mode,
            self.capture_system_combos,
        );
        self.sync_local_cursor_visibility();
        if let Some(reasons) = adjustment_toast {
            self.last_negotiation_reasons = reasons.clone();
            self.show_banner_with_tone(BannerTone::Info, reasons.join("；"), cx);
        } else {
            cx.notify();
        }
    }

    /// 更新被控端安全桌面（UAC）权限不足提示开关，确保绝不静默黑屏。
    pub fn set_uac_secure_desktop_warning(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.uac_secure_desktop_warning != active {
            self.uac_secure_desktop_warning = active;
            cx.notify();
        }
    }

    /// 返回当前会话是否处于活跃推流阶段。
    pub fn is_streaming(&self) -> bool {
        self.snapshot.phase == SessionPhase::Streaming
    }

    /// 返回当前是否允许向远端注入键鼠输入（仅推流中且为完全控制模式）。
    pub fn can_control_remote(&self) -> bool {
        self.snapshot.phase == SessionPhase::Streaming
            && self.snapshot.access_mode == AccessMode::FullControl
    }

    /// 返回当前画布是否存在遮挡型本地菜单或确认弹窗。
    pub(crate) fn has_blocking_overlay(&self) -> bool {
        self.control_center.open
            || self.display_picker_open
            || self.security_popover_open
            || self.tab_context_menu_for.is_some()
            || self.pending_power_confirm.is_some()
    }

    /// 判断当前是否应在画布内叠加绘制 0ms 远端硬件光标并隐藏冗余本地系统光标。
    pub fn should_render_custom_cursor(&self) -> bool {
        if !self.bridge.supports_local_cursor_hiding() {
            return false;
        }
        evaluate_custom_cursor_render(CustomCursorGateInput {
            supports_local_cursor_hiding: true,
            is_streaming: self.is_streaming(),
            cursor_mode: self.snapshot.profile.cursor_mode,
            cursor_overlay_active: self.cursor_overlay.is_active(),
            has_blocking_overlay: self.has_blocking_overlay(),
            canvas_size: self
                .canvas_bounds
                .map(|b| (f32::from(b.size.width), f32::from(b.size.height))),
            pointer_canvas: self.local_pointer_canvas,
            remote_resolution: self.effective_resolution(),
            scale_mode: self.scale_mode,
            window_scale_factor: self.window_scale_factor,
            native_scroll: self.native_scroll,
        })
    }

    /// 返回当前有效远端画面分辨率：优先取已解码帧真实尺寸，否则回退到协商/遥测尺寸。
    pub fn effective_resolution(&self) -> (u32, u32) {
        let frame_res = self.frame_store.resolution();
        if frame_res.0 > 0 && frame_res.1 > 0 {
            return frame_res;
        }
        if let Some(neg) = &self.snapshot.negotiated
            && neg.width > 0
            && neg.height > 0
        {
            return (neg.width, neg.height);
        }
        if self.snapshot.telemetry.width > 0 && self.snapshot.telemetry.height > 0 {
            return (
                self.snapshot.telemetry.width,
                self.snapshot.telemetry.height,
            );
        }
        (1920, 1080)
    }

    /// 将当前会话已运行时长格式化为 `HH:MM:SS` 等宽计时字符串。
    pub fn formatted_elapsed(&self) -> String {
        let total = self
            .frozen_elapsed_secs
            .unwrap_or_else(|| self.started_at.elapsed().as_secs());
        let hours = total / 3600;
        let minutes = (total % 3600) / 60;
        let seconds = total % 60;
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    }

    /// 更新画布最新逻辑像素边界与 DPI 倍率，钳制 1:1 滚动偏移并在开启自适应窗口时防抖同步远端分辨率。
    pub(crate) fn update_canvas_bounds(
        &mut self,
        bounds: Bounds<Pixels>,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        self.canvas_bounds = Some(bounds);
        self.window_scale_factor = scale_factor;
        let logical_w = f32::from(bounds.size.width);
        let logical_h = f32::from(bounds.size.height);
        let res = self.effective_resolution();
        self.native_scroll = ViewportGeometry::clamp_native_scroll_with_scale(
            logical_w,
            logical_h,
            res.0,
            res.1,
            scale_factor,
            self.native_scroll,
        );
        self.schedule_adaptive_window_resize(logical_w, logical_h, scale_factor, cx);
        self.sync_local_cursor_visibility();
        cx.notify();
    }

    /// 展示短时自动消失的底部轻状态反馈（默认成功态）。
    pub(crate) fn show_banner_note(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.show_banner_with_tone(BannerTone::Success, message, cx);
    }

    /// 展示短时自动消失的错误/拒绝告警 Toast。
    pub(crate) fn show_error_banner(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.show_banner_with_tone(BannerTone::Error, message, cx);
    }

    /// 展示携带明确语义色级别的底部轻提示条。
    pub(crate) fn show_banner_with_tone(
        &mut self,
        tone: BannerTone,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.banner_generation = self.banner_generation.saturating_add(1);
        let generation = self.banner_generation;
        self.banner_note = Some((generation, tone, message.into()));
        let duration = if tone == BannerTone::Error {
            Duration::from_millis(3400)
        } else {
            Duration::from_millis(2400)
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |view, cx| {
                if view
                    .banner_note
                    .as_ref()
                    .is_some_and(|(g, _, _)| *g == generation)
                {
                    view.banner_note = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}

/// 综合桥接注入与当前窗口显示器属性解析真实本机屏幕规格。
pub(crate) fn resolve_window_local_display_spec(
    bridge: &dyn SessionCommandBridge,
    window: &Window,
    cx: &App,
) -> VirtualDisplaySpec {
    let display = window.display(cx);
    let logical_size = display.as_ref().map(|d| {
        let bounds = d.bounds();
        (f32::from(bounds.size.width), f32::from(bounds.size.height))
    });
    let refresh_hz = display
        .as_ref()
        .and_then(|d| d.refresh_interval())
        .and_then(|interval| {
            let secs = interval.as_secs_f64();
            (secs > 0.0).then(|| (1.0 / secs).round() as u16)
        });
    resolve_local_display_spec(
        bridge.local_display_spec(),
        logical_size,
        window.scale_factor(),
        refresh_hz,
    )
}
