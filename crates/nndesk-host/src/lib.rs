//! NNDesk 无头被控端与系统服务库入口，导出 CLI、Session 0 监管器、安全持久化终端守护与无头宿主组合根。
//!
//! @author kongweiguang

pub mod bulk_handler;
pub mod cli;
pub mod file_transfer_io;
pub mod fs_browser;
pub mod headless_host;
pub mod service_runner;
pub(crate) mod session_control;
pub(crate) mod session_control_os;
pub(crate) mod session_media_reconfig;
pub mod session_pumps;
pub mod shared_peer;
pub mod streaming_blake3;
pub mod supervisor;
pub mod terminal_ipc;
pub mod terminal_security;

pub use cli::{HostCliOptions, HostRunMode, format_usage, parse_cli_args};
pub use headless_host::{
    HeadlessHostConfig, HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
    detect_host_platform_capabilities,
};
pub use service_runner::{VirtualDisplayRestoreGuard, execute_cli, resolve_layout};
pub use supervisor::{Session0Supervisor, SupervisorConfig, SupervisorMetricsSnapshot};
pub use terminal_ipc::{RemoteTerminalBackend, run_terminal_helper_pipe_server};
pub use terminal_security::{
    TerminalHelperSpawner, TerminalPipeManifest, WindowsTerminalHelperSpawner,
    build_terminal_pipe_name, build_terminal_pipe_sddl, is_non_system_interactive_user_sid,
    sync_thread_to_active_input_desktop,
};
