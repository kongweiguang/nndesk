//! 无头被控端单会话 Plane 0 非阻塞控制消息分发执行器。
//!
//! @author kongweiguang

#[path = "../session_control_dispatch/mod.rs"]
pub(crate) mod dispatch;
#[path = "../session_control_guard/mod.rs"]
mod guard_ops;
#[path = "../session_proactive_push.rs"]
pub mod proactive_push;

mod ack;
mod context;
mod rx_loop;

pub use ack::{
    TrackedSystemAckRequest, enqueue_system_control_ack, send_system_control_ack,
    send_system_control_ack_tracked, system_control_kind_for,
};
pub use context::{AbortOnDrop, ClipWriterTaskGuard};
pub(crate) use context::{ControlContext, ControlRxArgs};
#[cfg(test)]
pub(crate) use dispatch::{ExplicitSwitchArgs, run_locked_explicit_display_switch};
pub(crate) use guard_ops::{
    ClipboardTxArgs, SessionControlState, enforce_software_codec_clamp,
    restore_system_control_bounded, spawn_clipboard_tx_task,
};
pub(crate) use rx_loop::spawn_control_rx_task;
