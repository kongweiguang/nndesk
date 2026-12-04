//! 独立远程桌面会话窗口根视图：整合超薄顶栏、DPI 校正 GPU 视频画布、0ms 硬件光标叠加、
//! USB HID 键鼠桥接、能力感知控制中心、真实 Ack 反馈、右下角遥测 HUD 与生命周期覆盖层。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyWindowHandle, App, Bounds, Context, FocusHandle, IntoElement, Pixels, Render, Subscription,
    Window, div, prelude::*, px,
};
use nndesk_application::{
    CursorShapeUpdate, MacKeyMapping, RemotePowerAction, ViewerSessionSnapshot,
    ports::media::{DecodedFrame, VirtualDisplaySpec},
};
use nndesk_domain::{AccessMode, CursorMode, SessionPhase, StreamProfile};

use crate::{
    bridge::{SessionCommandBridge, SystemControlAck},
    session::{
        capabilities::{
            BannerTone, ControlCapabilityDecision, CustomCursorGateInput, SessionFeature,
            SystemControlAckTracker, evaluate_custom_cursor_render, evaluate_feature_capability,
            resolve_local_display_spec, should_refresh_local_display_spec,
            sync_input_bridge_from_snapshot,
        },
        control_center::ControlCenterState,
        fullscreen_hud::FullscreenHudState,
        input_bridge::InputBridge,
        overlays::{render_phase_overlay, render_power_confirm_overlay, render_uac_warning_bar},
        video_canvas::{CursorOverlayStore, ScaleMode, VideoFrameStore, ViewportGeometry},
    },
    theme::ThemeTokens,
};

mod ack_tracker;
mod actions;
mod actions_controls;
mod actions_display;
pub mod capabilities;
pub mod control_center;
mod control_center_display;
pub mod control_center_quality;
mod control_center_submenus;
mod control_center_tools;
pub mod fullscreen_hud;
pub mod input_bridge;
mod overlays;
pub mod telemetry_hud;
pub mod topbar;
mod topbar_popovers;
pub mod video_canvas;

pub use control_center_quality::BitrateChoice;

/// 控制中心分辨率档位选择状态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ResolutionPreset {
    #[default]
    Auto,
    Native,
    P1080,
    P1440,
    P2160,
}

/// 独立远程桌面会话根视图，面向 `SessionCommandBridge` 解耦且不持有传输或编解码句柄。
pub struct RemoteSessionView {
    pub(crate) bridge: Arc<dyn SessionCommandBridge>,
    pub(crate) device_name: String,
    pub(crate) snapshot: ViewerSessionSnapshot,
    pub(crate) frame_store: VideoFrameStore,
    pub(crate) cursor_overlay: CursorOverlayStore,
    pub(crate) local_pointer_canvas: Option<(f32, f32)>,
    pub(crate) local_cursor_hidden: bool,
    pub(crate) window_scale_factor: f32,
    pub(crate) local_display_spec: VirtualDisplaySpec,
    pub(crate) input_bridge: InputBridge,
    pub(crate) scale_mode: ScaleMode,
    pub(crate) resolution_preset: ResolutionPreset,
    pub(crate) pending_virtual_display_preset: Option<ResolutionPreset>,
    pub(crate) adaptive_window_resolution: bool,
    pub(crate) adaptive_resize_generation: u64,
    pub(crate) last_adaptive_target: Option<(u32, u32)>,
    pub(crate) display_modes_requested_for: Option<u16>,
    pub(crate) bitrate_choice: BitrateChoice,
    pub(crate) audio_volume: f32,
    pub(crate) last_nonzero_volume: f32,
    pub(crate) always_on_top: bool,
    pub(crate) pre_mini_always_on_top: Option<bool>,
    pub(crate) mini_window_mode: bool,
    pub(crate) window_opacity: f32,
    pub(crate) game_mode_active: bool,
    pub(crate) pre_game_profile: Option<(StreamProfile, BitrateChoice)>,
    pub(crate) capture_system_combos: bool,
    pub(crate) granted_access_mode: AccessMode,
    pub(crate) local_view_only_override: bool,
    pub(crate) native_scroll: (f32, f32),
    pub(crate) canvas_bounds: Option<Bounds<Pixels>>,
    pub(crate) control_center: ControlCenterState,
    pub(crate) cc_hover_generation: u64,
    pub(crate) display_picker_open: bool,
    pub(crate) security_popover_open: bool,
    pub(crate) fullscreen_hud: FullscreenHudState,
    pub(crate) hud_visible: bool,
    pub(crate) control_ack: SystemControlAckTracker,
    pub(crate) lock_on_disconnect: bool,
    pub(crate) pending_power_confirm: Option<RemotePowerAction>,
    pub(crate) uac_secure_desktop_warning: bool,
    pub(crate) reconnect_in_flight: bool,
    pub(crate) banner_note: Option<(u64, BannerTone, String)>,
    banner_generation: u64,
    started_at: Instant,
    frozen_elapsed_secs: Option<u64>,
    last_hook_state: Option<(bool, bool)>,
    last_pointer_lock_state: Option<bool>,
    pub(crate) focus_handle: FocusHandle,
    owner_window: AnyWindowHandle,
    _focus_sub: Subscription,
    _blur_sub: Subscription,
    _appearance_sub: Subscription,
    _release_sub: Subscription,
}

