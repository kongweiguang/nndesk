//! Linux 开机自启（XDG Autostart `.desktop`）、`systemd --user` 单元生成与环境导入诊断，
//! 以及 X11/Wayland Portal 权限状态探针。
//!
//! 设计取舍：
//! - 自启配置渲染与适配器拆离至 `autostart.rs`；
//! - 图形会话环境诊断与权限评估拆离至 `permissions.rs`；
//! - Linux 原生 D-Bus / 文件系统探针拆离至 `linux_probe.rs`（仅 `target_os = "linux"` 编译）。
//!
//! @author kongweiguang

mod autostart;
#[cfg(target_os = "linux")]
mod linux_probe;
mod permissions;

pub use autostart::{
    LINUX_AUTOSTART_DESKTOP_FILENAME, LINUX_SYSTEMD_UNIT_FILENAME, LinuxAutoStart,
    classify_xdg_desktop_mode, escape_desktop_exec_arg, escape_systemd_exec_arg,
    linux_desktop_needs_reconcile, parse_desktop_exec_line, render_systemd_user_unit,
    render_xdg_autostart_desktop, systemd_user_unit_path, xdg_autostart_desktop_path,
};
#[cfg(target_os = "linux")]
pub use permissions::probe_status_notifier_watcher_available;
pub use permissions::{
    LINUX_SYSTEMD_IMPORT_ENV_COMMAND, LinuxDisplayEnvDiagnostic, LinuxDisplayEnvSnapshot,
    LinuxDisplaySessionKind, LinuxPermissionChecker, LinuxPermissionProbeSnapshot,
    diagnose_linux_systemd_user_env, evaluate_linux_permissions,
};

/// 读取非空环境变量并去除首尾空白。
pub(super) fn read_non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
}
