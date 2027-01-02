//! 鐙珛杩滅▼妗岄潰浼氳瘽绐楀彛鏍硅鍥撅細鏁村悎 36px 瓒呰杽澶氬睆椤舵爮銆丏PI 鏍℃ GPU 瑙嗛鐢诲竷銆?ms 纭欢鍏夋爣鍙犲姞銆?
//! USB HID 閿紶妗ユ帴銆丄pple HIG 鐜颁唬鍒嗘闈㈡澘寮忔帶鍒朵腑蹇冦€佽繛缁粦鍧椼€佸弻鍒楅仴娴?HUD 涓庣敓鍛藉懆鏈熻鐩栧眰銆?
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use gpui_kit::{
    AnyWindowHandle, Bounds, Entity, FocusHandle, Pixels, Subscription, Task,
    component::{
        input::InputState,
        slider::SliderState,
    },
    prelude::*,
};
use nndesk_application::{
    RemotePowerAction, ViewerSessionSnapshot, ports::media::VirtualDisplaySpec,
};
use nndesk_domain::{AccessMode, CursorMode, StreamProfile};

use crate::{
    bridge::{AudioDeviceItem, PortForwardRuleView, SessionCommandBridge, ViewerCursorSnapshot},
    session::{
        capabilities::{BannerTone, SystemControlAckTracker},
        control_center::ControlCenterState,
        fullscreen_hud::FullscreenHudState,
        input_bridge::InputBridge,
        video_canvas::{CursorOverlayStore, ScaleMode, VideoFrameStore},
    },
};

mod ack_tracker;
mod actions;
mod init;
mod actions_modes;
mod actions_controls;
mod actions_audio;
mod actions_diagnostics;
mod actions_display;
mod actions_display_mode;
mod actions_input;
mod actions_security;
mod actions_port_forward;
pub mod capabilities;
pub mod capture_policy;
pub mod control_center;
mod control_center_audio;
pub mod control_center_display;
mod control_center_kit;
pub mod control_center_quality;
mod control_center_quality_pills;
mod quality_gates;
mod control_center_security;
mod control_center_security_model;
mod control_center_tools;
mod control_center_tools_debug;
pub mod cursor_presentation;
pub mod display_resolution_model;
pub mod fullscreen_hud;
pub mod input_bridge;
mod input_bridge_modifiers;
mod ack_tracker_ops;
mod lifecycle;
mod lifecycle_acks;
mod lifecycle_extra;
pub mod network_popover;
pub mod network_popover_model;
mod overlays;
mod overlays_failed_copy;
mod overlays_waiting_card;
pub mod paste_and_drag_out;
pub mod path_feedback;
mod port_forward_modal;
mod render;
mod render_view;
pub mod security_popover;
mod security_popover_panel;
pub mod telemetry_hud;
pub mod topbar;
mod topbar_layout;
mod topbar_popovers;
mod topbar_tabs;
pub mod uipi_elevation_model;
pub mod video_canvas;