impl RemoteSessionView {
    /// 创建独立远程桌面会话窗口，自动聚焦画布并注册失焦防卡键、OS 钩子回收、图集纹理回收与本地光标恢复订阅。
    pub fn new(
        device_name: impl Into<String>,
        snapshot: ViewerSessionSnapshot,
        bridge: Arc<dyn SessionCommandBridge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        window.focus(&focus_handle, cx);
        let owner_window = window.window_handle();
        let window_scale_factor = window.scale_factor();
        let local_display_spec = resolve_window_local_display_spec(bridge.as_ref(), window, cx);
        let initial_volume = bridge.audio_volume().clamp(0.0, 1.0);
        let last_nonzero_volume = if initial_volume > 0.0 {
            initial_volume
        } else {
            0.8
        };

        let focus_sub = cx.on_focus(&focus_handle, window, |view, window, cx| {
            view.restore_canvas_capture_state(window, cx);
        });

        let blur_sub = cx.on_blur(&focus_handle, window, |view, _window, cx| {
            view.local_pointer_canvas = None;
            view.sync_local_cursor_visibility();
            view.reset_os_input_hooks();
            view.release_input_guard(cx);
        });

        let appearance_sub = cx.observe_window_appearance(window, |_, _, cx| {
            cx.notify();
        });

        let release_sub = cx.on_release(move |view: &mut Self, app| {
            view.reset_os_input_hooks();
            if view.local_cursor_hidden {
                view.local_cursor_hidden = false;
                view.bridge.set_local_cursor_hidden(false);
            }
            let owner = view.owner_window;
            let mut images = view.frame_store.drain_all();
            images.extend(view.cursor_overlay.drain_all());
            if !images.is_empty() {
                app.defer(move |app| {
                    let _ = owner.update(app, |_, window, _| {
                        for image in images {
                            let _ = window.drop_image(image);
                        }
                    });
                });
            }
        });

        let granted_access_mode = snapshot.access_mode;
        let mut input_bridge = InputBridge::new();
        input_bridge.set_capturing(granted_access_mode == AccessMode::FullControl);
        input_bridge.set_remote_os(snapshot.remote_os);
        input_bridge.set_mac_key_mapping(bridge.mac_key_mapping());

        Self {
            bridge,
            device_name: device_name.into(),
            snapshot,
            frame_store: VideoFrameStore::default(),
            cursor_overlay: CursorOverlayStore::default(),
            local_pointer_canvas: None,
            local_cursor_hidden: false,
            window_scale_factor,
            local_display_spec,
            input_bridge,
            scale_mode: ScaleMode::Fit,
            resolution_preset: ResolutionPreset::Auto,
            pending_virtual_display_preset: None,
            adaptive_window_resolution: false,
            adaptive_resize_generation: 0,
            last_adaptive_target: None,
            display_modes_requested_for: None,
            bitrate_choice: BitrateChoice::Auto,
            audio_volume: initial_volume,
            last_nonzero_volume,
            always_on_top: false,
            pre_mini_always_on_top: None,
            mini_window_mode: false,
            window_opacity: 1.0,
            game_mode_active: false,
            pre_game_profile: None,
            capture_system_combos: true,
            granted_access_mode,
            local_view_only_override: false,
            native_scroll: (0.0, 0.0),
            canvas_bounds: None,
            control_center: ControlCenterState::default(),
            cc_hover_generation: 0,
            display_picker_open: false,
            security_popover_open: false,
            fullscreen_hud: FullscreenHudState::default(),
            hud_visible: true,
            control_ack: SystemControlAckTracker::default(),
            lock_on_disconnect: false,
            pending_power_confirm: None,
            uac_secure_desktop_warning: false,
            reconnect_in_flight: false,
            banner_note: None,
            banner_generation: 0,
            started_at: Instant::now(),
            frozen_elapsed_secs: None,
            last_hook_state: None,
            last_pointer_lock_state: None,
            focus_handle,
            owner_window,
            _focus_sub: focus_sub,
            _blur_sub: blur_sub,
            _appearance_sub: appearance_sub,
            _release_sub: release_sub,
        }
    }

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
    ///
    /// 当队列为空且无超时项时立即返回且不产生任何状态变更或 `cx.notify()` 副作用。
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

