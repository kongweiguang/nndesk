//! 无头被控端单会话媒体热重配、单连接副屏订阅与虚拟麦克风自动路由执行器。
//!
//! @author kongweiguang

#[path = "../session_media_mic.rs"]
mod mic_ops;

mod profile_ops;
mod rebuild;
mod recovery;
mod subordinate_ops;

pub(crate) use crate::profile_commit::{
    HostProfileUpdate, commit_profile_negotiation, commit_recovery_negotiation,
    rollback_profile_update,
};
pub use mic_ops::{
    cleanup_voice_state_on_disconnect, format_voice_intercom_opened_detail,
    open_paired_virtual_mic_with,
};
pub(crate) use mic_ops::{
    spawn_mic_passthrough_op, spawn_rebind_virtual_mic_op, spawn_voice_intercom_op,
};
#[cfg(test)]
use profile_ops::{apply_hot_profile_update, reconfigure_hot_profile_abr};
pub(crate) use profile_ops::spawn_hot_profile_update_op;
#[cfg(test)]
use rebuild::rebuild_media_runner_with_request;
pub(crate) use recovery::spawn_primary_encoder_recovery_watcher;
pub(crate) use subordinate_ops::{
    spawn_hardware_codec_toggle_op, spawn_subscribe_display_op, spawn_unsubscribe_display_op,
};

#[cfg(test)]
#[path = "../../tests/units/capture_lease_handoff.rs"]
mod capture_lease_handoff_tests;
#[cfg(test)]
#[path = "../../tests/units/hot_profile_relay.rs"]
mod hot_profile_relay_tests;
