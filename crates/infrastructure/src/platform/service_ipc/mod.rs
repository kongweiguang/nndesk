//! 系统服务守护、Session-0 进程交接、提权探测与控制命名管道 IPC 能力域。
//!
//! @author kongweiguang

pub mod linux_service;
pub mod mac_service;
pub mod win_elevation;
pub mod win_host_ipc;
pub mod win_service;
pub mod win_session;
pub mod win_user_process;

pub use linux_service::{
    LINUX_AUTOSTART_DESKTOP_FILENAME, LINUX_SYSTEMD_IMPORT_ENV_COMMAND,
    LINUX_SYSTEMD_UNIT_FILENAME, LinuxAutoStart, LinuxDisplayEnvDiagnostic,
    LinuxDisplayEnvSnapshot, LinuxDisplaySessionKind, LinuxPermissionChecker,
    LinuxPermissionProbeSnapshot, classify_xdg_desktop_mode, diagnose_linux_systemd_user_env,
    escape_desktop_exec_arg, escape_systemd_exec_arg, evaluate_linux_permissions,
    linux_desktop_needs_reconcile, parse_desktop_exec_line, render_systemd_user_unit,
    render_xdg_autostart_desktop, systemd_user_unit_path, xdg_autostart_desktop_path,
};
pub use mac_service::{
    MAC_LAUNCH_AGENT_FILENAME, MAC_LAUNCH_AGENT_LABEL, MAC_SETTINGS_ACCESSIBILITY_URL,
    MAC_SETTINGS_AUDIO_CAPTURE_URL, MAC_SETTINGS_AUDIO_URL, MAC_SETTINGS_PRIVACY_ROOT_URL,
    MAC_SETTINGS_SCREEN_CAPTURE_URL, MacAutoStart, MacPermissionChecker, TccPromptState,
    TccPromptTracker, classify_launch_agent_mode, escape_plist_xml, launch_agent_plist_path,
    mac_launch_agent_needs_reconcile, mac_permission_settings_url,
    parse_launch_agent_program_arguments, render_launch_agent_plist,
};
pub use win_host_ipc::{
    HOST_CONTROL_PIPE_NAME, HOST_CONTROL_PIPE_SDDL, HostAssistAuthModeDto,
    HostCloudBindingStateDto, HostHardwareCodecDto, HostHardwareCodecModeDto,
    HostIncomingControllerDto, HostServiceAdoptPayload, HostServiceConfigPatch, HostServiceRequest,
    HostServiceResponse, HostServiceSnapshot, MAX_HOST_CONTROL_IPC_FRAME_BYTES, PatchValue,
    decode_host_ipc_frame, decode_host_secret_b64, encode_host_ipc_frame, encode_host_secret_b64,
    endpoint_id_from_ed25519_seed, read_host_ipc_frame, send_host_control_request,
    write_host_ipc_frame,
};
#[cfg(windows)]
pub use win_host_ipc::{
    create_host_control_pipe_server, verify_host_control_pipe_client,
    verify_host_control_pipe_server,
};
pub use win_service::*;
pub use win_session::*;
pub use win_user_process::*;
