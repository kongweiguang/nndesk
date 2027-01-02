//! NNDesk 统一被控端运行时库（`nndesk-agent`）。
//!
//! 消除桌面内嵌被控端（`nndesk-desktop/src/host_*`）与无头系统服务（`nndesk-host/src/session_*`）
//! 的双份实现重复，统一收口 B02（WebRTC 有界批量子流）、B06（无中毒锁）与 B07（`DesktopMediaGate`
//! 串行 DXGI 拆建 + 取消后尾帧拦截 + 单调 `carry_seq`）。
//!
//! @author kongweiguang

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod acceptance_capturer;
pub mod bulk_handler;
pub mod cloud_sync;
pub mod control_ipc;
pub mod env;
pub mod file_transfer_io;
pub mod fs_browser;
pub mod headless_display_guard;
pub mod headless_host;
pub mod host_ext_handlers;
pub mod host_file_security;
pub mod host_net_diag;
pub mod host_prefs;
pub mod host_standalone_catalog;
pub mod host_terminal_stream;
pub mod loopback_peer;
pub mod proactive_push;
#[path = "session_profile_commit.rs"]
pub mod profile_commit;
pub mod session_control;
pub mod session_control_os;
pub mod session_media_reconfig;
pub mod session_pumps;
pub mod session_vclip_bridge;
pub mod shared_peer;
pub mod streaming_blake3;
pub mod terminal_ipc;
pub mod terminal_security;

pub use env::{
    DesktopMediaGate, EmbeddedDesktopEnv, HeadlessServiceEnv, HostEnvironment, HostRuntimeKind,
    NoopVirtualClipboardMount, SessionPowerGuard, StartingPeerGuard, VirtualClipboardMount,
};
pub use headless_host::{
    HeadlessHostConfig, HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
    detect_host_platform_capabilities,
};
pub use host_ext_handlers::{
    BULK_SUBSTREAM_CHANNEL_CAPACITY, BoundedBulkSubstreams, BulkDispatchOutcome,
    MAX_ACTIVE_BULK_SUBSTREAMS,
};
pub use session_control::dispatch::evaluate_headless_input_elevation_request;
pub use session_control::{
    TrackedSystemAckRequest, enqueue_system_control_ack, send_system_control_ack,
    send_system_control_ack_tracked, system_control_kind_for,
};
pub use session_control_os::{
    OS_CONTROL_OP_TIMEOUT, VIRTUAL_DISPLAY_OP_TIMEOUT, run_blocking_bounded,
    run_virtual_display_blocking_bounded,
};
pub use session_media_reconfig::{
    cleanup_voice_state_on_disconnect, format_voice_intercom_opened_detail,
    open_paired_virtual_mic_with,
};
pub use terminal_ipc::{RemoteTerminalBackend, run_terminal_helper_pipe_server};
pub use terminal_security::{
    TerminalHelperSpawner, TerminalPipeManifest, WindowsTerminalHelperSpawner,
    build_terminal_pipe_name, build_terminal_pipe_sddl, is_non_system_interactive_user_sid,
    sync_thread_to_active_input_desktop,
};