pub use actions::{
    RECONNECT_UI_GUARD_TIMEOUT, RECONNECT_UI_TIMEOUT_MESSAGE, apply_reconnect_bridge_feedback,
    should_finish_reconnect_guard,
};
pub use actions_controls::close_blocking_popovers_for_mini_mode;
pub use actions_display::find_next_available_virtual_slot;
pub use control_center::{
    CONTROL_CENTER_PANEL_MIN_WIDTH_PX, CONTROL_CENTER_PANEL_WIDTH_PX, ControlCenterPanelGeometry,
    ControlCenterTab, compute_control_center_panel_geometry,
};
pub use control_center_display::{MINI_OPACITY_STEPS, is_flyout_resolution_selected};
pub use control_center_quality::{
    BitrateChoice, PendingQualityCodecChange, QualityCodecSettlement, QualityNegotiationFeedback,
    chroma_444_pill_disabled_reason, collect_applicable_codec_adjustment_reasons,
    effective_quality_format, guard_software_codec_profile_change, hdr10_switch_disabled,
    hdr10_switch_disabled_reason, hdr10_switch_toggle_block_reason, hevc_pill_disabled_reason,
    hevc_pill_disabled_reason_for_endpoints,
    resolve_bitrate_slider_event as evaluate_bitrate_slider_event, resolve_chroma_hdr_transition,
    resolve_quality_negotiation_feedback, settle_pending_quality_codec_change,
    settle_pending_quality_codec_change_with_context,
};
pub use control_center_security::{
    HostAudioSwitchGate, RemoteElevationActionGate, evaluate_host_audio_switch_gates,
    evaluate_host_audio_switch_gates_with_confirmation, evaluate_remote_elevation_action_gate,
    format_privacy_mode_hint, restore_host_audio_switch_disabled,
};
pub use display_resolution_model::{
    DisplayResolutionMode, OTHER_RESOLUTIONS_FLYOUT_WIDTH_PX, PendingResolutionTransition,
    ResolutionMenuSelectionState, VIRTUAL_DISPLAY_PRESET_MODES, VirtualDisplayFooterActions,
    begin_resolution_transition, build_clean_resolution_candidates, build_display_switcher_labels,
    commit_resolution_transition, derive_effective_display_resolution_mode,
    format_clean_resolution_label, resolve_baseline_resolution, resolve_resolution_menu_selection,
    resolve_virtual_display_footer_actions, rollback_resolution_transition,
    rollback_resolution_transition_if_expired, sync_baseline_display_resolutions,
};
pub use lifecycle::{
    collect_unseen_adjustment_reasons, should_clear_frame_store_for_snapshot,
    viewer_snapshot_visibly_equal,
};
pub use network_popover::{
    MetricSeverity, NetworkPopoverInput, NetworkPopoverModel, SignalQualitySummary,
    SignalQualityTone, evaluate_signal_quality, format_bandwidth_label,
    format_capture_method_label, format_codec_accel_label, format_codec_mode_label,
    format_encrypted_channel_label, format_local_os_label_for, resolve_capture_method_label,
};
pub use overlays::{
    FailedCardPresentation, UIPI_ELEVATION_ACTION_LABEL, UIPI_WARNING_BANNER_COPY,
    WAITING_FIRST_FRAME_CALM_COPY, WAITING_FIRST_FRAME_COPY, WAITING_FIRST_FRAME_DELAYED_AFTER,
    WAITING_FIRST_FRAME_DISCONNECT_REASON, WAITING_FIRST_FRAME_GUIDANCE, WAITING_RECONNECT_LABEL,
    WAITING_RECONNECT_PENDING_LABEL, WAITING_REFRESH_COOLDOWN,
    WAITING_REQUEST_ELEVATION_PENDING_LABEL, WAITING_REQUEST_FRAME_LABEL,
    WAITING_REQUEST_FRAME_PENDING_LABEL, WaitingFrameOverlayModel, WaitingFrameRecoveryAction,
    WaitingFrameStage, WaitingOverlayKeyAction, build_failed_card_copy_text,
    build_failed_card_presentation, build_takeover_conflict_copy_text,
    build_takeover_conflict_presentation, classify_failed_card_guidance,
    dispatch_waiting_frame_recovery_action, format_offered_files_bar_title,
    resolve_waiting_overlay_key_action, should_reset_waiting_refresh_cooldown,
    should_show_waiting_frame_elevation_button,
};
pub use render::resolve_escape_disconnect_reason;
pub use security_popover::{SecurityStatusLevel, SecurityStatusSummary, resolve_security_status};
pub use topbar::{
    ResolvedDisplayLabel, TopbarLayoutPolicy, compute_topbar_layout_policy,
    estimate_topbar_left_tabs_budget_px, reconcile_virtual_display_slots, resolve_display_labels,
};
pub use uipi_elevation_model::{
    INPUT_ELEVATION_REQUEST_TIMEOUT, InputElevationRequestTracker,
    evaluate_input_elevation_outcome, is_passive_uipi_block_probe, is_passive_uipi_recovery_probe,
    should_show_uac_warning_bar_for_phase,
};

/// 椤舵爮寮瑰嚭灞傦紙瀹夊叏鍗＄墖銆佽櫄鎷熷睆閫夋嫨鍣ㄣ€侀〉绛惧彸閿彍鍗曪級鐨?`deferred` 缁樺埗浼樺厛绾э紝涓ユ牸楂樹簬鍩虹鐢诲竷涓庨仴娴?HUD銆?
pub const DEFERRED_PRIORITY_TOPBAR_POPOVER: usize = 10;
/// 鎺у埗涓績涓€绾т富鑿滃崟鐨?`deferred` 缁樺埗浼樺厛绾с€?
pub const DEFERRED_PRIORITY_CC_MAIN: usize = 20;
/// 鎺у埗涓績浜岀骇绾ц仈瀛愯彍鍗曠殑 `deferred` 缁樺埗浼樺厛绾э紙鍙犲湪涓€绾т富鑿滃崟涔嬩笂锛夈€?
pub const DEFERRED_PRIORITY_CC_SUBMENU: usize = 21;
/// 鎺у埗涓績涓夌骇椋炲嚭闈㈡澘鐨?`deferred` 缁樺埗浼樺厛绾э紙鍙犲湪浜岀骇瀛愯彍鍗曚箣涓婏級銆?
pub const DEFERRED_PRIORITY_CC_FLYOUT: usize = 22;
/// 鍗遍櫓鐢垫簮鎿嶄綔浜屾纭妯℃€侀伄缃╃殑 `deferred` 缁樺埗浼樺厛绾с€?
pub const DEFERRED_PRIORITY_MODAL: usize = 30;
/// 绐楀彛搴曢儴鐘舵€?缃伆寮曞 Toast 鐨勬渶楂?`deferred` 缁樺埗浼樺厛绾э紝纭繚鑿滃崟灞曞紑鏃剁偣鍑荤疆鐏伴」鎻愮ず濮嬬粓缃《鍙銆?
pub const DEFERRED_PRIORITY_TOAST: usize = 40;

