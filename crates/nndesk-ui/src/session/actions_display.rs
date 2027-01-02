//! 远程桌面会话窗口的显示器切换、多屏分窗/合并、槽位虚拟屏一键增删、自适应窗口与缩放控制命令。
//!
//! 严格对齐 `MAX_EXTEND_VIRTUAL_DISPLAYS = 3` 与 `MAX_TOTAL_DISPLAYS = 5` 配额边界，
//! 全部远端控制动作经由 `HostPlatformCapabilities` 门控并配合 8 秒 Ack 超时守护。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{Context, Window};
use nndesk_domain::{MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_TOTAL_DISPLAYS};

pub use crate::session::topbar::find_next_available_virtual_slot;

use crate::session::{
    RemoteSessionView, ResolutionPreset,
    capabilities::{BannerTone, SessionFeature, compute_adaptive_resolution_target},
    display_resolution_model::DisplayResolutionMode,
    video_canvas::ScaleMode,
};

/// 自适应当前窗口分辨率调整的防抖等待时长（350ms），避免拖拽缩放窗口时高频刷屏切分辨率。
const ADAPTIVE_RESIZE_DEBOUNCE: Duration = Duration::from_millis(350);

impl RemoteSessionView {
    /// 统一校验显示器控制功能能力并在不支持时弹出明确中文提示，消除各命令入口重复样板代码。
    pub(super) fn require_display_feature(
        &mut self,
        feature: SessionFeature,
        fallback: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let decision = self.feature_capability(feature);
        if decision.enabled {
            return true;
        }
        let reason = decision
            .disabled_reason
            .unwrap_or_else(|| fallback.to_owned());
        self.show_error_banner(reason, cx);
        false
    }

