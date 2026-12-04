//! 操作系统与局域网外围适配模块：跨平台持久剪贴板（含 >4MiB 大图压缩/分块与文件列表）、Wake-on-LAN、
//! IddCx 多槽位虚拟显示器与超级屏、分辨率/DPI 记忆联动、防窥保护幕、虚拟麦克风崩溃安全默认端点路由与持久化 PTY 池。
//!
//! @author kongweiguang

use std::{path::Path, sync::Arc};

use nndesk_application::ports::{
    audio::AudioEndpointPort,
    system::{AutoStartPort, HostPowerControlPort, PlatformPermissionPort, SleepInhibitPort},
    terminal::PersistentTerminalPort,
};

pub mod clipboard;
pub mod clipboard_codec;
pub mod clipboard_files;
pub mod linux_power;
pub mod linux_service;
pub mod mac_power;
pub mod mac_service;
pub mod pty_buffer;
pub(crate) mod pty_reader;
pub mod pty_session;
pub mod virtual_display;
pub(crate) mod virtual_display_ccd;
pub(crate) mod virtual_display_manager;
pub(crate) mod virtual_display_state;
pub(crate) mod virtual_display_topology;
pub(crate) mod virtual_display_win;
pub mod win_apps;
pub mod win_audio_endpoint;
pub(crate) mod win_audio_state;
pub(crate) mod win_autostart_sleep;
pub(crate) mod win_display_ccd_dpi;
#[cfg(windows)]
pub(crate) mod win_display_ccd_scale;
pub mod win_display_mode;
pub mod win_idd_driver;
pub(crate) mod win_idd_ioctl;
pub mod win_idd_mtt;
#[cfg(windows)]
pub(crate) mod win_policy_config_com;
pub mod win_power;
pub(crate) mod win_power_backend;
#[cfg(windows)]
pub(crate) mod win_power_win32;
pub mod win_privacy_curtain;
#[cfg(windows)]
pub(crate) mod win_privacy_curtain_gui;
#[cfg(windows)]
pub(crate) mod win_privacy_curtain_wnd;
pub mod win_service;
pub mod win_session;
pub mod wol;

