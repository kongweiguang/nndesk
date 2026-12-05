//! 独立远程桌面会话窗口根视图：整合 36px 超薄多屏顶栏、DPI 校正 GPU 视频画布、0ms 硬件光标叠加、
//! USB HID 键鼠桥接、1:1 对标 UU 远程的控制中心 8 大子菜单、连续滑块、右下角遥测 HUD 与生命周期覆盖层。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Instant};

use gpui_kit::{
    AnyWindowHandle, Bounds, Context, Entity, FocusHandle, Pixels, Subscription, Window,
    component::slider::{SliderEvent, SliderScale, SliderState},
    prelude::*,
};
use nndesk_application::{
    RemotePowerAction, ViewerSessionSnapshot, ports::media::VirtualDisplaySpec,
};
use nndesk_domain::{AccessMode, CursorMode, StreamProfile};

use crate::{
    bridge::SessionCommandBridge,
    session::{
        capabilities::{BannerTone, SystemControlAckTracker},
        control_center::ControlCenterState,
        control_center_quality::resolve_bitrate_slider_event,
        fullscreen_hud::FullscreenHudState,
        input_bridge::InputBridge,
        lifecycle::resolve_window_local_display_spec,
        video_canvas::{CursorOverlayStore, ScaleMode, VideoFrameStore},
    },
};

mod ack_tracker;
mod actions;
mod actions_controls;
mod actions_display;
mod actions_input;
mod actions_security;
pub mod capabilities;
pub mod control_center;
mod control_center_display;
pub mod control_center_quality;
mod control_center_security;
pub mod control_center_submenus;
mod control_center_tools;
pub mod fullscreen_hud;
pub mod input_bridge;
mod lifecycle;
mod overlays;
mod render;
pub mod telemetry_hud;
pub mod topbar;
mod topbar_popovers;
mod topbar_tabs;
pub mod video_canvas;

pub use control_center_quality::{
    BitrateChoice, SOFTWARE_CODEC_LIMIT_NOTE, guard_software_codec_profile_change,
    resolve_bitrate_slider_event as evaluate_bitrate_slider_event, resolve_chroma_hdr_transition,
};
pub use render::resolve_escape_disconnect_reason;

/// 顶栏弹出层（安全卡片、虚拟屏选择器、页签右键菜单）的 `deferred` 绘制优先级，严格高于基础画布与遥测 HUD。
pub const DEFERRED_PRIORITY_TOPBAR_POPOVER: usize = 10;
/// 控制中心一级主菜单的 `deferred` 绘制优先级。
pub const DEFERRED_PRIORITY_CC_MAIN: usize = 20;
/// 控制中心二级级联子菜单的 `deferred` 绘制优先级（叠在一级主菜单之上）。
pub const DEFERRED_PRIORITY_CC_SUBMENU: usize = 21;
/// 控制中心三级飞出面板的 `deferred` 绘制优先级（叠在二级子菜单之上）。
pub const DEFERRED_PRIORITY_CC_FLYOUT: usize = 22;
/// 危险电源操作二次确认模态遮罩的 `deferred` 绘制优先级。
pub const DEFERRED_PRIORITY_MODAL: usize = 30;
/// 窗口底部状态/置灰引导 Toast 的最高 `deferred` 绘制优先级，确保菜单展开时点击置灰项提示始终置顶可见。
pub const DEFERRED_PRIORITY_TOAST: usize = 40;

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
    pub(crate) custom_bitrate_enabled: bool,
    pub(crate) custom_bitrate_preview_mbps: u32,
    pub(crate) custom_bitrate_slider: Entity<SliderState>,
    pub(crate) volume_slider: Entity<SliderState>,
    pub(crate) audio_volume: f32,
    pub(crate) last_nonzero_volume: f32,
    pub(crate) selected_output_device: Option<String>,
    pub(crate) selected_input_device: Option<String>,
    pub(crate) force_relay_enabled: bool,
    pub(crate) preferred_desktop_cursor_mode: CursorMode,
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
    pub(crate) tab_context_menu_for: Option<u16>,
    pub(crate) fullscreen_hud: FullscreenHudState,
    pub(crate) hud_visible: bool,
    pub(crate) control_ack: SystemControlAckTracker,
    pub(crate) lock_on_disconnect: bool,
    pub(crate) pending_power_confirm: Option<RemotePowerAction>,
    pub(crate) uac_secure_desktop_warning: bool,
    pub(crate) reconnect_in_flight: bool,
    pub(crate) banner_note: Option<(u64, BannerTone, String)>,
    pub(crate) last_negotiation_reasons: Vec<String>,
    pub(crate) banner_generation: u64,
    pub(crate) started_at: Instant,
    pub(crate) frozen_elapsed_secs: Option<u64>,
    pub(crate) last_hook_state: Option<(bool, bool)>,
    pub(crate) last_pointer_lock_state: Option<bool>,
    pub(crate) focus_handle: FocusHandle,
    owner_window: AnyWindowHandle,
    _focus_sub: Subscription,
    _blur_sub: Subscription,
    _appearance_sub: Subscription,
    _release_sub: Subscription,
    _slider_subs: Vec<Subscription>,
}