    /// 切换至指定显示器并通知底层编排器。
    pub(crate) fn select_display(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.switch_display(display_id) {
            Ok(()) => {
                self.snapshot.active_display_id = Some(display_id);
                self.display_modes_requested_for = None;
                cx.notify();
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 按方向偏移量轮询切换远端显示器（`forward = false` 切上一屏，`true` 切下一屏）。
    fn switch_display_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let len = self.snapshot.displays.len();
        if len <= 1 {
            self.show_banner_with_tone(
                BannerTone::Info,
                crate::i18n::t("session.actions.single_display_only"),
                cx,
            );
            return;
        }
        let current = self.snapshot.active_display_id.unwrap_or(0);
        let idx = self
            .snapshot
            .displays
            .iter()
            .position(|d| d.id == current)
            .unwrap_or(0);
        let target_idx = if forward {
            (idx + 1) % len
        } else {
            (idx + len - 1) % len
        };
        let target_id = self.snapshot.displays[target_idx].id;
        self.select_display(target_id, cx);
    }

    /// 轮询切换到上一个可用远端显示器（对应 `Ctrl+Alt+←` / `Ctrl+Alt+[` / `⌃⌥←`）。
    pub(crate) fn switch_prev_display(&mut self, cx: &mut Context<Self>) {
        self.switch_display_step(false, cx);
    }

    /// 轮询切换到下一个可用远端显示器（对应 `Ctrl+Alt+→` / `Ctrl+Alt+]` / `⌃⌥→`）。
    pub(crate) fn switch_next_display(&mut self, cx: &mut Context<Self>) {
        self.switch_display_step(true, cx);
    }

    /// 将指定显示器页签拆分为共享同一底层连接的独立副屏窗口。
    pub(crate) fn detach_display_to_window(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.detach_display_window(display_id) {
            Ok(()) => self.show_banner_note(crate::i18n::t("session.actions.display_detached"), cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 将指定独立副屏窗口关闭并合并回主远控窗口页签。
    pub(crate) fn merge_display_to_main_window(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.merge_display_window(display_id) {
            Ok(()) => self.show_banner_note(crate::i18n::t("session.actions.display_merged"), cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 恢复会重置整份槽位映射，须等它结束才允许新建。重复操作时提示当前实际等待阶段。
    pub(super) fn virtual_display_busy(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(message) = self.control_ack_snapshot().virtual_display_wait_message() else {
            return false;
        };
        self.show_banner_with_tone(BannerTone::Info, message, cx);
        true
    }

    /// 仅在发送成功后登记槽位，使用本次同步调用开始时的快照排除未登记的已有屏幕。
    pub(crate) fn create_next_virtual_display(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dismiss_open_menus_with_focus(window, cx) {
            self.restore_canvas_capture_state(window, cx);
        }
        if !self.require_display_feature(
            SessionFeature::VirtualDisplay,
            crate::i18n::t("session.actions.extend_virtual_unsupported"),
            cx,
        ) {
            return;
        }
        if self.virtual_display_busy(cx) {
            return;
        }
        let displays = &self.snapshot.displays;
        let total_count = displays.len();
        if total_count >= MAX_TOTAL_DISPLAYS {
            self.show_error_banner(
                crate::i18n::tf(
                    "session.actions.display_total_limit",
                    &[("max", &MAX_TOTAL_DISPLAYS.to_string())],
                ),
                cx,
            );
            return;
        }
        let tracked_slots: Vec<u8> = self.virtual_display_slots.values().copied().collect();
        let Some(slot) =
            find_next_available_virtual_slot(displays, &tracked_slots, MAX_EXTEND_VIRTUAL_DISPLAYS)
        else {
            self.show_error_banner(
                crate::i18n::tf(
                    "session.actions.virtual_display_limit",
                    &[("max", &MAX_EXTEND_VIRTUAL_DISPLAYS.to_string())],
                ),
                cx,
            );
            return;
        };
        let spec = self.local_display_spec;
        match self.bridge.attach_virtual_display(
            slot,
            spec.width,
            spec.height,
            u32::from(spec.refresh_hz),
        ) {
            Ok(()) => {
                self.with_control_ack(|ack| {
                    ack.begin_virtual_attach_at(slot, displays, Instant::now());
                });
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::tf(
                        "session.actions.creating_virtual_display",
                        &[
                            ("slot", &(slot + 1).to_string()),
                            ("width", &spec.width.to_string()),
                            ("height", &spec.height.to_string()),
                            ("hz", &spec.refresh_hz.to_string()),
                        ],
                    ),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 拔除与挂载共用回执计时，必须等前一次操作结束再发出。
    ///
    /// 设计约束：不在此处乐观移除 `virtual_display_slots` 记录，统一由 `apply_snapshot` 中的
    /// `reconcile_virtual_display_slots` 随远端真实拓扑回收槽位，防止拔除失败或超时后槽位映射丢失引发撞槽。
    pub(crate) fn detach_single_virtual_display(
        &mut self,
        display_id: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_canvas_capture_state(window, cx);
        if self.virtual_display_busy(cx) {
            return;
        }
        match self.bridge.detach_virtual_display(display_id) {
            Ok(()) => {
                self.with_control_ack(|ack| ack.begin_virtual_display());
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::t("session.actions.destroying_virtual_display"),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 打开「显示屏」子菜单时按需请求当前活跃显示器的真实可选分辨率列表。
    pub(crate) fn request_display_modes_if_needed(&mut self) {
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        if self.display_modes_requested_for == Some(active_id) {
            return;
        }
        if !self
            .feature_capability(SessionFeature::DisplayModeSwitch)
            .enabled
        {
            return;
        }
        if self.bridge.request_display_modes(active_id).is_ok() {
            self.display_modes_requested_for = Some(active_id);
        }
    }

    /// 启用「自适应当前窗口」分辨率模式并立即按当前画布物理尺寸向远端下发一次分辨率调整。
    pub(crate) fn enable_adaptive_window_resolution(&mut self, cx: &mut Context<Self>) {
        if !self.require_display_feature(
            SessionFeature::DisplayModeSwitch,
            crate::i18n::t("session.actions.display_mode_unsupported"),
            cx,
        ) {
            return;
        }
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        self.resolution_preset = ResolutionPreset::Auto;
        self.scale_mode = ScaleMode::Fit;
        self.native_scroll = (0.0, 0.0);

        if let Some(bounds) = self.canvas_bounds
            && let Some((target_w, target_h)) = compute_adaptive_resolution_target(
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                self.window_scale_factor,
                None,
            )
        {
            let fps = self.snapshot.profile.target_fps;
            if self.send_display_mode_request(active_id, target_w, target_h, fps, cx) {
                self.record_pending_resolution_mode(
                    active_id,
                    DisplayResolutionMode::AdaptiveWindow,
                    cx,
                );
                self.last_adaptive_target = Some((target_w, target_h));
            }
        } else {
            self.adaptive_window_resolution = true;
            self.last_adaptive_target = None;
            self.display_resolution_modes
                .insert(active_id, DisplayResolutionMode::AdaptiveWindow);
            self.show_banner_note(
                crate::i18n::t("session.actions.adaptive_resolution_enabled"),
                cx,
            );
        }
    }

    /// 画布物理尺寸变化超过阈值时，以 350ms 防抖将新尺寸同步至远端显示器。
    pub(crate) fn schedule_adaptive_window_resize(
        &mut self,
        logical_w: f32,
        logical_h: f32,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        if !self.adaptive_window_resolution || !self.is_streaming() {
            return;
        }
        let Some((target_w, target_h)) = compute_adaptive_resolution_target(
            logical_w,
            logical_h,
            scale_factor,
            self.last_adaptive_target,
        ) else {
            return;
        };
        self.adaptive_resize_generation = self.adaptive_resize_generation.wrapping_add(1);
        let generation = self.adaptive_resize_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(ADAPTIVE_RESIZE_DEBOUNCE)
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.adaptive_window_resolution
                    || view.adaptive_resize_generation != generation
                    || !view.is_streaming()
                {
                    return;
                }
                view.last_adaptive_target = Some((target_w, target_h));
                let active_id = view.snapshot.active_display_id.unwrap_or(0);
                let fps = view.snapshot.profile.target_fps;
                let _ = view.send_display_mode_request(active_id, target_w, target_h, fps, cx);
            });
        })
        .detach();
    }

    /// 切换为「跟随当前显示屏」：关闭自适应窗口模式并按本机物理屏规格调整远端分辨率。
    pub(crate) fn follow_local_display_resolution(&mut self, cx: &mut Context<Self>) {
        if !self.require_display_feature(
            SessionFeature::DisplayModeSwitch,
            crate::i18n::t("session.actions.display_mode_unsupported"),
            cx,
        ) {
            return;
        }
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        let spec = self.local_display_spec;
        if self.send_display_mode_request(active_id, spec.width, spec.height, spec.refresh_hz, cx) {
            self.record_pending_resolution_mode(active_id, DisplayResolutionMode::FollowLocal, cx);
        }
    }

    /// 跟随被控端也会恢复整份拓扑，取消被替代的虚拟屏预设，保留已确认的映射直到回执到达。
    pub(crate) fn follow_remote_native_resolution(&mut self, cx: &mut Context<Self>) {
        self.send_display_restore(
            crate::i18n::t("session.actions.restoring_native_resolution"),
            cx,
        );
    }

    /// 两个还原入口都在发送前拦截重复请求，允许还原打断挂载，但不能让重复回执跨越下次创建。
    pub(super) fn send_display_restore(&mut self, message: &'static str, cx: &mut Context<Self>) {
        if self
            .control_ack_snapshot()
            .pending_restore_displays
            .is_some()
        {
            self.virtual_display_busy(cx);
            return;
        }
        match self.bridge.restore_physical_displays() {
            Ok(()) => {
                self.pending_virtual_display_preset = None;
                self.with_control_ack(|ack| ack.begin_restore_displays());
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, message, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

}
