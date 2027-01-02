//! 远程桌面会话视图初始化与回执锁封装（自 `session/mod.rs` 拆离）。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use gpui_kit::{
    Context, Window,
    base::ValueMapping,
    component::{
        input::{InputEvent, InputState},
        slider::{SliderEvent, SliderState},
    },
};
use nndesk_proto::{AccessMode, CursorMode};
use nndesk_session_core::{IdrReason, ViewerSessionSnapshot};

use crate::{
    bridge::{SessionCommandBridge, ViewerCursorSnapshot},
    session::{
        capabilities::SystemControlAckTracker,
        control_center::ControlCenterState,
        control_center_quality::resolve_bitrate_slider_event,
        fullscreen_hud::FullscreenHudState,
        input_bridge::InputBridge,
        lifecycle::resolve_window_local_display_spec,
        video_canvas::{CursorOverlayStore, VideoFrameStore},
    },
};

use super::*;

impl RemoteSessionView {
    /// 拷贝当前会话级安全状态快照，供绘制与弹层逻辑读取，避免持有互斥锁跨 UI 回调。
    pub(crate) fn control_ack_snapshot(&self) -> SystemControlAckTracker {
        self.control_ack
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 在互斥保护下修改共享确认状态机，确保多显示器窗口对同一安全操作只能提交一次。
    pub(crate) fn with_control_ack<R>(
        &self,
        f: impl FnOnce(&mut SystemControlAckTracker) -> R,
    ) -> R {
        let mut guard = self.control_ack.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut guard)
    }

    /// 创建会话时只在视图保留已确认槽位，在途挂载随控制回执统一初始化和回收。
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
        let control_ack = bridge
            .shared_control_ack_tracker()
            .unwrap_or_else(|| Arc::new(Mutex::new(SystemControlAckTracker::default())));
        let initial_volume = bridge.audio_volume().clamp(0.0, 1.0);
        let last_nonzero_volume = if initial_volume > 0.0 {
            initial_volume
        } else {
            0.8
        };
        let force_relay_enabled = bridge.is_force_relay_enabled() || snapshot.force_relay;
        let selected_output_device = bridge.selected_audio_output_device();
        let selected_input_device = bridge.selected_audio_input_device();
        let initial_hud_visible = bridge.initial_show_telemetry_hud();
        let initial_scale_mode = bridge.initial_scale_mode();
        let initial_auto_lock_fullscreen = bridge.initial_auto_lock_input_in_fullscreen();
        let preferred_desktop_cursor_mode = match snapshot.profile.cursor_mode {
            CursorMode::GameRelativeLocked => CursorMode::Smart,
            other => other,
        };

