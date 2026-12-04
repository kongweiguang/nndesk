//! 远程桌面会话窗口的显示器切换、多屏分窗/合并、槽位虚拟屏一键增删、自适应窗口与缩放控制命令。
//!
//! 严格对齐 `MAX_EXTEND_VIRTUAL_DISPLAYS = 3` 与 `MAX_TOTAL_DISPLAYS = 5` 配额边界，
//! 全部远端控制动作经由 `HostPlatformCapabilities` 门控并配合 8 秒 Ack 超时守护。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{Context, Window};
use nndesk_application::ports::media::VirtualDisplaySpec;
use nndesk_domain::{MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_TOTAL_DISPLAYS};

use crate::session::{
    RemoteSessionView, ResolutionPreset,
    capabilities::{BannerTone, SessionFeature, compute_adaptive_resolution_target},
    video_canvas::ScaleMode,
};

/// 自适应当前窗口分辨率调整的防抖等待时长（350ms），避免拖拽缩放窗口时高频刷屏切分辨率。
const ADAPTIVE_RESIZE_DEBOUNCE: Duration = Duration::from_millis(350);

impl RemoteSessionView {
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

    /// 轮询切换到上一个可用远端显示器（对应 `Ctrl+Alt+←` / `Ctrl+Alt+[` / `⌃⌥←`）。
    pub(crate) fn switch_prev_display(&mut self, cx: &mut Context<Self>) {
        let len = self.snapshot.displays.len();
        if len <= 1 {
            self.show_banner_with_tone(BannerTone::Info, "远端当前仅探测到单个显示器", cx);
            return;
        }
        let current = self.snapshot.active_display_id.unwrap_or(0);
        let idx = self
            .snapshot
            .displays
            .iter()
            .position(|d| d.id == current)
            .unwrap_or(0);
        let prev = self.snapshot.displays[(idx + len - 1) % len].id;
        self.select_display(prev, cx);
    }

    /// 轮询切换到下一个可用远端显示器（对应 `Ctrl+Alt+→` / `Ctrl+Alt+]` / `⌃⌥→`）。
    pub(crate) fn switch_next_display(&mut self, cx: &mut Context<Self>) {
        if self.snapshot.displays.len() <= 1 {
            self.show_banner_with_tone(BannerTone::Info, "远端当前仅探测到单个显示器", cx);
            return;
        }
        let current = self.snapshot.active_display_id.unwrap_or(0);
        let idx = self
            .snapshot
            .displays
            .iter()
            .position(|d| d.id == current)
            .unwrap_or(0);
        let next = self.snapshot.displays[(idx + 1) % self.snapshot.displays.len()].id;
        self.select_display(next, cx);
    }