    /// 接收应用层推送的最新只读会话快照；当会话代次递增或脱离推流阶段时先执行防卡键释放再切换状态，
    /// 并同步刷新来自桥接的 `MacKeyMapping`，确保设置页修改跨平台按键映射后免重连热生效。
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
        cx.notify();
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
            || self.pending_power_confirm.is_some()
    }

    /// 判断画布当前是否处于可激活系统键盘钩子与游戏相对锁鼠的活跃聚焦控制态。
    pub(crate) fn is_canvas_input_active(&self, window: &Window) -> bool {
        self.can_control_remote()
            && !self.has_blocking_overlay()
            && self.focus_handle.is_focused(window)
    }

    /// 将当前画布活跃状态同步到底层 OS 键盘钩子与游戏相对锁鼠桥接，仅在状态变化时下发避免抖动。
    pub(crate) fn sync_os_input_hooks(&mut self, window: &Window) {
        let canvas_active = self.is_canvas_input_active(window);
        let hook_state = (canvas_active, self.capture_system_combos);
        if self.last_hook_state != Some(hook_state) {
            self.last_hook_state = Some(hook_state);
            self.bridge
                .set_keyboard_hook_state(canvas_active, self.capture_system_combos);
        }
        let pointer_lock =
            canvas_active && self.snapshot.profile.cursor_mode == CursorMode::GameRelativeLocked;
        if self.last_pointer_lock_state != Some(pointer_lock) {
            self.last_pointer_lock_state = Some(pointer_lock);
            self.bridge.set_pointer_lock_active(pointer_lock);
        }
    }

    /// 强制解除底层 OS 系统键盘钩子与指针锁定（失焦、断线或视图销毁时调用，彻底防止钩子泄漏）。
    pub(crate) fn reset_os_input_hooks(&mut self) {
        let off_hook = (false, self.capture_system_combos);
        if self.last_hook_state != Some(off_hook) {
            self.last_hook_state = Some(off_hook);
            self.bridge
                .set_keyboard_hook_state(false, self.capture_system_combos);
        }
        if self.last_pointer_lock_state != Some(false) {
            self.last_pointer_lock_state = Some(false);
            self.bridge.set_pointer_lock_active(false);
        }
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

    /// 同步本地系统光标显隐状态：启用自定义光标叠加时隐藏冗余系统光标，移出画布或弹窗时立即恢复。
    pub(crate) fn sync_local_cursor_visibility(&mut self) {
        let should_hide = self.should_render_custom_cursor();
        if should_hide != self.local_cursor_hidden {
            self.local_cursor_hidden = should_hide;
            self.bridge.set_local_cursor_hidden(should_hide);
        }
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

    /// 将当前会话已运行时长格式化为 `HH:MM:SS` 等宽计时字符串（进入终态后冻结计时避免误导）。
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

    /// 展示短时自动消失的底部轻状态反馈（默认成功态），不挤动远端画布布局。
    pub(crate) fn show_banner_note(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.show_banner_with_tone(BannerTone::Success, message, cx);
    }

    /// 展示短时自动消失的错误/拒绝告警 Toast。
    pub(crate) fn show_error_banner(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.show_banner_with_tone(BannerTone::Error, message, cx);
    }

    /// 展示携带明确语义色级别（信息 / 成功 / 错误）的底部轻提示条。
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

    /// 执行失焦/切换/断线防卡键守卫：清空本地追踪键并在可控制态仅发送一次 `ReleaseAllModifiers`。
    pub(crate) fn release_input_guard(&mut self, cx: &mut Context<Self>) {
        let can_send = self.can_control_remote();
        let events = self.input_bridge.on_focus_lost(self.snapshot.access_mode);
        if can_send {
            for event in events {
                let _ = self.bridge.send_reliable_input(event);
            }
        }
        cx.notify();
    }

    /// 启动携带代次守卫的 `2500ms` 全屏顶部悬浮栏自动淡出定时器。
    pub(crate) fn schedule_fullscreen_auto_hide(&self, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(fullscreen_hud::FULLSCREEN_INITIAL_REVEAL_DURATION)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.fullscreen_hud.on_initial_reveal_timeout(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 与操作系统原生窗口全屏态保持单一真值同步，防止外部进入/退出全屏导致顶栏与 HUD 错位。
    fn sync_window_fullscreen(&mut self, window_fullscreen: bool, cx: &mut Context<Self>) {
        if let Some(generation) = self
            .fullscreen_hud
            .sync_with_window_fullscreen(window_fullscreen)
            && window_fullscreen
        {
            self.schedule_fullscreen_auto_hide(generation, cx);
        }
    }
}

/// 综合桥接注入与当前窗口显示器属性解析真实本机屏幕规格（替代历史硬编码 `2560×1440@144Hz`）。
fn resolve_window_local_display_spec(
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
            if secs > 0.0 {
                Some((1.0 / secs).round() as u16)
            } else {
                None
            }
        });
    resolve_local_display_spec(
        bridge.local_display_spec(),
        logical_size,
        window.scale_factor(),
        refresh_hz,
    )
}

impl Render for RemoteSessionView {
    /// 绘制前回收退休视频/光标纹理、同步 DPI 与 OS 输入钩子、消费待处理 Ack，再组合整窗界面。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame_store.flush_retired(window);
        self.cursor_overlay.flush_retired(window);
        let current_scale_factor = window.scale_factor();
        if should_refresh_local_display_spec(self.window_scale_factor, current_scale_factor) {
            // 不在此处提前覆写 `self.window_scale_factor`，留待 `video_canvas` prepaint
            // 检测到 `scale_changed` 后统一经 `update_canvas_bounds()` 更新并触发自适应分辨率防抖。
            self.local_display_spec =
                resolve_window_local_display_spec(self.bridge.as_ref(), window, cx);
            if let Some(bounds) = self.canvas_bounds {
                let res = self.effective_resolution();
                self.native_scroll = ViewportGeometry::clamp_native_scroll_with_scale(
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height),
                    res.0,
                    res.1,
                    current_scale_factor,
                    self.native_scroll,
                );
            }
        }
        self.drain_and_apply_system_control_acks(cx);
        self.sync_window_fullscreen(window.is_fullscreen(), cx);
        self.sync_local_cursor_visibility();
        self.sync_os_input_hooks(window);

        let theme = ThemeTokens::current(window, cx);
        let fullscreen = self.fullscreen_hud.is_active();
        let elapsed_text = self.formatted_elapsed();
        let phase_overlay = render_phase_overlay(self, theme, cx);
        let reconnecting_attempt = match self.snapshot.phase {
            SessionPhase::Reconnecting { attempt } => Some(attempt),
            _ => None,
        };
        let has_top_status_bars = self.uac_secure_desktop_warning || reconnecting_attempt.is_some();

        div()
            .id("nndesk-session-window")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.hero_canvas_bg)
            .text_color(theme.foreground)
            .on_key_down(
                cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.as_str();
                    if key == "escape" {
                        if view.pending_power_confirm.is_some() {
                            view.pending_power_confirm = None;
                            view.restore_canvas_capture_state(window, cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        } else if view.control_center.open {
                            view.close_control_center_with_focus(window, cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        } else if view.display_picker_open || view.security_popover_open {
                            view.display_picker_open = false;
                            view.security_popover_open = false;
                            view.restore_canvas_capture_state(window, cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        } else if matches!(
                            view.snapshot.phase,
                            SessionPhase::ResolvingPeer
                                | SessionPhase::ConnectingTransport
                                | SessionPhase::Authenticating
                                | SessionPhase::NegotiatingStream
                        ) {
                            view.disconnect_session("用户按 Esc 取消连接", cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        }
                    } else if (key == "enter" || key == "return")
                        && (view.snapshot.phase == SessionPhase::Failed
                            || (view.snapshot.phase == SessionPhase::Closed
                                && view.snapshot.last_error.is_some()))
                    {
                        view.trigger_reconnect_from_overlay(cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }),
            )
            .when(!fullscreen, |win| {
                win.child(topbar::render(self, theme, window, cx))
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(video_canvas::render(self, current_scale_factor, theme, cx))
                    .when(self.hud_visible, |vp| {
                        vp.child(telemetry_hud::render(
                            elapsed_text,
                            &self.snapshot.telemetry,
                            theme,
                        ))
                    })
                    .when(has_top_status_bars, |vp| {
                        vp.child(
                            div()
                                .absolute()
                                .top(if fullscreen { px(48.0) } else { px(10.0) })
                                .left_0()
                                .right_0()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(6.0))
                                .when(self.uac_secure_desktop_warning, |stack| {
                                    stack.child(render_uac_warning_bar(theme))
                                })
                                .when_some(reconnecting_attempt, |stack, attempt| {
                                    stack.child(overlays::render_reconnecting_bar(
                                        attempt, theme, cx,
                                    ))
                                }),
                        )
                    })
                    .when_some(phase_overlay, |vp, overlay| vp.child(overlay)),
            )
            .when(fullscreen, |win| {
                win.child(fullscreen_hud::render(self, theme, cx))
            })
            .when(self.control_center.open, |win| {
                win.child(control_center::render(self, theme, window, cx))
            })
            .when_some(self.pending_power_confirm, |win, action| {
                win.child(render_power_confirm_overlay(self, action, theme, cx))
            })
            .when_some(self.banner_note.clone(), |win, (_, tone, text)| {
                let (icon, bg, fg, border) = match tone {
                    BannerTone::Success => (
                        gpui_kit::assets::IconName::CircleCheck,
                        theme.success_pill_bg,
                        theme.primary_foreground,
                        theme.success_pill_border,
                    ),
                    BannerTone::Error => (
                        gpui_kit::assets::IconName::CircleAlert,
                        theme.danger,
                        theme.foreground_on(theme.danger),
                        theme.danger,
                    ),
                    BannerTone::Info => (
                        gpui_kit::assets::IconName::Info,
                        theme.popup_surface,
                        theme.foreground,
                        theme.border_strong,
                    ),
                };
                win.child(
                    div()
                        .absolute()
                        .bottom(px(16.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(crate::theme::ui_surface::toast_pill(
                            theme, icon, bg, fg, border, text,
                        )),
                )
            })
    }
}