impl RemoteSessionView {
    /// 创建独立远程桌面会话窗口，初始化连续码率/音量滑块订阅、失焦防卡键与纹理安全回收钩子。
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
        let force_relay_enabled = bridge.is_force_relay_enabled() || snapshot.force_relay;
        let selected_output_device = bridge.selected_audio_output_device();
        let selected_input_device = bridge.selected_audio_input_device();
        let preferred_desktop_cursor_mode = match snapshot.profile.cursor_mode {
            CursorMode::GameRelativeLocked => CursorMode::Smart,
            other => other,
        };

        let custom_bitrate_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(500.0)
                .step(1.0)
                .scale(SliderScale::Linear)
                .default_value(30.0)
        });
        let volume_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .scale(SliderScale::Linear)
                .default_value((initial_volume * 100.0).round())
        });

        let br_sub = cx.subscribe(
            &custom_bitrate_slider,
            |view, _, event: &SliderEvent, cx| {
                let (raw_mbps, is_release) = match event {
                    SliderEvent::Change(val) => (val.start(), false),
                    SliderEvent::Release(val) => (val.start(), true),
                };
                let (clamped_mbps, commit) =
                    resolve_bitrate_slider_event(view.custom_bitrate_enabled, is_release, raw_mbps);
                view.custom_bitrate_preview_mbps = clamped_mbps;
                if let Some(choice) = commit {
                    view.select_bitrate_choice(choice, cx);
                } else {
                    cx.notify();
                }
            },
        );
        let vol_sub = cx.subscribe(&volume_slider, |view, _, event: &SliderEvent, cx| {
            if let SliderEvent::Change(val) = event {
                let volume = (val.start() / 100.0).clamp(0.0, 1.0);
                view.set_audio_volume(volume, cx);
            }
        });

        let focus_sub = cx.on_focus(&focus_handle, window, |view, window, cx| {
            view.restore_canvas_capture_state(window, cx);
        });
        let blur_sub = cx.on_blur(&focus_handle, window, |view, _window, cx| {
            view.local_pointer_canvas = None;
            view.sync_local_cursor_visibility();
            view.reset_os_input_hooks();
            view.release_input_guard(cx);
        });
        let appearance_sub = cx.observe_window_appearance(window, |_, _, cx| cx.notify());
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
            custom_bitrate_enabled: false,
            custom_bitrate_preview_mbps: 30,
            custom_bitrate_slider,
            volume_slider,
            audio_volume: initial_volume,
            last_nonzero_volume,
            selected_output_device,
            selected_input_device,
            force_relay_enabled,
            preferred_desktop_cursor_mode,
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
            tab_context_menu_for: None,
            fullscreen_hud: FullscreenHudState::default(),
            hud_visible: true,
            control_ack: SystemControlAckTracker::default(),
            lock_on_disconnect: false,
            pending_power_confirm: None,
            uac_secure_desktop_warning: false,
            reconnect_in_flight: false,
            banner_note: None,
            last_negotiation_reasons: Vec::new(),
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
            _slider_subs: vec![br_sub, vol_sub],
        }
    }
}
