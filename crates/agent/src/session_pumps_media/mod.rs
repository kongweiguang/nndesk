//! 无头被控端媒体运行器启动（三级显存零拷贝回退）、帧桥接、静止感知 ABR 与音频环回发送任务（`session_pumps` 子模块）。
//!
//! @author kongweiguang

#[path = "../session_pumps_vram.rs"]
mod vram;

mod abr_loop;
mod abr_types;
mod audio_tx;
mod bridge;
mod encoder_start;
mod recovery_reconcile;
mod recovery_topology;
mod switch_confirm;

#[cfg(test)]
use std::sync::Mutex;
#[cfg(test)]
use tokio::sync::Notify;

pub(super) use abr_loop::spawn_abr_task;
pub(super) use abr_types::{AbrTaskArgs, TopologyDriftSync};
#[cfg(test)]
pub(in crate::session_pumps) use abr_types::{
    DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, display_switch_action,
    effective_primary_display_id, settle_display_switch, sync_runner_switch_state,
};
pub(super) use audio_tx::spawn_audio_tx_task;
#[cfg(test)]
use audio_tx::{HeadlessAudioFrameQueue, observe_output_device};
#[cfg(test)]
use bridge::run_headless_primary_video_bridge_loop;
pub(super) use bridge::spawn_cursor_publisher;
pub(crate) use bridge::spawn_runner_bridges;
#[cfg(any(windows, target_os = "macos"))]
pub(crate) use encoder_start::StartedHostMedia;
pub use encoder_start::{
    build_negotiated_abr_controller, build_negotiated_stream_profile,
    build_still_refinement_link_probe,
};
pub(crate) use encoder_start::{
    prepare_host_media_encoder, spawn_prepared_host_media_runner, start_host_media_runner_with_meta,
};
#[cfg(test)]
pub(crate) use recovery_reconcile::{
    PendingRecoveryNegotiation, RuntimeDisplayRecoveryReconcileArgs,
    run_locked_runtime_display_recovery_reconcile,
};
#[cfg(test)]
pub(crate) use switch_confirm::{
    AbrExhaustedSettlement, AbrSwitchConfirmArgs, apply_abr_exhausted_settlement,
    run_locked_abr_display_switch_confirm, run_locked_abr_display_switch_confirmed,
    run_locked_abr_display_switch_exhausted,
};

#[cfg(test)]
#[path = "../../tests/suites/audio_device_change.rs"]
mod audio_device_change;
#[cfg(test)]
#[path = "../../tests/suites/audio_frame_queue.rs"]
mod audio_frame_queue;
#[cfg(test)]
#[path = "../../tests/units/headless_video_bridge.rs"]
mod headless_video_bridge_tests;