pub use display_resolution_model::ResolutionPreset;

/// 杩滅▼浼氳瘽椤舵爮鍗曚竴浜掓枼寮瑰嚭灞傜姸鎬侊細鍦ㄧ被鍨嬪眰闈繚璇佷换鎰忔椂鍒昏嚦澶氫竴涓《鏍忔诞灞傚睍寮€锛?
/// 褰诲簳鏍规不澶氬竷灏斿瓧娈靛垎鏁ｇ淮鎶ゅ鑷寸殑婕忔竻銆佹诞灞傞噸鍙犲強鍒囨崲椤电/杩涘叆鍏ㄥ睆鍚庣敾甯冭緭鍏ラ攣姝荤己闄枫€?
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TopbarPopover {
    /// 鏄剧ず鍣ㄥ垏鎹笌鐙崰铏氭嫙灞?鎵╁睍铏氭嫙灞忛€夋嫨鍣ㄣ€?
    DisplayPicker,
    /// 椤舵爮瀹夊叏鐩剧墝銆屽畨鍏ㄧ姸鎬併€嶅揩鎹烽槻鎶ゅ崱鐗囥€?
    Security,
    /// 椤舵爮淇″彿鏍笺€岀綉缁滀笌鐢婚潰璇︽儏銆嶈瘖鏂诞灞傘€?
    NetworkStats,
    /// 鎸囧畾 `display_id` 鐨勫灞忛〉绛惧彸閿笂涓嬫枃鑿滃崟銆?
    TabContext(u16),
}

