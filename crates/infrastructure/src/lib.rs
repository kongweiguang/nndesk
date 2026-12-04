//! NNDesk 基础设施适配 crate：SQLite 设备簿、乐观并发 TOML 设置、加密 Vault 与节点身份、
//! 跨平台双向防回环剪贴板、Wake-on-LAN 魔术包、虚拟显示器拓扑安全管理，
//! 以及 Windows / macOS / Linux 系统电源控制、开机自启、防休眠与权限探针适配。
//!
//! @author kongweiguang

pub mod error;
pub mod paths;
pub mod platform;
pub mod security;
pub mod storage;
pub mod updater;

pub use error::InfraError;
pub use nndesk_application::ports::{
    media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
    storage::{AppSettings, DeviceRepository, SecretVault, SettingsStore, ThemePreference},
    system::{
        AutoStartPort, ClipboardPayload, ClipboardPort, HostPlatformCapabilities,
        HostPowerControlPort, PermissionStatus, PlatformPermissionPort, PlatformPermissionState,
        RemotePowerAction, SleepInhibitPort, WakeOnLanPort,
    },
};
pub use paths::{CONFIG_ROOT_ENV_VAR, DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME};
pub use platform::{
    ArboardClipboardBackend, CLIPBOARD_LOOP_SUPPRESSION_WINDOW,
    CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS, ClipboardBackend, ClipboardLoopSuppressor,
    ClipboardReadDecision, DesktopKind, DisplayAdapterInfo, DisplayModeCandidate,
    DisplayRestoreTracker, DisplayTopologyEntry, DisplayTopologySnapshot, DualLayerInhibitStatus,
    InputLockGuard, LINUX_AUTOSTART_DESKTOP_FILENAME, LINUX_SYSTEMD_IMPORT_ENV_COMMAND,
    LINUX_SYSTEMD_UNIT_FILENAME, LinuxAutoStart, LinuxDisplayEnvDiagnostic,
    LinuxDisplayEnvSnapshot, LinuxDisplaySessionKind, LinuxPermissionChecker,
    LinuxPermissionProbeSnapshot, LinuxPowerControl, LinuxSleepInhibitBackend, LinuxSleepInhibitor,
    MAC_ASSERTION_TYPE_DISPLAY_SLEEP, MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MAC_LAUNCH_AGENT_FILENAME,
    MAC_LAUNCH_AGENT_LABEL, MAC_SETTINGS_ACCESSIBILITY_URL, MAC_SETTINGS_AUDIO_URL,
    MAC_SETTINGS_PRIVACY_ROOT_URL, MAC_SETTINGS_SCREEN_CAPTURE_URL, MAGIC_PACKET_LEN,
    MAX_DISCOVERED_APPS, MacAutoStart, MacPermissionChecker, MacPowerControl, MacSleepInhibitor,
    ManagedWorkerProcess, MemoryClipboardBackend, NNDESK_SERVICE_DISPLAY_NAME, NNDESK_SERVICE_NAME,
    OsProbeOnlyDisplayBackend, PRIVACY_CURTAIN_NOTICE_TEXT, PersistentClipboardWorkerBackend,
    ServiceDispatchHooks, SessionInhibitProvider, SessionSnapshot, SessionSupervisorBackend,
    SessionSystemControlGuard, SingleThreadClipboardDriver, SpawnedWorkerHandle,
    SystemClipboardPort, SystemControlAdapter, SystemControlBackend, SystemVirtualDisplayPort,
    TccPromptState, TccPromptTracker, TopologyRestoreOp, TopologyRestorePlan, UdpWakeOnLanPort,
    VIRTUAL_DISPLAY_STATE_FILENAME, VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION,
    VirtualDisplayDriverBackend, VirtualDisplayDriverKind, VirtualDisplayProbeReport,
    WINDOWS_AUTOSTART_VALUE_NAME, WINDOWS_DEFAULT_DESKTOP, WINDOWS_DPI_SCALE_TABLE,
    WINDOWS_RUN_SUBKEY, WINDOWS_WINLOGON_DESKTOP, WindowsAutoStart, WindowsDisplayBackend,
    WindowsPermissionChecker, WindowsServiceConfig, WindowsSessionSupervisorBackend,
    WindowsSleepInhibitor, WindowsSystemControlBackend, active_console_session_id,
    build_magic_packet, build_windows_autostart_command, build_worker_command_line,
    canonical_clipboard_digest, classify_virtual_driver, compute_primary_switch_shifts,
    compute_relative_dpi_scale, create_auto_start, create_host_power_control,
    create_permission_checker, create_sleep_inhibitor, decode_png_to_rgba, detect_input_desktop,
    device_name_from_token, diagnose_linux_systemd_user_env, discover_apps_from_dirs,
    encode_rgba_to_png, escape_desktop_exec_arg, escape_plist_xml, escape_systemd_exec_arg,
    evaluate_linux_permissions, evaluate_windows_permissions, filter_and_sort_display_modes,
    format_disp_change_error, infer_app_icon_key, install_windows_service,
    is_device_currently_attached, is_session_locked, is_virtual_topology_entry,
    launch_agent_plist_path, launch_windows_remote_app, linux_host_capabilities,
    list_windows_display_modes, list_windows_installed_apps, mac_host_capabilities,
    mac_permission_settings_url, normalize_clipboard_line_endings, normalize_clipboard_payload,
    parse_pactl_muted_output, parse_wpctl_muted_output, plan_primary_detach_promotion,
    plan_topology_restore, probe_from_adapters, query_host_session_snapshot,
    quote_windows_command_arg, rank_usable_virtual_adapters, render_launch_agent_plist,
    render_systemd_user_unit, render_xdg_autostart_desktop, restore_windows_display_settings,
    run_windows_service_dispatcher, sanitize_linux_inhibit_reason, sanitize_mac_assertion_reason,
    select_best_display_mode, select_closest_physical_mode, set_windows_display_mode,
    set_windows_display_scale, set_windows_privacy_mode, should_use_system_token_for_desktop,
    shutdown_windows_privacy_curtain, spawn_worker_in_session, systemd_user_unit_path,
    uninstall_windows_service, validate_launch_path, validate_service_name,
    virtual_display_state_path, windows_host_capabilities, xdg_autostart_desktop_path,
};
pub use security::{
    Argon2Params, EncryptedSecretVault, HybridMasterKeyProvider, LocalSealedKeyFileProvider,
    MasterKeyProvider, MemoryMasterKeyProvider, NODE_IDENTITY_SEED_KEY, NodeIdentityStore,
    PassphraseKeyFileProvider, SystemKeyringMasterKeyProvider, UNATTENDED_PASSWORD_HASH_KEY,
    UnattendedPasswordStore, VAULT_SCHEMA_VERSION, hash_password_argon2id, seed_fingerprint,
    verify_password_argon2id,
};
pub use storage::{
    CURRENT_DEVICE_DB_SCHEMA_VERSION, SettingsRecoveryState, SqliteDeviceRepository,
    TomlSettingsStore, supported_settings_schema_version,
};

/// 返回默认应用设置模板，供基础设施层存储首次初始化使用。
pub fn default_app_settings() -> AppSettings {
    AppSettings::default()
}
