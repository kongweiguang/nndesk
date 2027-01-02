//! NNDesk 无头被控端与系统服务薄外壳入口。
//!
//! 全部被控端核心运行时逻辑已统一收口至 `nndesk-host-runtime`；本包仅保留 CLI 解析、
//! Windows SCM/Unix 服务生命周期分发器与 Session 0 监管器外壳，并向既有测试与调用方透传导出。
//!
//! @author kongweiguang

pub mod cli;
pub mod service_runner;
pub mod supervisor;

pub use cli::{HostCliOptions, HostRunMode, format_usage, parse_cli_args};
pub use nndesk_host_runtime::{
    HeadlessHostConfig, HeadlessHostRuntime, RemoteTerminalBackend, TerminalHelperSpawner,
    TerminalPipeManifest, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, VIRTUAL_DISPLAY_OP_TIMEOUT,
    WindowsTerminalHelperSpawner, build_terminal_pipe_name, build_terminal_pipe_sddl, bulk_handler,
    cleanup_voice_state_on_disconnect, cloud_sync, control_ipc,
    detect_host_platform_capabilities, evaluate_headless_input_elevation_request, file_transfer_io,
    format_voice_intercom_opened_detail, fs_browser, headless_display_guard, headless_host,
    host_ext_handlers, host_file_security, host_net_diag, host_prefs,
    is_non_system_interactive_user_sid, open_paired_virtual_mic_with,
    run_terminal_helper_pipe_server, run_virtual_display_blocking_bounded, session_control,
    session_control_os, session_media_reconfig, session_pumps, session_vclip_bridge, shared_peer,
    streaming_blake3, sync_thread_to_active_input_desktop, terminal_ipc, terminal_security,
};
pub use service_runner::{VirtualDisplayRestoreGuard, execute_cli, resolve_layout};
pub use supervisor::{Session0Supervisor, SupervisorConfig, SupervisorMetricsSnapshot};
