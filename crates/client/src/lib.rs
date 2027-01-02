//! NNDesk 统一主控端运行时引擎（`nndesk-client`）。
//!
//! 设计原因与边界约束：
//! - 严格保持 **零 GPUI / 零 UI 框架依赖**，供 `nndesk-desktop` 与 `nndesk-mobile-core` 共同复用同一套
//!   主控会话协议状态机、鉴权回退/失效密文清理、期望画质与协商态解耦、帧序号保护、零跳鼠标直发合并器、
//!   有界命令通道、按设备媒体偏好与窗口几何持久化能力；
//! - 全库启用 `#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]`，杜绝生产路径 panic；
//! - 禁止 `#[async_trait]`、`unbounded_channel` 与跨目录 `#[path]`。
//!
//! @author kongweiguang

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod app_catalog;
pub mod auth_policy;
pub mod channels;
pub mod clock_sync;
pub mod device_hygiene;
pub mod device_prefs;
pub mod direct_endpoint;
pub mod force_relay;
pub mod mouse_coalescer;
pub mod peer_credentials;
pub mod port_forward;
pub mod prefs;
pub mod profile_state;
pub mod standalone_routing;
pub mod window_bounds;
pub mod window_geometry;
pub mod wire_seq;

pub use auth_policy::{
    AUTH_FAILED_CLEARED_PASSWORD_MSG, AuthFailureAction, AuthFailureDecision, decide_auth_failure,
    format_takeover_auth_failed_msg,
};
pub use channels::{
    STANDALONE_INTENT_CHANNEL_CAPACITY, TERMINAL_CMD_CHANNEL_CAPACITY, try_send_bounded,
};
pub use clock_sync::{
    CLOCK_SYNC_WINDOW_CAP, ClockSyncFilter, EncodeTimingTracker,
    MAX_CLOCK_ESTIMATED_CAPTURE_TO_RX_US, MAX_VALID_PING_RTT_US, MonotonicUnixClock,
    monotonic_unix_us,
};
pub use device_prefs::{
    DeviceSessionPrefs, MAX_DEVICE_MEDIA_PREFS, SESSION_DEVICE_PREFS_FILE, SessionDevicePrefsStore,
    clamp_audio_volume, effective_prefer_hardware_codec,
};
pub use direct_endpoint::{DirectViewerEndpoint, ViewerDialOutcome};
pub use force_relay::{
    FORCE_RELAY_UNAVAILABLE_REASON, ForceRelayResolution, HomeRelayProvider,
    apply_force_relay_to_target, force_relay_requires_rebind, resolve_force_relay,
};
pub use mouse_coalescer::{
    CoalescedMouseEvent, MouseDrainGuard, MouseMoveCoalescer, encode_mouse_datagram_stack,
    try_send_mouse_datagram_direct,
};
pub use prefs::{AssistAuthMode, ClientUiPrefs, MacKeyMappingPrefs, MacModifierPref};
pub use profile_state::{
    SNAPSHOT_POLL_INTERVAL_MS, SessionProfileState, SnapshotSyncInput,
    should_sync_snapshot_before_frame, should_sync_snapshot_for_event,
};
pub use standalone_routing::{
    Binding as StandaloneBinding, Router as StandaloneRouter, Shell as StandaloneShell,
};
pub use window_bounds::{
    MAX_REMEMBERED_WINDOW_ENTRIES, PersistedScaleMode, PersistedSessionWindowEntry,
    RememberedWindowSize, SessionWindowBoundsStore, SessionWindowSlot,
};
pub use window_geometry::{
    TrackedWindowSize, WindowGeometryState, WindowRect, resolve_window_rect,
};
pub use wire_seq::{DisplayWireSeqTracker, WireSeqObservation};
