//! 操作系统与局域网外围适配层：按系统能力垂直组织为 10 个内聚子域
//! （`store`、`vault`、`updater`、`clipboard`、`display_virtual`、`privacy_curtain`、
//! `terminal_pty`、`power`、`service_ipc`、`window_host`），并完整重导出原扁平路径以兼容上游调用方。
//!
//! @author kongweiguang

use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

#[cfg(feature = "desktop")]
use nndesk_application::ports::system::AutoStartMode;
#[cfg(feature = "desktop")]
use nndesk_application::ports::terminal::PersistentTerminalPort;
use nndesk_application::ports::{
    audio::AudioEndpointPort,
    system::{AutoStartPort, HostPowerControlPort, PlatformPermissionPort, SleepInhibitPort},
};

/// 无中毒级联恐慌的同步互斥锁获取助手。
///
/// 设计原因：当前工作区 `Cargo.toml` 由独立轨道维护，`nndesk-infrastructure` 暂未引入 `parking_lot`；
/// 通过统一恢复中毒守卫确保单线程异常不会让其他会话或进程退出路径连环 panic，后续可无缝切换为 `parking_lot::Mutex`。
#[allow(dead_code)]
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// 将 Rust UTF-8 字符串编码为以 NUL 结尾的 UTF-16 宽字符缓冲区，供全部 Win32 `*W` API 复用。
#[cfg(all(feature = "desktop", windows))]
#[allow(dead_code)]
pub(crate) fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 开机自启动静默到托盘的标准 CLI 参数。
#[cfg(feature = "desktop")]
pub const AUTOSTART_MINIMIZED_ARG: &str = "--minimized";
/// 开机自启动静默到托盘的兼容别名参数（与 `--minimized` 等价）。
#[cfg(feature = "desktop")]
pub const AUTOSTART_TRAY_ALIAS_ARG: &str = "--tray";

/// 判断启动参数切片是否请求静默驻留系统托盘（识别 `--minimized` 与兼容别名 `--tray`）。
#[cfg(feature = "desktop")]
pub(crate) fn autostart_args_request_minimized(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == AUTOSTART_MINIMIZED_ARG || arg == AUTOSTART_TRAY_ALIAS_ARG)
}

/// 在保留自定义额外参数的前提下，将参数列表规范化为目标 `AutoStartMode` 对应的精确形式。
#[cfg(feature = "desktop")]
pub(crate) fn normalize_autostart_args_for_mode(
    base_args: &[String],
    mode: AutoStartMode,
) -> Vec<String> {
    let mut out: Vec<String> = base_args
        .iter()
        .filter(|arg| {
            arg.as_str() != AUTOSTART_MINIMIZED_ARG && arg.as_str() != AUTOSTART_TRAY_ALIAS_ARG
        })
        .cloned()
        .collect();
    if mode == AutoStartMode::MinimizedToTray {
        out.push(AUTOSTART_MINIMIZED_ARG.to_owned());
    }
    out
}

#[cfg(feature = "desktop")]
pub mod clipboard;
#[cfg(feature = "desktop")]
pub mod display_virtual;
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

// ── 扁平兼容模块路径重导出（确保上游 `nndesk_infrastructure::platform::*` 调用方零破坏） ──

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

// ── 根级符号重导出（兼容 `use nndesk_infrastructure::*;`） ──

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
pub use self::unsupported::UnsupportedHostPlatformAdapter;
#[cfg(feature = "desktop")]
pub use self::window_host::*;

/// 按当前目标操作系统与特性门控构造统一的宿主机电源与安全控制端口适配器。
pub fn create_host_power_control() -> Arc<dyn HostPowerControlPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(SystemControlAdapter::system())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacPowerControl::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxPowerControl::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 按当前目标操作系统与特性门控构造统一的开机自启配置端口适配器。
pub fn create_auto_start() -> Arc<dyn AutoStartPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(WindowsAutoStart::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacAutoStart::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxAutoStart::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 按当前目标操作系统与特性门控构造统一的防休眠/防息屏抑制端口适配器。
pub fn create_sleep_inhibitor() -> Arc<dyn SleepInhibitPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(WindowsSleepInhibitor::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacSleepInhibitor::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxSleepInhibitor::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 按当前目标操作系统与特性门控构造统一的平台系统权限探针端口适配器。
pub fn create_permission_checker() -> Arc<dyn PlatformPermissionPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(WindowsPermissionChecker::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(MacPermissionChecker::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(LinuxPermissionChecker::new())
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 构造绑定 `audio_endpoint_state.json` 崩溃安全持久化的桌面系统音频端点路由适配器。
pub fn create_audio_endpoint_port(config_root: &Path) -> Arc<dyn AudioEndpointPort> {
    #[cfg(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    ))]
    {
        Arc::new(WindowsAudioEndpointManager::new(audio_endpoint_state_path(
            config_root,
        )))
    }
    #[cfg(not(all(
        feature = "desktop",
        any(windows, target_os = "macos", target_os = "linux")
    )))]
    {
        let _ = config_root;
        Arc::new(UnsupportedHostPlatformAdapter::new())
    }
}

/// 构造基于 `portable-pty` 的命名持久化终端会话池适配器。
#[cfg(feature = "desktop")]
pub fn create_persistent_terminal_port() -> Arc<dyn PersistentTerminalPort> {
    Arc::new(PersistentPtyManager::new())
}
