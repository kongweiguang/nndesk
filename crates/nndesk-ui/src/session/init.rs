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
use nndesk_application::{
    IdrReason, ViewerSessionSnapshot,
};
use nndesk_domain::{AccessMode, CursorMode};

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
    /// 鎷疯礉褰撳墠浼氳瘽绾у畨鍏ㄧ姸鎬佸揩鐓э紝渚涚粯鍒朵笌寮瑰眰閫昏緫璇诲彇锛岄伩鍏嶆寔鏈変簰鏂ラ攣璺?UI 鍥炶皟銆?
    pub(crate) fn control_ack_snapshot(&self) -> SystemControlAckTracker {
        self.control_ack
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 鍦ㄤ簰鏂ヤ繚鎶や笅淇敼鍏变韩纭鐘舵€佹満锛岀‘淇濆鏄剧ず鍣ㄧ獥鍙ｅ鍚屼竴瀹夊叏鎿嶄綔鍙兘鎻愪氦涓€娆°€?
    pub(crate) fn with_control_ack<R>(
        &self,
        f: impl FnOnce(&mut SystemControlAckTracker) -> R,
    ) -> R {
        let mut guard = self.control_ack.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut guard)
    }

    /// 鍒涘缓浼氳瘽鏃跺彧鍦ㄨ鍥句繚鐣欏凡纭妲戒綅锛屽湪閫旀寕杞介殢鎺у埗鍥炴墽缁熶竴鍒濆鍖栧拰鍥炴敹銆?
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
        // 鐩戝惉 OS 绾х獥鍙ｅけ娲?婵€娲伙紙濡傛湰鏈烘埅鍥惧喕缁撹鐩栧眰寮瑰嚭銆佸垏绐椼€佺郴缁熷脊绐椼€佹渶灏忓寲鍒囧洖鍓嶅彴锛夛細
        // - 澶辨椿鐬棿绔嬪埢鎭㈠鏈満绯荤粺鍏夋爣銆佽В闄や綆绾ч敭鐩橀挬瀛愪笌鎸囬拡閿侊紝骞堕噴鏀捐繙绔凡鎸変笅閿笌淇グ閿紱
        // - 鍒囧洖鍓嶅彴鏃跺嵆浣?GPUI 鍦ㄥ悗鍙板け娲绘湡闂存竻绌轰簡鐒︾偣锛屼篃绔嬪埢鎭㈠鐢诲竷鐒︾偣涓庨敭榧犻挬瀛愶紝
        //   骞跺湪鐪熷疄 `false -> true` 鍓嶅彴鎭㈠杈规部闈為樆濉炶ˉ鍙戜竴娆?`ManualRefresh` IDR锛岀‘淇濈敾闈㈢灛闂撮矞娲汇€?
        let mut was_window_active = window.is_window_active();
        let activation_sub = cx.observe_window_activation(window, move |view, window, cx| {
            let is_active = window.is_window_active();
            // 鍚屾鐪熷疄 OS 绐楀彛婵€娲绘€侊紝渚涘厜鏍囪鍐充娇鐢紙涓?FullControl 闂ㄦ帶鐨勯挬瀛愮姸鎬佽В鑰︼級銆?
            view.window_active = is_active;
            if !is_active {
                // 绐楀彛鐪熸澶辨椿鍚庝复鏃堕噴鏀鹃€冪敓宸插畬鎴愶紝涓嬫 Alt+Tab 鍒囧洖 nnDesk 搴旀仮澶嶆甯告崟鑾枫€?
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
            last_cursor_decision: nndesk_application::CursorRenderDecision {
                presentation: nndesk_domain::CursorPresentation::NativeLocal,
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
        // 鑻ヨ鍥句互宸插缓閾句絾灏氭湭棣栧抚鐨?Streaming 蹇収鍒涘缓锛岀珛鍗冲惎鍔?8s 寤惰繜寮曞璁℃椂浠诲姟銆?
        view.sync_waiting_first_frame_timer(cx);
        view
    }
}
