//! 远程桌面会话窗口的帧推送、光标更新、系统控制回执消费、快照同步与轻状态 Toast 生命周期管理。
//!
//! 拆离自 `session/mod.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

mod snapshot_eq;

use std::{sync::Arc, time::Instant};

use gpui_kit::Context;
use nndesk_proto::{AccessMode, SessionPhase};
use nndesk_session_core::{
    CursorShapeUpdate, MacKeyMapping, ViewerSessionSnapshot, ports::media::DecodedFrame,
};

pub(crate) use snapshot_eq::resolve_window_local_display_spec;
pub use snapshot_eq::viewer_snapshot_visibly_equal;

use crate::session::{
    RemoteSessionView, ResolutionPreset,
    capabilities::{
        BannerTone, ControlCapabilityDecision, SessionFeature, evaluate_feature_capability,
        sync_input_bridge_from_snapshot_with_overlay,
    },
    capture_policy::{CanvasCaptureInput, clear_all_session_overlays, resolve_canvas_capture},
    control_center_quality::BitrateChoice,
    display_resolution_model::{DisplayResolutionMode, sync_baseline_display_resolutions},
    topbar_tabs::reconcile_snapshot_slots,
};

/// 从当前协商原因列表中筛出此前未展示且本次重复出现的有效原因，保持首次出现顺序。
/// 编排器会把历史原因合并进新协商，只有这里按条去重才能避免重复弹出同一降级提示。
pub fn collect_unseen_adjustment_reasons(seen: &[String], current: &[String]) -> Vec<String> {
    let mut fresh = Vec::new();
    for reason in current {
        if !reason.trim().is_empty() && !seen.contains(reason) && !fresh.contains(reason) {
            fresh.push(reason.clone());
        }
    }
    fresh
}

/// 判定一次快照切换是否需要清空上一帧画布缓存：
/// - `Reconnecting` 及其间的 `ConnectingTransport` / `Authenticating` / `NegotiatingStream`
///   重连进度阶段始终保留最后一帧，避免自动重连链路上画面闪黑；
/// - 仅在进入 `Streaming` 且属于新流（换代或从非推流阶段跨入）时清空旧代残帧，
///   由调用方先应用快照再推入新代首帧，避免清除刚到位的新鲜画面。
pub const fn should_clear_frame_store_for_snapshot(
    generation_changed: bool,
    previous_phase: SessionPhase,
    next_phase: SessionPhase,
) -> bool {
    if !matches!(next_phase, SessionPhase::Streaming) {
        return false;
    }
    generation_changed || !matches!(previous_phase, SessionPhase::Streaming)
}

