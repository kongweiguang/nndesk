//! 独立远程桌面会话窗口根视图：整合 36px 超薄多屏顶栏、DPI 校正 GPU 视频画布、0ms 硬件光标叠加、
//! USB HID 键鼠桥接、Apple HIG 现代分段面板式控制中心、连续滑块、双列遥测 HUD 与生命周期覆盖层。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use gpui_kit::{
    AnyWindowHandle, Bounds, Entity, FocusHandle, Pixels, Subscription, Task,
    component::{input::InputState, slider::SliderState},
    prelude::*,
};
use nndesk_proto::{AccessMode, CursorMode, StreamProfile};
use nndesk_session_core::{
    RemotePowerAction, ViewerSessionSnapshot, ports::media::VirtualDisplaySpec,
};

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
mod ack_tracker_ops;
mod actions;
mod actions_audio;
mod actions_controls;
mod actions_diagnostics;
mod actions_display;
mod actions_display_mode;
mod actions_input;
mod actions_modes;
mod actions_port_forward;
mod actions_security;
pub mod capabilities;
pub mod capture_policy;
pub mod control_center;
mod control_center_audio;
pub mod control_center_display;
mod control_center_kit;
pub mod control_center_quality;
mod control_center_quality_pills;
mod control_center_security;
mod control_center_security_model;
mod control_center_tools;
mod control_center_tools_debug;
pub mod cursor_presentation;
pub mod display_resolution_model;
pub mod fullscreen_hud;
mod init;
pub mod input_bridge;
mod input_bridge_modifiers;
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
mod quality_gates;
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

pub use display_resolution_model::ResolutionPreset;

/// 远程会话顶栏单一互斥弹出层状态：在类型层面保证任意时刻至多一个顶栏浮层展开，
/// 彻底根治多布尔字段分散维护导致的漏清、浮层重叠及切换页签/进入全屏后画布输入锁死缺陷。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TopbarPopover {
    /// 显示器切换与独占虚拟屏/扩展虚拟屏选择器。
    DisplayPicker,
    /// 顶栏安全盾牌「安全状态」快捷防护卡片。
    Security,
    /// 顶栏信号格「网络与画面详情」诊断浮层。
    NetworkStats,
    /// 指定 `display_id` 的多屏页签右键上下文菜单。
    TabContext(u16),
}

/// 独立远程桌面会话根视图，面向 `SessionCommandBridge` 解耦且不持有传输或编解码句柄。
pub struct RemoteSessionView {
    pub(crate) bridge: Arc<dyn SessionCommandBridge>,
    pub(crate) device_name: String,
    pub(crate) snapshot: ViewerSessionSnapshot,
    pub(crate) frame_store: VideoFrameStore,
    pub(crate) cursor_overlay: CursorOverlayStore,
    pub(crate) local_pointer_canvas: Option<(f32, f32)>,
    /// 本视图当前是否持有桥接层的原生光标隐藏声明（P2-01）。
    /// 与 `local_cursor_restore_pending` 分离，确保挂起的恢复重试不会阻止
    /// 重新切回隐藏需求时建立新的真实声明。
    pub(crate) local_cursor_hidden_claimed: bool,
    /// OS 恢复显示失败、桥接仍有挂起重试等待确认（P2-01）。
    pub(crate) local_cursor_restore_pending: bool,
    /// 桥接轮询到的最新每显示器光标状态快照，替换旧有的会话级 `latest_cursor_shape`。
    pub(crate) cursor_snapshot: ViewerCursorSnapshot,
    /// 上次应用到 `cursor_overlay` 的位图标识，用于内容去重避免每帧重复上传 GPU 纹理。
    pub(crate) cursor_overlay_shape_key: u64,
    /// 本地原生光标隐藏是否已确认失败（由桥接上报），已知失败时绝不绘制自定义叠加。
    pub(crate) native_hide_failed: bool,
    /// 最近一次计算出的权威渲染决策，供绘制与原生光标同步共用同一真值。
    pub(crate) last_cursor_decision: nndesk_session_core::CursorRenderDecision,
    /// OS 窗口真实激活态（由 `observe_window_activation` 回调同步），
    /// 与需要 FullControl 的 `last_hook_state.canvas_active` 解耦，
    /// 确保 view-only 会话也能正确渲染宿主权威 RemoteOverlay。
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
    /// 缓存的本地音频输出设备列表（仅在打开控制中心或切入声音子菜单时刷新，杜绝渲染热路径每帧枚举 WASAPI）。
    pub(crate) cached_audio_output_devices: Vec<AudioDeviceItem>,
    /// 缓存的本地麦克风输入设备列表（仅在打开控制中心或切入外设子菜单时刷新，杜绝渲染热路径每帧枚举 WASAPI）。
    pub(crate) cached_audio_input_devices: Vec<AudioDeviceItem>,
    pub(crate) force_relay_enabled: bool,
    pub(crate) force_relay_pending: Option<bool>,
    /// 会话本地路径反馈状态：记录上一个稳定路径与手动 P2P 探测上下文，
    /// 使中间态 `Connecting` 不丢失切换/回落横幅且换代时显式清理。
    pub(crate) path_feedback: path_feedback::PathFeedbackState,
    pub(crate) preferred_desktop_cursor_mode: CursorMode,
    pub(crate) always_on_top: bool,
    pub(crate) pre_mini_always_on_top: Option<bool>,
    pub(crate) mini_window_mode: bool,
    pub(crate) window_opacity: f32,
    pub(crate) game_mode_active: bool,
    pub(crate) pre_game_profile: Option<(StreamProfile, BitrateChoice)>,
    pub(crate) capture_system_combos: bool,
    /// 桌面「锁定键鼠到远控窗口」开关状态（与游戏相对锁鼠解耦）。
    pub(crate) window_input_lock: bool,
    /// 进入全屏前记录的桌面窗口锁定态，用于退出全屏时按原态还原。
    pub(crate) pre_fullscreen_window_input_lock: Option<bool>,
    /// 「进入全屏时自动锁定键鼠到远控窗口」偏好缓存。
    pub(crate) auto_lock_input_in_fullscreen: bool,
    /// 通过 `Ctrl+Alt+K` 临时释放键鼠回本地主机时置位，点击画布或再按快捷键后清除。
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
    /// 会话级共享安全确认状态机：同一 LiveViewerSession 的主窗与全部副屏窗共享同一份权威状态。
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
    /// 认证失败覆盖层原地重输的掩码 PIN/密码输入与「记住密码」勾选态（默认不勾选）。
    pub(crate) failed_auth_input: Entity<InputState>,
    pub(crate) failed_auth_remember: bool,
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
