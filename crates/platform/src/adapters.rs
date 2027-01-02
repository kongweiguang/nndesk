//! 跨平台适配器构造工厂、无中毒互斥锁与 Win32 宽字符/自启动参数共用助手。
//!
//! 设计原因与约束：
//! - 将 6 个跨平台端口工厂与公共底层助手自原 `src/platform/mod.rs` 收敛为独立模块，
//!   使 `crates/platform/src/` 去除冗余 `platform/` 中间层，每个能力目录直接平铺在 crate 根；
//! - `lock_unpoisoned` 在引入 `parking_lot` 前统一恢复中毒守卫，杜绝单线程异常引发跨会话级联 panic。
//!
//! @author kongweiguang

use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

#[cfg(feature = "desktop")]
use nndesk_core::ports::system::AutoStartMode;
#[cfg(feature = "desktop")]
use nndesk_core::ports::terminal::PersistentTerminalPort;
use nndesk_core::ports::{
    audio::AudioEndpointPort,
    system::{AutoStartPort, HostPowerControlPort, PlatformPermissionPort, SleepInhibitPort},
};

#[cfg(not(all(
    feature = "desktop",
    any(windows, target_os = "macos", target_os = "linux")
)))]
use crate::unsupported::UnsupportedHostPlatformAdapter;

/// 无中毒级联恐慌的同步互斥锁获取助手。
///
/// 设计原因：当前工作区 `Cargo.toml` 由独立轨道维护，`nndesk-platform` 暂未引入 `parking_lot`；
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

/// 按当前目标操作系统与特性门控构造统一的宿主机电源与安全控制端口适配器。
pub fn create_host_power_control() -> Arc<dyn HostPowerControlPort> {
    #[cfg(all(feature = "desktop", windows))]
    {
        Arc::new(crate::power::win_power::SystemControlAdapter::system())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(crate::power::MacPowerControl::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(crate::power::LinuxPowerControl::new())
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
        Arc::new(crate::power::win_power::WindowsAutoStart::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(crate::service_ipc::MacAutoStart::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(crate::service_ipc::LinuxAutoStart::new())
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
        Arc::new(crate::power::win_power::WindowsSleepInhibitor::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(crate::power::MacSleepInhibitor::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(crate::power::LinuxSleepInhibitor::new())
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
        Arc::new(crate::power::win_power::WindowsPermissionChecker::new())
    }
    #[cfg(all(feature = "desktop", target_os = "macos"))]
    {
        Arc::new(crate::service_ipc::MacPermissionChecker::new())
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    {
        Arc::new(crate::service_ipc::LinuxPermissionChecker::new())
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
        Arc::new(
            crate::power::win_audio_endpoint::WindowsAudioEndpointManager::new(
                crate::power::win_audio_endpoint::audio_endpoint_state_path(config_root),
            ),
        )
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
    Arc::new(crate::terminal_pty::PersistentPtyManager::new())
}