    /// 将指定显示器页签拆分为共享同一底层连接的独立副屏窗口。
    pub(crate) fn detach_display_to_window(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.detach_display_window(display_id) {
            Ok(()) => self.show_banner_note("已将该屏幕拆分为独立副屏窗口", cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 将指定独立副屏窗口关闭并合并回主远控窗口页签。
    pub(crate) fn merge_display_to_main_window(&mut self, display_id: u16, cx: &mut Context<Self>) {
        match self.bridge.merge_display_window(display_id) {
            Ok(()) => self.show_banner_note("已将副屏合并回主远控窗口", cx),
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 响应顶栏 `[+]` 按钮：按配额上限（最多 3 块手动虚拟屏、总屏数最多 5 块）一键新建下一块扩展虚拟屏。
    pub(crate) fn create_next_virtual_display(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_canvas_capture_state(window, cx);
        let decision = self.feature_capability(SessionFeature::VirtualDisplay);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端不支持扩展虚拟显示器".to_owned()),
                cx,
            );
            return;
        }
        let total_count = self.snapshot.displays.len();
        if total_count >= MAX_TOTAL_DISPLAYS {
            self.show_error_banner(
                format!("远端屏幕总数已达上限（最多 {MAX_TOTAL_DISPLAYS} 块屏幕）"),
                cx,
            );
            return;
        }
        let virtual_count = self
            .snapshot
            .displays
            .iter()
            .filter(|d| d.is_virtual)
            .count();
        if virtual_count >= MAX_EXTEND_VIRTUAL_DISPLAYS {
            self.show_error_banner(
                format!("扩展虚拟屏已达上限（最多 {MAX_EXTEND_VIRTUAL_DISPLAYS} 块），可先点击页签 × 销毁空闲虚拟屏"),
                cx,
            );
            return;
        }
        let slot = virtual_count as u8;
        let spec = self.local_display_spec;
        match self.bridge.attach_virtual_display(
            slot,
            spec.width,
            spec.height,
            u32::from(spec.refresh_hz),
        ) {
            Ok(()) => {
                self.control_ack.begin_virtual_display();
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!(
                        "正在新建虚拟屏 {}（{}×{} @ {}Hz），等待被控端确认…",
                        slot + 1,
                        spec.width,
                        spec.height,
                        spec.refresh_hz
                    ),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 响应虚拟屏页签上的 `×` 按钮：单独拔除该虚拟屏而不断开其他屏幕。
    pub(crate) fn detach_single_virtual_display(
        &mut self,
        display_id: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_canvas_capture_state(window, cx);
        match self.bridge.detach_virtual_display(display_id) {
            Ok(()) => {
                self.control_ack.begin_virtual_display();
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    "正在销毁选中的虚拟显示器，等待被控端确认…",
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
        let decision = self.feature_capability(SessionFeature::DisplayModeSwitch);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端暂不支持动态切换分辨率".to_owned()),
                cx,
            );
            return;
        }
        self.adaptive_window_resolution = true;
        self.resolution_preset = ResolutionPreset::Auto;
        self.scale_mode = ScaleMode::Fit;
        self.native_scroll = (0.0, 0.0);
        self.last_adaptive_target = None;

        if let Some(bounds) = self.canvas_bounds
            && let Some((target_w, target_h)) = compute_adaptive_resolution_target(
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                self.window_scale_factor,
                None,
            )
        {
            self.last_adaptive_target = Some((target_w, target_h));
            let active_id = self.snapshot.active_display_id.unwrap_or(0);
            let fps = self.snapshot.profile.target_fps;
            self.send_display_mode_request(active_id, target_w, target_h, fps, cx);
        } else {
            self.show_banner_note("已开启自适应当前窗口分辨率", cx);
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
                view.send_display_mode_request(active_id, target_w, target_h, fps, cx);
            });
        })
        .detach();
    }

    /// 切换为「跟随当前显示屏」：关闭自适应窗口模式并按本机物理屏规格调整远端分辨率。
    pub(crate) fn follow_local_display_resolution(&mut self, cx: &mut Context<Self>) {
        let decision = self.feature_capability(SessionFeature::DisplayModeSwitch);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端暂不支持动态切换分辨率".to_owned()),
                cx,
            );
            return;
        }
        self.adaptive_window_resolution = false;
        self.last_adaptive_target = None;
        let active_id = self.snapshot.active_display_id.unwrap_or(0);
        let spec = self.local_display_spec;
        self.send_display_mode_request(active_id, spec.width, spec.height, spec.refresh_hz, cx);
    }

    /// 切换为「跟随被控端」：关闭自适应窗口模式并请求恢复被控端原始物理显示配置。
    pub(crate) fn follow_remote_native_resolution(&mut self, cx: &mut Context<Self>) {
        self.adaptive_window_resolution = false;
        self.last_adaptive_target = None;
        self.resolution_preset = ResolutionPreset::Auto;
        match self.bridge.restore_physical_displays() {
            Ok(()) => {
                self.control_ack.begin_restore_displays();
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, "正在恢复被控端原始分辨率配置…", cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换至「其他分辨率」列表中的指定物理模式。
    pub(crate) fn apply_remote_display_mode(
        &mut self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
        cx: &mut Context<Self>,
    ) {
        self.adaptive_window_resolution = false;
        self.last_adaptive_target = None;
        self.send_display_mode_request(display_id, width, height, refresh_hz, cx);
    }

    /// 下发远端显示器分辨率与刷新率切换请求，并启动 8 秒 Ack 超时守护。
    fn send_display_mode_request(
        &mut self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
        cx: &mut Context<Self>,
    ) {
        match self
            .bridge
            .set_display_mode(display_id, width, height, refresh_hz)
        {
            Ok(()) => {
                self.control_ack.begin_display_mode();
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!("正在切换远端分辨率至 {width}×{height} @ {refresh_hz}Hz…"),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 调整远端指定显示器的系统 DPI 缩放比例（`100% – 300%`）。
    pub(crate) fn apply_remote_display_scale(
        &mut self,
        display_id: u16,
        scale_percent: u16,
        cx: &mut Context<Self>,
    ) {
        let decision = self.feature_capability(SessionFeature::DisplayScaleSwitch);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端暂不支持调整缩放比例".to_owned()),
                cx,
            );
            return;
        }
        match self.bridge.set_display_scale(display_id, scale_percent) {
            Ok(()) => {
                self.control_ack.begin_display_scale();
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!("正在调整远端缩放为 {scale_percent}%…"),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 请求远端创建或激活超级屏虚拟显示器。
    pub(crate) fn request_virtual_display(
        &mut self,
        spec: VirtualDisplaySpec,
        pending_preset: Option<ResolutionPreset>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
        let decision = self.feature_capability(SessionFeature::VirtualDisplay);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端不支持虚拟超级屏".to_owned()),
                cx,
            );
            return false;
        }
        match self.bridge.request_virtual_display(spec) {
            Ok(()) => {
                self.control_ack.begin_virtual_display();
                self.pending_virtual_display_preset = pending_preset;
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    format!(
                        "正在请求超级屏 {}×{} @ {}Hz，等待被控端确认…",
                        spec.width, spec.height, spec.refresh_hz
                    ),
                    cx,
                );
                true
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                false
            }
        }
    }

    /// 请求还原远端物理显示器拓扑（退出超级屏 / 关闭虚拟屏）。
    pub(crate) fn restore_physical_displays(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_control_center_with_focus(window, cx);
        let decision = self.feature_capability(SessionFeature::VirtualDisplay);
        if !decision.enabled {
            self.show_error_banner(
                decision
                    .disabled_reason
                    .unwrap_or_else(|| "远端不支持虚拟超级屏管理".to_owned()),
                cx,
            );
            return;
        }
        match self.bridge.restore_physical_displays() {
            Ok(()) => {
                self.adaptive_window_resolution = false;
                self.last_adaptive_target = None;
                self.control_ack.begin_restore_displays();
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    "正在退出超级屏并恢复物理显示器拓扑，等待被控端确认…",
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }
}