impl RemoteSessionView {
    /// 以零拷贝所有权方式推送最新解码 BGRA 帧到画布缓存，并返回共享 `Arc<RenderImage>` 供按需截屏复用。
    pub fn push_decoded_frame_owned(
        &mut self,
        frame: DecodedFrame,
        cx: &mut Context<Self>,
    ) -> Option<Arc<gpui::RenderImage>> {
        match self.frame_store.push_decoded_frame_owned(frame) {
            Ok(image) => {
                // 首帧到达立即取消 8s 延迟引导定时器并重置刷新在途态，避免首帧后残留任务或遮罩。
                self.clear_waiting_frame_overlay_state();
                self.restore_capture_after_waiting_overlay_hidden();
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
        self.clear_waiting_frame_overlay_state();
        self.restore_capture_after_waiting_overlay_hidden();
        cx.notify();
    }

    /// 推送 macOS/iOS 零拷贝 `CVPixelBuffer` 表面至画布缓存并撤除等待首帧遮罩，
    /// 供 `nndesk-desktop` 在 P1 零拷贝管线中直通 `window.paint_surface`。
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub fn push_mac_pixel_buffer(
        &mut self,
        pixel_buffer: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
        width: u32,
        height: u32,
        frame_seq: u64,
        cx: &mut Context<Self>,
    ) {
        self.frame_store
            .push_mac_pixel_buffer(pixel_buffer, width, height, frame_seq);
        self.clear_waiting_frame_overlay_state();
        self.restore_capture_after_waiting_overlay_hidden();
        cx.notify();
    }

    /// 切换原生 DirectComposition 硬件视频透明镂空态：仅在激活态或分辨率发生实质变化时触发 UI 重绘，
    /// 避免稳态独立交换链翻转导致 GPUI 控件树无效重排（保持 0 Hz UI 重绘）。
    pub fn set_native_surface_active(
        &mut self,
        active: bool,
        resolution: (u32, u32),
        frame_seq: u64,
        cx: &mut Context<Self>,
    ) {
        let was_active = self.frame_store.is_native_surface_active();
        let prev_res = self.frame_store.resolution();
        self.frame_store
            .set_native_surface_active(active, resolution, frame_seq);
        if active && !was_active {
            self.clear_waiting_frame_overlay_state();
            self.restore_capture_after_waiting_overlay_hidden();
        }
        if was_active != active || (active && prev_res != resolution) {
            cx.notify();
        }
    }

    /// 首帧到达撤除等待覆盖层后立即按统一捕获策略恢复键盘捕获态，
    /// 不等待下一轮 240ms 快照轮询，避免首帧已出画但输入仍被短暂隔离。
    fn restore_capture_after_waiting_overlay_hidden(&mut self) {
        let should_capture = resolve_canvas_capture(CanvasCaptureInput::new(
            self.capture_system_combos,
            self.snapshot.phase == SessionPhase::Streaming,
            self.snapshot.access_mode == AccessMode::FullControl,
            self.has_blocking_overlay(),
        ));
        self.input_bridge.set_capturing(should_capture);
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

    /// 回执消费前区分挂载与独占屏，避免挂载误提交并行的分辨率切换。拓扑先到则用最新快照完成绑定。
    ///
    /// 设计原因与约束：
    /// - `InputElevationRequired` 经由 `uipi_elevation.consume_ack` 过滤被动 `SendInput / UIPI` 阻断探测包，
    ///   杜绝远端等待确认 UAC 期间鼠标移动 1px 误消费在途标志或误弹红色失败 Toast；
    /// - `DisplayMode` 与 `VirtualDisplay` 回执成功时提交目标模式至最新活跃屏，拒绝时立即精确回滚至切换前模式；
    /// - 收到 `displays_restored` 时重置分辨率模式至 `FollowRemote` 并标记待下一帧物理拓扑到达时刷新基线分辨率。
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

    /// 先撤销已失效的在途挂载，并在替换快照前按设备名迁移已确认槽位，避免拔屏后复用旧编号。
    ///
    /// 设计约束（GPU/CPU 节能）：
    /// - 仅在快照视觉字段（阶段、分辨率、遥测有效展示位、端口规则、设备名或整秒计时）实际发生变化时调用 `cx.notify()`，
    ///   杜绝 240ms 空闲轮询持续触发 GPUI Metal/DX12 重绘；仅在离开推流、进入终态或换代时清理全屏交互。
    pub fn apply_snapshot(&mut self, next: ViewerSessionSnapshot, cx: &mut Context<Self>) {
        let mut ui_changed = false;
        let reconnect_error = {
            let bridge_error = self.bridge.take_reconnect_error();
            let error = super::actions::apply_reconnect_bridge_feedback(
                &mut self.reconnect_in_flight,
                bridge_error,
            );
            if error.is_some() {
                self.reconnect_guard_timer = None;
                ui_changed = true;
            }
            error
        };
        let gen_changed = next.generation != self.snapshot.generation;
        let previous_phase = self.snapshot.phase;
        let next_phase = next.phase;
        let left_streaming =
            self.snapshot.phase == SessionPhase::Streaming && next.phase != SessionPhase::Streaming;
        if gen_changed
            || left_streaming
            || (next.phase.is_terminal() && !self.snapshot.phase.is_terminal())
        {
            self.with_control_ack(|ack| {
                ack.clear_virtual_display();
                ack.pending_restore_displays = None;
            });
            self.pending_virtual_display_preset = None;
            self.fullscreen_hud.reset_interaction();
            if self.fullscreen_hud.is_active() && self.control_center.open {
                self.close_control_center(cx);
            }
        }
        if should_clear_frame_store_for_snapshot(gen_changed, previous_phase, next_phase) {
            self.frame_store.clear();
            ui_changed = true;
        }
        if gen_changed || left_streaming {
            // 换代或离开推流阶段统一清空路径反馈/手动探测状态与滚轮余量，杜绝旧周期横幅、按键或余量泄漏。
            self.path_feedback.reset();
            self.input_bridge.reset_wheel_accumulator();
            self.reset_os_input_hooks();
            self.release_input_guard(cx);
            ui_changed = true;
        }
        if gen_changed {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
            self.last_notified_elapsed_secs = None;
            // 换代前必须先释放桥接侧的原生光标隐藏声明（并结清任何挂起的恢复重试），
            // 避免旧代次的隐藏声明或恢复挂起泄漏到新连接导致系统光标异常。
            if self.local_cursor_hidden_claimed || self.local_cursor_restore_pending {
                let _ = self.bridge.set_local_cursor_hidden(false);
            }
            // 新代次必须清空上一代光标叠加纹理与快照，防止重连后旧代次位图残留导致双光标。
            self.cursor_overlay.clear();
            self.cursor_snapshot = Default::default();
            self.cursor_overlay_shape_key = 0;
            self.native_hide_failed = false;
            self.local_cursor_hidden_claimed = false;
            self.local_cursor_restore_pending = false;
            // 新代次重置等待计时；画面缓存由 `should_clear_frame_store_for_snapshot` 决定是否保留（重连态保留最后一帧）。
            self.clear_waiting_frame_overlay_state();
            // 安全状态机由会话在启动接收泵前唯一重置，窗口层不再各自 reset 造成竞态。
            let restored_bitrate = BitrateChoice::from_stream_profile(&next.profile);
            self.bitrate_choice = restored_bitrate;
            self.custom_bitrate_enabled = matches!(restored_bitrate, BitrateChoice::Custom(_));
            self.custom_bitrate_preview_mbps = restored_bitrate.display_mbps();
            self.game_mode_active = false;
            self.pre_game_profile = None;
            self.resolution_preset = ResolutionPreset::Auto;
            self.adaptive_window_resolution = false;
            self.last_adaptive_target = None;
            self.baseline_display_resolutions.clear();
            self.refresh_baseline_on_next_snapshot = false;
            self.display_resolution_modes.clear();
            self.pending_resolution_transition = None;
            self.display_modes_requested_for = None;
            self.virtual_display_slots.clear();
            self.local_view_only_override = false;
            self.uac_secure_desktop_warning = false;
            self.uac_warning_dismissed = false;
            self.uipi_elevation.reset();
            self.link_diag.reset_report();
            self.dismissed_file_offer_id = None;
            self.saving_offered_files = false;
            self.last_negotiation_reasons.clear();
            clear_all_session_overlays(
                &mut self.control_center,
                &mut self.fullscreen_hud,
                &mut self.active_topbar_popover,
                &mut self.pending_power_confirm,
                &mut self.port_forward_modal_open,
                &mut self.port_forward_error,
            );
            ui_changed = true;
        } else if next.phase.is_terminal() {
            if clear_all_session_overlays(
                &mut self.control_center,
                &mut self.fullscreen_hud,
                &mut self.active_topbar_popover,
                &mut self.pending_power_confirm,
                &mut self.port_forward_modal_open,
                &mut self.port_forward_error,
            ) {
                ui_changed = true;
            }
            if self.frozen_elapsed_secs.is_none() {
                self.frozen_elapsed_secs = Some(self.started_at.elapsed().as_secs());
                ui_changed = true;
            }
        } else if self.frozen_elapsed_secs.is_some() {
            self.started_at = Instant::now();
            self.frozen_elapsed_secs = None;
            self.last_notified_elapsed_secs = None;
            ui_changed = true;
        }
        if self.granted_access_mode != next.access_mode {
            self.granted_access_mode = next.access_mode;
            ui_changed = true;
        }
        if (next.phase != self.snapshot.phase || gen_changed) && self.reconnect_in_flight {
            self.reconnect_in_flight = false;
            self.reconnect_guard_timer = None;
            ui_changed = true;
        }
        let path_banner = if next.phase == SessionPhase::Streaming && !gen_changed {
            self.path_feedback.observe(
                &next.telemetry,
                self.force_relay_enabled || next.force_relay,
                Instant::now(),
            )
        } else {
            None
        };
        let relay_error = self.bridge.take_force_relay_error();
        if relay_error.is_some()
            || self.force_relay_pending == Some(next.force_relay)
            || next.phase.is_terminal()
        {
            self.force_relay_pending = None;
        }
        if self.force_relay_pending.is_none() && self.force_relay_enabled != next.force_relay {
            self.force_relay_enabled = next.force_relay;
            ui_changed = true;
        }
        if let Some(host_name) = next.remote_host_name.as_deref()
            && !host_name.is_empty()
            && self.device_name != host_name
            && (nndesk_session_core::is_placeholder_device_name(&self.device_name)
                || self.device_name == self.snapshot.target_endpoint.short_label())
        {
            self.device_name = host_name.to_owned();
            ui_changed = true;
        }
        // 按单条原因去重仅用于被动提示防刷屏；在途编码切换的解释权交由 `resolve_quality_negotiation_feedback`
        // 独立抽取适用原因，防止重复回退说明被误吞后误判为红色编码器失败。
        let unseen_adjustment_reasons = next
            .negotiated
            .as_ref()
            .map(|neg| {
                collect_unseen_adjustment_reasons(
                    &self.last_negotiation_reasons,
                    &neg.adjustment_reasons,
                )
            })
            .unwrap_or_default();
        let prev_active_id = self.snapshot.active_display_id.unwrap_or(0);
        let mut effective_next = next;
        if self.local_view_only_override {
            effective_next.access_mode = AccessMode::ViewOnly;
        }
        if !viewer_snapshot_visibly_equal(&self.snapshot, &effective_next) {
            ui_changed = true;
        }
        let attached = {
            let mut state = self.control_ack.lock().unwrap_or_else(|p| p.into_inner());
            reconcile_snapshot_slots(
                &self.snapshot.displays,
                &effective_next.displays,
                &mut self.virtual_display_slots,
                &mut state,
            )
        };
        self.snapshot = effective_next;
        if gen_changed {
            // 新代次以首个快照重建稳定路径基线；该帧跳过横幅比较但保留后续代内跃迁检测。
            self.path_feedback.seed(&self.snapshot.telemetry);
        }
        let next_active_id = self.snapshot.active_display_id.unwrap_or(0);
        // 仅当确实存在在途分辨率切换（例如超物理上限自动回退独占虚拟屏产生新 `display_id`）时才迁移旧屏模式，
        // 避免用户普通点击顶栏切到新建扩展虚拟屏时偷走物理屏显式分辨率记录。
        if next_active_id != prev_active_id
            && self.pending_resolution_transition.is_some()
            && !self.display_resolution_modes.contains_key(&next_active_id)
            && let Some(new_disp) = self
                .snapshot
                .displays
                .iter()
                .find(|d| d.id == next_active_id)
            && new_disp.is_virtual
            && let Some(prev_mode) = self.display_resolution_modes.remove(&prev_active_id)
            && matches!(
                prev_mode,
                DisplayResolutionMode::FollowLocal | DisplayResolutionMode::Custom { .. }
            )
        {
            self.display_resolution_modes
                .insert(next_active_id, prev_mode);
            ui_changed = true;
        }
        let saw_physical = sync_baseline_display_resolutions(
            &mut self.baseline_display_resolutions,
            &self.snapshot.displays,
            self.refresh_baseline_on_next_snapshot,
        );
        if self.refresh_baseline_on_next_snapshot && saw_physical {
            self.refresh_baseline_on_next_snapshot = false;
        }
        if attached {
            self.show_banner_note(
                crate::i18n::t("session.lifecycle.virtual_display_created"),
                cx,
            );
        }
        let has_blocking_overlay = self.has_blocking_overlay();
        sync_input_bridge_from_snapshot_with_overlay(
            &mut self.input_bridge,
            self.bridge.as_ref(),
            &self.snapshot,
            self.snapshot.access_mode,
            self.capture_system_combos,
            has_blocking_overlay,
        );
        if self.port_forward_modal_open {
            let next_rules = self.bridge.port_forward_rules();
            if next_rules != self.port_forward_rules {
                self.port_forward_rules = next_rules;
                ui_changed = true;
            }
        }
        self.sync_local_cursor_visibility();
        self.sync_cursor_snapshot_from_bridge(cx);
        let current_elapsed = self
            .frozen_elapsed_secs
            .unwrap_or_else(|| self.started_at.elapsed().as_secs());
        if self.last_notified_elapsed_secs != Some(current_elapsed) {
            self.last_notified_elapsed_secs = Some(current_elapsed);
            ui_changed = true;
        }
        if self.sync_waiting_first_frame_timer(cx) {
            ui_changed = true;
        }
        let quality_feedback = if gen_changed || next_phase.is_terminal() {
            if self.pending_quality_codec_change.take().is_some() {
                ui_changed = true;
            }
            crate::session::control_center_quality::resolve_quality_negotiation_feedback(
                None,
                &unseen_adjustment_reasons,
                self.snapshot.negotiation_revision,
                self.snapshot.negotiated.as_ref(),
                self.snapshot.remote_video_capabilities,
            )
        } else {
            let feedback =
                crate::session::control_center_quality::resolve_quality_negotiation_feedback(
                    self.pending_quality_codec_change.as_ref(),
                    &unseen_adjustment_reasons,
                    self.snapshot.negotiation_revision,
                    self.snapshot.negotiated.as_ref(),
                    self.snapshot.remote_video_capabilities,
                );
            if feedback.clear_pending && self.pending_quality_codec_change.take().is_some() {
                ui_changed = true;
            }
            feedback
        };
        if let Some(all_reasons) = quality_feedback.next_seen_reasons {
            self.last_negotiation_reasons = all_reasons;
        }
        if let Some((tone, msg)) = quality_feedback.banner {
            self.show_banner_with_tone(tone, msg, cx);
        } else if ui_changed {
            cx.notify();
        }
        if let Some(error) = reconnect_error {
            // 若已存在结构化占用冲突（页面正展示琥珀色「会话已被其他设备占用」确认卡片），
            // 仅结束加载态而不叠加底部冗余红色「重新连接失败：资源冲突」toast。
            if self.bridge.last_takeover_conflict().is_none() {
                self.show_error_banner(error, cx);
            }
        } else if let Some(error) = relay_error {
            self.show_error_banner(error, cx);
        } else if let Some(note) = path_banner {
            self.show_banner_with_tone(BannerTone::Info, note, cx);
        }
    }
}
