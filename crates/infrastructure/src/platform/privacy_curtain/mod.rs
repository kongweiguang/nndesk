//! 隐私保护幕、防抢层控制与异常退出自愈看门狗能力域。
//!
//! @author kongweiguang

pub mod mac_privacy_curtain;
pub mod privacy_curtain_artwork;
pub mod privacy_lifecycle;
pub mod state_watchdog;
pub mod win_privacy_curtain;
#[cfg(windows)]
pub(crate) mod win_privacy_curtain_gui;
#[cfg(windows)]
pub(crate) mod win_privacy_curtain_render;
#[cfg(windows)]
pub(crate) mod win_privacy_curtain_wnd;

pub use mac_privacy_curtain::*;
pub use privacy_curtain_artwork::*;
pub use privacy_lifecycle::{
    PRIVACY_TRANSITION_TIMEOUT, PrivacyCompletionDecision, PrivacyLifecycleController,
    PrivacyLifecyclePhase, PrivacyResource, PrivacyResourceLedger, PrivacyStatePushCallback,
    PrivacyStatePushRegistration, PrivacyTransitionToken, notify_privacy_state_push_callbacks,
    register_privacy_state_push_callback, unregister_privacy_state_push_callback,
};
pub use state_watchdog::*;
pub use win_privacy_curtain::*;
#[cfg(windows)]
pub use win_privacy_curtain_render::{curtain_layout_for_test, render_blackout_curtain_to_bgra};