/// 鐙珛杩滅▼妗岄潰浼氳瘽鏍硅鍥撅紝闈㈠悜 `SessionCommandBridge` 瑙ｈ€︿笖涓嶆寔鏈変紶杈撴垨缂栬В鐮佸彞鏌勩€?
pub struct RemoteSessionView {
    pub(crate) bridge: Arc<dyn SessionCommandBridge>,
    pub(crate) device_name: String,
    pub(crate) snapshot: ViewerSessionSnapshot,
    pub(crate) frame_store: VideoFrameStore,
    pub(crate) cursor_overlay: CursorOverlayStore,
    pub(crate) local_pointer_canvas: Option<(f32, f32)>,
    /// 鏈鍥惧綋鍓嶆槸鍚︽寔鏈夋ˉ鎺ュ眰鐨勫師鐢熷厜鏍囬殣钘忓０鏄庯紙P2-01锛夈€?
    /// 涓?`local_cursor_restore_pending` 鍒嗙锛岀‘淇濇寕璧风殑鎭㈠閲嶈瘯涓嶄細闃绘
    /// 閲嶆柊鍒囧洖闅愯棌闇€姹傛椂寤虹珛鏂扮殑鐪熷疄澹版槑銆?
    pub(crate) local_cursor_hidden_claimed: bool,
    /// OS 鎭㈠鏄剧ず澶辫触銆佹ˉ鎺ヤ粛鏈夋寕璧烽噸璇曠瓑寰呯‘璁わ紙P2-01锛夈€?
    pub(crate) local_cursor_restore_pending: bool,
    /// 妗ユ帴杞鍒扮殑鏈€鏂版瘡鏄剧ず鍣ㄥ厜鏍囩姸鎬佸揩鐓э紝鏇挎崲鏃ф湁鐨勪細璇濈骇 `latest_cursor_shape`銆?
    pub(crate) cursor_snapshot: ViewerCursorSnapshot,
    /// 涓婃搴旂敤鍒?`cursor_overlay` 鐨勪綅鍥炬爣璇嗭紝鐢ㄤ簬鍐呭鍘婚噸閬垮厤姣忓抚閲嶅涓婁紶 GPU 绾圭悊銆?
    pub(crate) cursor_overlay_shape_key: u64,
    /// 鏈湴鍘熺敓鍏夋爣闅愯棌鏄惁宸茬‘璁ゅけ璐ワ紙鐢辨ˉ鎺ヤ笂鎶ワ級锛屽凡鐭ュけ璐ユ椂缁濅笉缁樺埗鑷畾涔夊彔鍔犮€?
    pub(crate) native_hide_failed: bool,
    /// 鏈€杩戜竴娆¤绠楀嚭鐨勬潈濞佹覆鏌撳喅绛栵紝渚涚粯鍒朵笌鍘熺敓鍏夋爣鍚屾鍏辩敤鍚屼竴鐪熷€笺€?
    pub(crate) last_cursor_decision: nndesk_application::CursorRenderDecision,
    /// OS 绐楀彛鐪熷疄婵€娲绘€侊紙鐢?`observe_window_activation` 鍥炶皟鍚屾锛夛紝
    /// 涓庨渶瑕?FullControl 鐨?`last_hook_state.canvas_active` 瑙ｈ€︼紝
    /// 纭繚 view-only 浼氳瘽涔熻兘姝ｇ‘娓叉煋瀹夸富鏉冨▉ RemoteOverlay銆?
    pub(crate) window_active: bool,
    pub(crate) window_scale_factor: f32,
    pub(crate) local_display_spec: VirtualDisplaySpec,
    pub(crate) input_bridge: InputBridge,
    pub(crate) scale_mode: ScaleMode,
    pub(crate) resolution_preset: ResolutionPreset,
    pub(crate) pending_virtual_display_preset: Option<ResolutionPreset>,
    pub(crate) adaptive_window_resolution: bool,
    pub(crate) adaptive_resize_generation: u64,
    pub(crate) last_adaptive_target: Option<(u32, u32)>,
    pub(crate) baseline_display_resolutions: HashMap<u16, (u32, u32)>,
    pub(crate) refresh_baseline_on_next_snapshot: bool,
    pub(crate) display_resolution_modes: HashMap<u16, DisplayResolutionMode>,
    pub(crate) pending_resolution_transition: Option<PendingResolutionTransition>,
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
    /// 缂撳瓨鐨勬湰鍦伴煶棰戣緭鍑鸿澶囧垪琛紙浠呭湪鎵撳紑鎺у埗涓績鎴栧垏鍏ュ０闊冲瓙鑿滃崟鏃跺埛鏂帮紝鏉滅粷娓叉煋鐑矾寰勬瘡甯ф灇涓?WASAPI锛夈€?
    pub(crate) cached_audio_output_devices: Vec<AudioDeviceItem>,
    /// 缂撳瓨鐨勬湰鍦伴害鍏嬮杈撳叆璁惧鍒楄〃锛堜粎鍦ㄦ墦寮€鎺у埗涓績鎴栧垏鍏ュ璁惧瓙鑿滃崟鏃跺埛鏂帮紝鏉滅粷娓叉煋鐑矾寰勬瘡甯ф灇涓?WASAPI锛夈€?
    pub(crate) cached_audio_input_devices: Vec<AudioDeviceItem>,
    pub(crate) force_relay_enabled: bool,
    pub(crate) force_relay_pending: Option<bool>,
    /// 浼氳瘽鏈湴璺緞鍙嶉鐘舵€侊細璁板綍涓婁竴涓ǔ瀹氳矾寰勪笌鎵嬪姩 P2P 鎺㈡祴涓婁笅鏂囷紝
    /// 浣夸腑闂存€?`Connecting` 涓嶄涪澶卞垏鎹?鍥炶惤妯箙涓旀崲浠ｆ椂鏄惧紡娓呯悊銆?
    pub(crate) path_feedback: path_feedback::PathFeedbackState,
    pub(crate) preferred_desktop_cursor_mode: CursorMode,
    pub(crate) always_on_top: bool,
    pub(crate) pre_mini_always_on_top: Option<bool>,
    pub(crate) mini_window_mode: bool,
    pub(crate) window_opacity: f32,
    pub(crate) game_mode_active: bool,
    pub(crate) pre_game_profile: Option<(StreamProfile, BitrateChoice)>,
    pub(crate) capture_system_combos: bool,
    /// 妗岄潰銆岄攣瀹氶敭榧犲埌杩滄帶绐楀彛銆嶅紑鍏崇姸鎬侊紙涓庢父鎴忕浉瀵归攣榧犺В鑰︼級銆?
    pub(crate) window_input_lock: bool,
    /// 杩涘叆鍏ㄥ睆鍓嶈褰曠殑妗岄潰绐楀彛閿佸畾鎬侊紝鐢ㄤ簬閫€鍑哄叏灞忔椂鎸夊師鎬佽繕鍘熴€?
    pub(crate) pre_fullscreen_window_input_lock: Option<bool>,
    /// 銆岃繘鍏ュ叏灞忔椂鑷姩閿佸畾閿紶鍒拌繙鎺х獥鍙ｃ€嶅亸濂界紦瀛樸€?
    pub(crate) auto_lock_input_in_fullscreen: bool,
    /// 閫氳繃 `Ctrl+Alt+K` 涓存椂閲婃斁閿紶鍥炴湰鍦颁富鏈烘椂缃綅锛岀偣鍑荤敾甯冩垨鍐嶆寜蹇嵎閿悗娓呴櫎銆?
    pub(crate) input_temporarily_released: bool,
    pub(crate) granted_access_mode: AccessMode,
    pub(crate) local_view_only_override: bool,
    pub(crate) native_scroll: (f32, f32),
    pub(crate) canvas_bounds: Option<Bounds<Pixels>>,
    pub(crate) control_center: ControlCenterState,
    pub(crate) virtual_display_slots: HashMap<u16, u8>,
    pub(crate) active_topbar_popover: Option<TopbarPopover>,
    pub(crate) fullscreen_hud: FullscreenHudState,
    pub(crate) hud_visible: bool,
    /// 浼氳瘽绾у叡浜畨鍏ㄧ‘璁ょ姸鎬佹満锛氬悓涓€ LiveViewerSession 鐨勪富绐椾笌鍏ㄩ儴鍓睆绐楀叡浜悓涓€浠芥潈濞佺姸鎬併€?
    pub(crate) control_ack: Arc<Mutex<SystemControlAckTracker>>,
    pub(crate) lock_on_disconnect: bool,
    pub(crate) pending_power_confirm: Option<RemotePowerAction>,
    pub(crate) port_forward_modal_open: bool,
    pub(crate) port_forward_busy: bool,
    pub(crate) port_forward_error: Option<String>,
    pub(crate) port_forward_rules: Vec<PortForwardRuleView>,
    pub(crate) pf_name_input: Entity<InputState>,
    pub(crate) pf_local_port_input: Entity<InputState>,
    pub(crate) pf_remote_host_input: Entity<InputState>,
    pub(crate) pf_remote_port_input: Entity<InputState>,
    pub(crate) last_locale: crate::i18n::Locale,
    pub(crate) uac_secure_desktop_warning: bool,
    pub(crate) uac_warning_dismissed: bool,
    pub(crate) uipi_elevation: InputElevationRequestTracker,
    pub(crate) link_diag: crate::link_diagnostics_panel::LinkDiagViewState,
    pub(crate) dismissed_file_offer_id: Option<u64>,
    pub(crate) saving_offered_files: bool,
    pub(crate) reconnect_in_flight: bool,
    pub(crate) reconnect_attempt_id: u64,
    pub(crate) reconnect_guard_timer: Option<Task<()>>,
    pub(crate) waiting_frame_started_at: Option<Instant>,
    pub(crate) waiting_frame_delayed: bool,
    pub(crate) waiting_frame_timer: Option<Task<()>>,
    pub(crate) waiting_refresh_timer: Option<Task<()>>,
    pub(crate) waiting_refresh_in_flight: bool,
    pub(crate) banner_note: Option<(u64, BannerTone, String)>,
    pub(crate) pending_quality_codec_change:
        Option<control_center_quality::PendingQualityCodecChange>,
    pub(crate) last_negotiation_reasons: Vec<String>,
    pub(crate) banner_generation: u64,
    pub(crate) started_at: Instant,
    pub(crate) frozen_elapsed_secs: Option<u64>,
    pub(crate) last_notified_elapsed_secs: Option<u64>,
    pub(crate) last_hook_state: Option<(bool, bool)>,
    pub(crate) last_pointer_lock_state: Option<bool>,
    pub(crate) last_pointer_lock_mode: Option<crate::bridge::SessionPointerLockMode>,
    pub(crate) focus_handle: FocusHandle,
    owner_window: AnyWindowHandle,
    pub(super) _focus_sub: Subscription,
    pub(super) _blur_sub: Subscription,
    pub(super) _activation_sub: Subscription,
    pub(super) _appearance_sub: Subscription,
    pub(super) _release_sub: Subscription,
    pub(super) _slider_subs: Vec<Subscription>,
}