pub use clipboard::{
    ArboardClipboardBackend, CLIPBOARD_LOOP_SUPPRESSION_WINDOW,
    CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS, ClipboardBackend, ClipboardChunkAssembler,
    ClipboardImageChunk, ClipboardLoopSuppressor, ClipboardReadDecision,
    DEFAULT_CLIPBOARD_IMAGE_CHUNK_BYTES, MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES,
    MAX_CLIPBOARD_PAYLOAD_BYTES, MemoryClipboardBackend, PersistentClipboardWorkerBackend,
    SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES, SingleThreadClipboardDriver, SystemClipboardPort,
    canonical_clipboard_digest, canonical_file_list_digest, decode_file_uri_list,
    decode_png_to_rgba, encode_file_uri_list, encode_rgba_to_png,
    encode_rgba_to_png_fitting_budget, normalize_clipboard_line_endings,
    normalize_clipboard_payload, read_system_clipboard_files, split_clipboard_image_chunks,
    write_system_clipboard_files,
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
pub use pty_buffer::{
    ConhostFilterOutcome, ConhostHandshakeFilter, PTY_REATTACH_REDRAW_DELAY,
    PTY_REPLAY_RING_CAPACITY_BYTES, PtyReplayRingBuffer, ResolvedShellSpec, Utf8ChunkAccumulator,
    decorate_shell_program, resolve_shell_spec,
};
pub use pty_session::{PersistentPtyManager, PtyTeardownObserver, PtyTeardownPhase};
pub use virtual_display::{
    DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
    OsProbeOnlyDisplayBackend, SystemVirtualDisplayPort, TopologyRestoreOp, TopologyRestorePlan,
    VIRTUAL_DISPLAY_STATE_FILENAME, VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION,
    VirtualDisplayDriverBackend, VirtualDisplayDriverKind, VirtualDisplayProbeReport,
    WindowsDisplayBackend, classify_virtual_driver, compute_primary_switch_shifts,
    device_name_from_token, format_disp_change_error, is_device_currently_attached,
    is_virtual_topology_entry, plan_primary_detach_promotion, plan_topology_restore,
    probe_from_adapters, rank_usable_virtual_adapters, select_best_display_mode, slot_from_token,
    virtual_display_state_path,
};
pub use win_apps::{
    MAX_DISCOVERED_APPS, discover_apps_from_dirs, infer_app_icon_key, launch_windows_remote_app,
    list_windows_installed_apps, validate_launch_path,
};
pub use win_audio_endpoint::{
    AUDIO_ENDPOINT_STATE_FILENAME, AUDIO_ENDPOINT_STATE_SCHEMA_VERSION, AudioEndpointBackend,
    CaptureEndpointInfo, DefaultCaptureSnapshot, PersistedAudioEndpointState, VirtualMicRouteGuard,
    WindowsAudioEndpointManager, WindowsPolicyConfigBackend, audio_endpoint_state_path,
    classify_virtual_microphone_rank, deduplicate_audio_device_briefs,
    is_virtual_render_endpoint_name, recover_audio_endpoint_on_startup,
    select_best_virtual_microphone,
};
pub use win_display_mode::{
    COMMON_WINDOWS_DPI_SCALES, DISPLAY_DPI_MEMORY_FILENAME, DisplayRestoreTracker,
    PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE, ResolutionDpiMemory, WINDOWS_DPI_SCALE_TABLE,
    ccd_relative_to_dpi_percent, compute_relative_dpi_scale, display_dpi_memory_path,
    filter_and_sort_display_modes, get_windows_display_scale, list_windows_display_modes,
    recommended_dpi_for_resolution, requires_virtual_display_fallback,
    restore_windows_display_settings, select_closest_physical_mode, set_windows_display_mode,
    set_windows_display_scale,
};
pub use win_idd_driver::{
    AMYUNI_IOCTL_PLUG, AMYUNI_USBMMIDD_GUID_U128, IddDriverController, IddDriverProtocol,
    IddDriverTransport, MAX_EXTENDED_VIRTUAL_DISPLAYS, MAX_TOTAL_ACTIVE_DISPLAYS,
    PARSEC_KEEPALIVE_INTERVAL, PARSEC_VDD_ADAPTER_GUID_U128, PARSEC_VDD_IOCTL_ADD,
    PARSEC_VDD_IOCTL_REMOVE, PARSEC_VDD_IOCTL_UPDATE, PARSEC_VDD_IOCTL_VERSION, PluggedIddSlot,
    VirtualDisplayDiagKind, VirtualDisplayDiagnostic, VirtualDisplayMountMode,
    WindowsIddDriverTransport, encode_amyuni_plug_packet, encode_parsec_remove_buffer,
    validate_virtual_slot_quota,
};
pub use win_idd_mtt::{
    HardwareEncodeGpuBinding, MTT_VDD_DEFAULT_XML_PATH, MTT_VDD_PIPE_PATH, MttVddOpError,
    build_mtt_pipe_commands, probe_primary_hardware_encode_gpu, render_mtt_vdd_settings_xml,
    select_preferred_encode_gpu, send_mtt_pipe_commands, write_mtt_vdd_settings_xml,
};
pub use win_power::{
    InputLockGuard, SessionSystemControlGuard, SystemControlAdapter, SystemControlBackend,
    WINDOWS_AUTOSTART_VALUE_NAME, WINDOWS_RUN_SUBKEY, WindowsAutoStart, WindowsPermissionChecker,
    WindowsSleepInhibitor, WindowsSystemControlBackend, build_windows_autostart_command,
    evaluate_windows_permissions, windows_host_capabilities,
};
pub use win_privacy_curtain::{
    EmergencyPrivacyExitCallback, LLKHF_INJECTED_FLAG, PRIVACY_CURTAIN_NOTICE_TEXT,
    PRIVACY_EMERGENCY_EXIT_HINT_TEXT, PhysicalEmergencyHotkeyTracker, VK_CONTROL_CODE,
    VK_LCONTROL_CODE, VK_LMENU_CODE, VK_MENU_CODE, VK_P_CODE, VK_RCONTROL_CODE, VK_RMENU_CODE,
    current_windows_privacy_mode, register_privacy_emergency_exit_callback,
    set_windows_privacy_mode, shutdown_windows_privacy_curtain,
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

/// 构造绑定 `audio_endpoint_state.json` 崩溃安全持久化的系统音频端点路由适配器。
pub fn create_audio_endpoint_port(config_root: &Path) -> Arc<dyn AudioEndpointPort> {
    Arc::new(WindowsAudioEndpointManager::new(audio_endpoint_state_path(
        config_root,
    )))
}

/// 构造基于 `portable-pty` 的命名持久化终端会话池适配器（上限 5 个会话）。
pub fn create_persistent_terminal_port() -> Arc<dyn PersistentTerminalPort> {
    Arc::new(PersistentPtyManager::new())
}
