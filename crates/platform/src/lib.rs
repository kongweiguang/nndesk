//! NNDesk 基础设施适配 crate：SQLite 设备簿、乐观并发 TOML 设置、加密 Vault 与节点身份、
//! 跨平台双向防回环剪贴板（含 >4MiB 大图压缩/分块与文件列表）、Wake-on-LAN 魔术包、
//! IddCx 多槽位虚拟显示器、分辨率/DPI 记忆联动、防窥保护幕、虚拟麦克风崩溃安全路由与持久化 PTY 池。
//!
//! 目录结构已扁平收敛为 11 个垂直能力目录 + `adapters.rs` + `unsupported.rs`（移除冗余 `src/platform/` 层）；
//! 在外部工作区 crate 迁移完毕前暂时保留 `#[doc(hidden)] pub mod platform` 兼容别名。
//!
//! @author kongweiguang

mod adapters;
#[cfg(feature = "desktop")]
pub mod clipboard;
#[cfg(feature = "cloud-client")]
pub mod cloud;
#[cfg(feature = "desktop")]
pub mod display_virtual;
pub mod error;
pub mod paths;
pub mod power;
#[cfg(feature = "desktop")]
pub mod privacy_curtain;
#[cfg(feature = "desktop")]
pub mod service_ipc;
pub mod store;
#[cfg(feature = "desktop")]
pub mod terminal_pty;
pub mod unsupported;
#[cfg(feature = "desktop")]
pub mod updater;
pub mod vault;
#[cfg(feature = "desktop")]
pub mod window_host;

// 兼容别名：供尚未切换路径的工作区 crate 在 Wave 5C 合并前平稳编译。
pub use store as storage;
pub use vault as security;

#[doc(hidden)]
pub mod platform {
    pub use crate::*;
}

// ── 扁平兼容模块路径重导出 ──

#[cfg(feature = "desktop")]
pub use self::clipboard::{
    clipboard_codec, clipboard_files, clipboard_privacy, clipboard_suppressor, clipboard_worker,
    mac_file_promise_drop, mac_pasteboard_promise, virtual_file_source, win_drop_target,
    win_virtual_file_drop,
};
#[cfg(feature = "desktop")]
pub use self::display_virtual::{
    mac_virtual_display, mtt_vdd_pool, virtual_display, virtual_display_ccd_attach,
    virtual_display_ccd_restore, win_display_dpi_state, win_display_mode, win_driver_setup,
    win_idd_driver, win_idd_mtt, win_mtt_pnp, win_mtt_settings,
};
#[cfg(feature = "desktop")]
pub(crate) use self::display_virtual::{
    virtual_display_ccd, virtual_display_manager, virtual_display_state, virtual_display_topology,
    virtual_display_win, win_display_ccd_dpi, win_idd_ioctl,
};
#[cfg(all(feature = "desktop", windows))]
pub(crate) use self::display_virtual::{
    win_display_ccd_scale, win_display_dxgi_enum, win_driver_pnp,
};
pub use self::power::wol;
#[cfg(feature = "desktop")]
pub use self::power::{linux_power, mac_power, win_audio_endpoint, win_power};
#[cfg(feature = "desktop")]
pub(crate) use self::power::{win_audio_state, win_autostart_sleep, win_power_backend};
#[cfg(all(feature = "desktop", windows))]
pub(crate) use self::power::{win_policy_config_com, win_power_audio, win_power_win32};
#[cfg(feature = "desktop")]
pub use self::privacy_curtain::{
    mac_privacy_curtain, privacy_curtain_artwork, privacy_lifecycle, state_watchdog,
    win_privacy_curtain,
};
#[cfg(all(feature = "desktop", windows))]
pub(crate) use self::privacy_curtain::{
    win_privacy_curtain_gui, win_privacy_curtain_render, win_privacy_curtain_wnd,
};
#[cfg(feature = "desktop")]
pub use self::service_ipc::{
    linux_service, mac_service, win_elevation, win_host_ipc, win_service, win_session,
    win_user_process,
};
#[cfg(feature = "desktop")]
pub(crate) use self::terminal_pty::pty_reader;
#[cfg(feature = "desktop")]
pub use self::terminal_pty::{pty_buffer, pty_session};
#[cfg(feature = "desktop")]
pub use self::window_host::{
    mac_cursor, mac_window_fit, physical_input_lock, viewport_ledger, win_apps, win_dpi_awareness,
    win_window_discovery, win_window_fit,
};