        let initial_bitrate_choice = BitrateChoice::from_stream_profile(&snapshot.profile);
        let initial_custom_bitrate_enabled =
            matches!(initial_bitrate_choice, BitrateChoice::Custom(_));
        let initial_custom_bitrate_mbps = initial_bitrate_choice.display_mbps();
        let custom_bitrate_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(500.0)
                .step(1.0)
                .mapping(ValueMapping::Linear)
                .default_value(initial_custom_bitrate_mbps as f32)
        });
        let volume_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .mapping(ValueMapping::Linear)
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
                    let _ = view.select_bitrate_choice(choice, cx);
                } else {
                    cx.notify();
                }
            },
        );
        let vol_sub = cx.subscribe(
            &volume_slider,
            |view, _, event: &SliderEvent, cx| match event {
                SliderEvent::Change(val) => {
                    let volume = (val.start() / 100.0).clamp(0.0, 1.0);
                    view.set_audio_volume(volume, cx);
                }
                SliderEvent::Release(val) => {
                    let volume = (val.start() / 100.0).clamp(0.0, 1.0);
                    view.commit_audio_volume(volume, cx);
                }
            },
        );

        let last_locale = crate::i18n::current_locale();
        let pf_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("session.port_forward.name_placeholder"))
        });
        let pf_local_port_input = cx.new(|cx| InputState::new(window, cx).placeholder("15432"));
        let pf_remote_host_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("127.0.0.1")
                .default_value("127.0.0.1")
        });
        let pf_remote_port_input = cx.new(|cx| InputState::new(window, cx).placeholder("5432"));
        let failed_auth_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("session.overlays.failed_auth_placeholder"))
                .masked(true)
        });
        let mut subs = vec![br_sub, vol_sub];
        for pf_input in [
            &pf_name_input,
            &pf_local_port_input,
            &pf_remote_host_input,
            &pf_remote_port_input,
        ] {
            subs.push(cx.subscribe_in(
                pf_input,
                window,
                |view, input, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. })
                        && view.port_forward_modal_open
                        && !crate::is_ime_composing(input, window, cx)
                    {
                        view.submit_session_port_forward(window, cx);
                    }
                },
            ));
        }

        let focus_sub = cx.on_focus(&focus_handle, window, |view, window, cx| {
            view.restore_canvas_capture_state(window, cx);
        });
        let blur_sub = cx.on_blur(&focus_handle, window, |view, _window, cx| {
            view.local_pointer_canvas = None;
            view.sync_local_cursor_visibility();
            view.reset_os_input_hooks();
            view.release_input_guard(cx);
        });
        // 监听 OS 级窗口失活/激活（如本机截图冻结覆盖层弹出、切窗、系统弹窗、最小化切回前台）：
        // - 失活瞬间立刻恢复本机系统光标、解除低级键盘钩子与指针锁，并释放远端已按下键与修饰键；
        // - 切回前台时即使 GPUI 在后台失活期间清空了焦点，也立刻恢复画布焦点与键鼠钩子，
        //   并在真实 `false -> true` 前台恢复边沿非阻塞补发一次 `ManualRefresh` IDR，确保画面瞬间鲜活。
        let mut was_window_active = window.is_window_active();
        let activation_sub = cx.observe_window_activation(window, move |view, window, cx| {
            let is_active = window.is_window_active();
            // 同步真实 OS 窗口激活态，供光标裁决使用（与 FullControl 门控的钩子状态解耦）。
            view.window_active = is_active;
            if !is_active {
                // 窗口真正失活后临时释放逃生已完成，下次 Alt+Tab 切回 nnDesk 应恢复正常捕获。
                view.input_temporarily_released = false;
                if view.fullscreen_hud.is_active() {
                    view.close_control_center(cx);
                    view.fullscreen_hud.reset_interaction();
                }
                view.local_pointer_canvas = None;
                view.sync_local_cursor_visibility();
                view.reset_os_input_hooks();
                view.release_input_guard(cx);
            } else {
                if !view.has_blocking_overlay()
                    && (view.focus_handle.is_focused(window) || window.focused(cx).is_none())
                {
                    view.restore_canvas_capture_state(window, cx);
                }
                if !was_window_active && view.is_streaming() {
                    let _ = view.bridge.request_idr(IdrReason::ManualRefresh);
                }
            }
            was_window_active = is_active;
        });
        let appearance_sub = cx.observe_window_appearance(window, |_, _, cx| cx.notify());
        let release_sub = cx.on_release(move |view: &mut Self, app| {
            view.reset_os_input_hooks();
            if view.local_cursor_hidden_claimed || view.local_cursor_restore_pending {
                view.local_cursor_hidden_claimed = false;
                view.local_cursor_restore_pending = false;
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
        let path_feedback = path_feedback::PathFeedbackState::from_telemetry(&snapshot.telemetry);
        let mut input_bridge = InputBridge::new();
        input_bridge.set_capturing(granted_access_mode == AccessMode::FullControl);
        input_bridge.set_remote_os(snapshot.remote_os);
        input_bridge.set_mac_key_mapping(bridge.mac_key_mapping());
        let mut baseline_display_resolutions = HashMap::new();
        let _ = sync_baseline_display_resolutions(
            &mut baseline_display_resolutions,
            &snapshot.displays,
            false,
        );

        let mut view = Self {
            bridge,
            device_name: device_name.into(),
            snapshot,
            frame_store: VideoFrameStore::default(),
            cursor_overlay: CursorOverlayStore::default(),
            local_pointer_canvas: None,
            local_cursor_hidden_claimed: false,
            local_cursor_restore_pending: false,
            cursor_snapshot: ViewerCursorSnapshot::default(),
            cursor_overlay_shape_key: 0,
            native_hide_failed: false,
            last_cursor_decision: nndesk_session_core::CursorRenderDecision {
                presentation: nndesk_proto::CursorPresentation::NativeLocal,
                hide_native: false,
                overlay: None,
            },
            window_active: window.is_window_active(),
            window_scale_factor,
            local_display_spec,
            input_bridge,
            scale_mode: initial_scale_mode,
            resolution_preset: ResolutionPreset::Auto,
            pending_virtual_display_preset: None,
            adaptive_window_resolution: false,
            adaptive_resize_generation: 0,
            last_adaptive_target: None,
            baseline_display_resolutions,
            refresh_baseline_on_next_snapshot: false,
            display_resolution_modes: HashMap::new(),
            pending_resolution_transition: None,
            display_modes_requested_for: None,
            bitrate_choice: initial_bitrate_choice,
            custom_bitrate_enabled: initial_custom_bitrate_enabled,
            custom_bitrate_preview_mbps: initial_custom_bitrate_mbps,
            custom_bitrate_slider,
            volume_slider,
            audio_volume: initial_volume,
            last_nonzero_volume,
            selected_output_device,
            selected_input_device,
            cached_audio_output_devices: Vec::new(),
            cached_audio_input_devices: Vec::new(),
            force_relay_enabled,
            force_relay_pending: None,
            path_feedback,
            preferred_desktop_cursor_mode,
            always_on_top: false,
            pre_mini_always_on_top: None,
            mini_window_mode: false,
            window_opacity: 1.0,
            game_mode_active: false,
            pre_game_profile: None,
            capture_system_combos: true,
            window_input_lock: false,
            pre_fullscreen_window_input_lock: None,
            auto_lock_input_in_fullscreen: initial_auto_lock_fullscreen,
            input_temporarily_released: false,
            granted_access_mode,
            local_view_only_override: false,
            native_scroll: (0.0, 0.0),
            canvas_bounds: None,
            control_center: ControlCenterState::default(),
            virtual_display_slots: HashMap::new(),
            active_topbar_popover: None,
            fullscreen_hud: FullscreenHudState::default(),
            hud_visible: initial_hud_visible,
            control_ack,
            lock_on_disconnect: false,
            pending_power_confirm: None,
            port_forward_modal_open: false,
            port_forward_busy: false,
            port_forward_error: None,
            port_forward_rules: Vec::new(),
            pf_name_input,
            pf_local_port_input,
            pf_remote_host_input,
            pf_remote_port_input,
            failed_auth_input,
            failed_auth_remember: false,
            last_locale,
            uac_secure_desktop_warning: false,
            uac_warning_dismissed: false,
            uipi_elevation: InputElevationRequestTracker::default(),
            link_diag: crate::link_diagnostics_panel::LinkDiagViewState::default(),
            dismissed_file_offer_id: None,
            saving_offered_files: false,
            reconnect_in_flight: false,
            reconnect_attempt_id: 0,
            reconnect_guard_timer: None,
            waiting_frame_started_at: None,
            waiting_frame_delayed: false,
            waiting_frame_timer: None,
            waiting_refresh_timer: None,
            waiting_refresh_in_flight: false,
            banner_note: None,
            pending_quality_codec_change: None,
            last_negotiation_reasons: Vec::new(),
            banner_generation: 0,
            started_at: Instant::now(),
            frozen_elapsed_secs: None,
            last_notified_elapsed_secs: None,
            last_hook_state: None,
            last_pointer_lock_state: None,
            last_pointer_lock_mode: None,
            focus_handle,
            owner_window,
            _focus_sub: focus_sub,
            _blur_sub: blur_sub,
            _activation_sub: activation_sub,
            _appearance_sub: appearance_sub,
            _release_sub: release_sub,
            _slider_subs: subs,
        };
        // 若视图以已建链但尚未首帧的 Streaming 快照创建，立即启动 8s 延迟引导计时任务。
        view.sync_waiting_first_frame_timer(cx);
        view
    }
}
