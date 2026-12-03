//! 操作系统与局域网外围适配模块：跨平台持久剪贴板、Wake-on-LAN 魔术包、
//! 超级屏虚拟显示器拓扑管理，以及 Windows / macOS / Linux 系统电源控制、开机自启、防休眠与权限探针。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::ports::system::{
    AutoStartPort, HostPowerControlPort, PlatformPermissionPort, SleepInhibitPort,
};

pub mod clipboard;
pub mod linux_power;
pub mod linux_service;
pub mod mac_power;
pub mod mac_service;
pub mod virtual_display;
pub(crate) mod virtual_display_state;
pub(crate) mod virtual_display_win;
pub mod win_apps;
pub mod win_display_mode;
pub mod win_power;
pub mod win_privacy_curtain;
pub mod win_service;
pub mod win_session;
pub mod wol;

pub use clipboard::{
    ArboardClipboardBackend, CLIPBOARD_LOOP_SUPPRESSION_WINDOW,
    CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS, ClipboardBackend, ClipboardLoopSuppressor,
    ClipboardReadDecision, MemoryClipboardBackend, PersistentClipboardWorkerBackend,
    SingleThreadClipboardDriver, SystemClipboardPort, canonical_clipboard_digest,
    decode_png_to_rgba, encode_rgba_to_png, normalize_clipboard_line_endings,
    normalize_clipboard_payload,
};
pub use linux_power::{
    DualLayerInhibitStatus, LinuxPowerControl, LinuxSleepInhibitBackend, LinuxSleepInhibitor,
    SessionInhibitProvider, linux_host_capabilities, parse_pactl_muted_output,
    parse_wpctl_muted_output, sanitize_linux_inhibit_reason,
};
pub use linux_service::{
    LINUX_AUTOSTART_DESKTOP_FILENAME, LINUX_SYSTEMD_IMPORT_ENV_COMMAND,
    LINUX_SYSTEMD_UNIT_FILENAME, LinuxAutoStart, LinuxDisplayEnvDiagnostic,
    LinuxDisplayEnvSnapshot, LinuxDisplaySessionKind, LinuxPermissionChecker,
    LinuxPermissionProbeSnapshot, diagnose_linux_systemd_user_env, escape_desktop_exec_arg,
    escape_systemd_exec_arg, evaluate_linux_permissions, render_systemd_user_unit,
    render_xdg_autostart_desktop, systemd_user_unit_path, xdg_autostart_desktop_path,
};
pub use mac_power::{
    MAC_ASSERTION_TYPE_DISPLAY_SLEEP, MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MacPowerControl,
    MacSleepInhibitor, mac_host_capabilities, sanitize_mac_assertion_reason,
};
pub use mac_service::{
    MAC_LAUNCH_AGENT_FILENAME, MAC_LAUNCH_AGENT_LABEL, MAC_SETTINGS_ACCESSIBILITY_URL,
    MAC_SETTINGS_AUDIO_URL, MAC_SETTINGS_PRIVACY_ROOT_URL, MAC_SETTINGS_SCREEN_CAPTURE_URL,
    MacAutoStart, MacPermissionChecker, TccPromptState, TccPromptTracker, escape_plist_xml,
    launch_agent_plist_path, mac_permission_settings_url, render_launch_agent_plist,
};
pub use virtual_display::{
    DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
    OsProbeOnlyDisplayBackend, SystemVirtualDisplayPort, TopologyRestoreOp, TopologyRestorePlan,
    VIRTUAL_DISPLAY_STATE_FILENAME, VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION,
    VirtualDisplayDriverBackend, VirtualDisplayDriverKind, VirtualDisplayProbeReport,
    WindowsDisplayBackend, classify_virtual_driver, compute_primary_switch_shifts,
    device_name_from_token, format_disp_change_error, is_device_currently_attached,
    is_virtual_topology_entry, plan_primary_detach_promotion, plan_topology_restore,
    probe_from_adapters, rank_usable_virtual_adapters, select_best_display_mode,
    virtual_display_state_path,
};
pub use win_apps::{
    MAX_DISCOVERED_APPS, discover_apps_from_dirs, infer_app_icon_key, launch_windows_remote_app,
    list_windows_installed_apps, validate_launch_path,
};
pub use win_display_mode::{
    DisplayRestoreTracker, WINDOWS_DPI_SCALE_TABLE, compute_relative_dpi_scale,
    filter_and_sort_display_modes, list_windows_display_modes, restore_windows_display_settings,
    select_closest_physical_mode, set_windows_display_mode, set_windows_display_scale,
};
pub use win_power::{
    InputLockGuard, SessionSystemControlGuard, SystemControlAdapter, SystemControlBackend,
    WINDOWS_AUTOSTART_VALUE_NAME, WINDOWS_RUN_SUBKEY, WindowsAutoStart, WindowsPermissionChecker,
    WindowsSleepInhibitor, WindowsSystemControlBackend, build_windows_autostart_command,
    evaluate_windows_permissions, windows_host_capabilities,
};
pub use win_privacy_curtain::{
    PRIVACY_CURTAIN_NOTICE_TEXT, set_windows_privacy_mode, shutdown_windows_privacy_curtain,
};
pub use win_service::{
    NNDESK_SERVICE_DISPLAY_NAME, NNDESK_SERVICE_NAME, ServiceDispatchHooks, WindowsServiceConfig,
    install_windows_service, run_windows_service_dispatcher, uninstall_windows_service,
    validate_service_name,
};
pub use win_session::{
    DesktopKind, ManagedWorkerProcess, SessionSnapshot, SessionSupervisorBackend,
    SpawnedWorkerHandle, WINDOWS_DEFAULT_DESKTOP, WINDOWS_WINLOGON_DESKTOP,
    WindowsSessionSupervisorBackend, active_console_session_id, build_worker_command_line,
    detect_input_desktop, is_session_locked, query_host_session_snapshot,
    quote_windows_command_arg, should_use_system_token_for_desktop, spawn_worker_in_session,
};
pub use wol::{MAGIC_PACKET_LEN, UdpWakeOnLanPort, build_magic_packet};

/// 按当前目标操作系统构造统一的宿主机电源与安全控制端口适配器。
pub fn create_host_power_control() -> Arc<dyn HostPowerControlPort> {
    #[cfg(windows)]
    {
        Arc::new(SystemControlAdapter::system())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacPowerControl::new())
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(LinuxPowerControl::new())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Arc::new(SystemControlAdapter::system())
    }
}

/// 按当前目标操作系统构造统一的开机自启配置端口适配器。
pub fn create_auto_start() -> Arc<dyn AutoStartPort> {
    #[cfg(windows)]
    {
        Arc::new(WindowsAutoStart::new())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacAutoStart::new())
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(LinuxAutoStart::new())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Arc::new(LinuxAutoStart::new())
    }
}

/// 按当前目标操作系统构造统一的防休眠/防息屏抑制端口适配器。
pub fn create_sleep_inhibitor() -> Arc<dyn SleepInhibitPort> {
    #[cfg(windows)]
    {
        Arc::new(WindowsSleepInhibitor::new())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacSleepInhibitor::new())
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(LinuxSleepInhibitor::new())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Arc::new(LinuxSleepInhibitor::new())
    }
}

/// 按当前目标操作系统构造统一的平台系统权限探针端口适配器。
pub fn create_permission_checker() -> Arc<dyn PlatformPermissionPort> {
    #[cfg(windows)]
    {
        Arc::new(WindowsPermissionChecker::new())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacPermissionChecker::new())
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(LinuxPermissionChecker::new())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Arc::new(LinuxPermissionChecker::new())
    }
}