// ── 根级符号重导出 ──

#[cfg(feature = "desktop")]
pub use self::clipboard::*;
#[cfg(feature = "desktop")]
pub use self::display_virtual::*;
#[cfg(feature = "desktop")]
pub use self::power::{
    AlsaMuteBaseline, DualLayerInhibitStatus, HostMuteProbe, HostMuteSupportMode,
    LinuxAudioBackend, LinuxAudioBaseline, LinuxPowerControl, LinuxSleepInhibitBackend,
    LinuxSleepInhibitor, MAC_ASSERTION_TYPE_DISPLAY_SLEEP, MAC_ASSERTION_TYPE_SYSTEM_SLEEP,
    MacAudioBaseline, MacAudioTransactionStatus, MacChannelValue, MacPowerControl,
    MacSleepInhibitor, SessionInhibitProvider, apply_mac_mute_targets, apply_mac_mute_transaction,
    apply_mac_value_transaction, decide_host_mute_support, is_valid_core_audio_device_uid,
    linux_host_capabilities, list_mac_installed_apps_v2, mac_host_capabilities,
    mac_privacy_command_revoked, parse_amixer_mute_baseline, parse_pactl_muted_output,
    parse_stream_configuration_channel_count, parse_wpctl_inspect_id, parse_wpctl_muted_output,
    probe_default_output_mute_support, restore_mac_audio_baseline, restore_mac_audio_transaction,
    sanitize_linux_inhibit_reason, sanitize_mac_assertion_reason,
    should_reprobe_mac_default_after_set_failure, win_audio_endpoint::*, win_power::*,
};
pub use self::power::{MAGIC_PACKET_LEN, UdpWakeOnLanPort, build_magic_packet};
#[cfg(feature = "desktop")]
pub use self::privacy_curtain::*;
#[cfg(feature = "desktop")]
pub use self::service_ipc::*;
#[cfg(feature = "desktop")]
pub use self::terminal_pty::*;
#[cfg(feature = "desktop")]
pub use self::window_host::*;
pub use adapters::*;
pub use error::InfraError;
pub use nndesk_core::ports::{
    audio::AudioEndpointPort,
    media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
    storage::{AppSettings, DeviceRepository, SecretVault, SettingsStore, ThemePreference},
    system::{
        AutoStartMode, AutoStartPort, ClipboardPayload, ClipboardPort, HostPlatformCapabilities,
        HostPowerControlPort, PermissionStatus, PlatformPermissionPort, PlatformPermissionState,
        RemotePowerAction, SleepInhibitPort, WakeOnLanPort,
    },
    terminal::{PersistentTerminalPort, TerminalOutputChunk},
};
pub use paths::{CONFIG_ROOT_ENV_VAR, DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME};
pub use store::{
    CURRENT_DEVICE_DB_SCHEMA_VERSION, SettingsRecoveryState, SqliteDeviceRepository,
    TomlSettingsStore, supported_settings_schema_version,
};
pub use unsupported::UnsupportedHostPlatformAdapter;
#[cfg(feature = "desktop")]
pub use updater::take_last_update_failure_notice;
#[cfg(feature = "desktop")]
pub use vault::SystemKeyringMasterKeyProvider;
pub use vault::file_access_guard::{
    AuthorizedRootDirectory, ConsoleIdentityProbe, canonical_compare_key,
    collect_restricted_root_directories, dir_modified_unix_secs, is_filesystem_root,
    normalize_display_path, resolve_authorized_root_directory,
};
pub use vault::{
    Argon2Params, ClipboardOfferRollback, EncryptedSecretVault, FileAccessOperation,
    FileSessionTrust, HostFileAccessGuard, HostFileAccessPolicy, HybridMasterKeyProvider,
    LocalSealedKeyFileProvider, MAX_OFFERED_CLIPBOARD_FILES, MasterKeyProvider,
    MemoryMasterKeyProvider, NODE_IDENTITY_SEED_KEY, NodeIdentityStore, PassphraseKeyFileProvider,
    UNATTENDED_PASSWORD_HASH_KEY, UnattendedPasswordStore, VAULT_SCHEMA_VERSION,
    collect_default_forbidden_roots, hash_password_argon2id, is_path_within_root, seed_fingerprint,
    verify_password_argon2id,
};

/// 返回默认应用设置模板，供基础设施层存储首次初始化使用。
pub fn default_app_settings() -> AppSettings {
    AppSettings::default()
}
