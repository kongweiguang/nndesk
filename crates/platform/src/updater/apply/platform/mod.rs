//! 跨平台更新载荷应用门面：将 Windows 提权协调（`windows.rs`）与 Unix 原子替换（`unix.rs`）组织为标准子模块。
//!
//! @author kongweiguang

mod unix;
mod windows;

use std::path::{Path, PathBuf};

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) use unix::apply_linux_appimage_and_relaunch;
#[cfg(target_os = "macos")]
pub(super) use unix::apply_macos_app_bundle_and_relaunch;
#[cfg(not(windows))]
pub(super) use unix::apply_unix_portable_in_place_and_relaunch;
pub use unix::unix_relaunch_wait_script;
#[cfg(windows)]
pub(super) use windows::spawn_windows_installer_helper;
pub use windows::{
    LAST_UPDATE_ERROR_FILE_NAME, extract_inno_install_log_failure_detail,
    render_windows_installer_script, render_windows_installer_script_with_ack,
    take_last_update_failure_notice,
};
#[cfg(windows)]
pub use windows::{spawn_windows_installer_helper_for_pid, spawn_windows_powershell_apply_script};

/// 构造目标文件或目录的同父级 `.old` 备份路径。
pub(super) fn old_backup_path(target_path: &Path) -> PathBuf {
    let mut os = target_path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}
