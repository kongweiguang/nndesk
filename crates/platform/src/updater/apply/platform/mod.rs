//! 跨平台更新载荷应用门面。
//!
//! @author kongweiguang

mod unix;
mod windows;

#[cfg(not(windows))]
use std::path::{Path, PathBuf};

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) use unix::apply_linux_appimage_and_relaunch;
#[cfg(target_os = "macos")]
pub(super) use unix::apply_macos_app_bundle_and_relaunch;
#[cfg(not(windows))]
pub(super) use unix::apply_unix_portable_in_place_and_relaunch;
pub use unix::unix_relaunch_wait_script;
#[cfg(windows)]
pub(crate) use windows::spawn_windows_update_helper;
pub use windows::{
    LAST_UPDATE_ERROR_FILE_NAME, LastUpdateFailure, take_last_update_failure,
    take_last_update_failure_notice,
};

/// 构造目标文件或目录的同父级 `.old` 备份路径。
#[cfg(not(windows))]
pub(super) fn old_backup_path(target_path: &Path) -> PathBuf {
    let mut os = target_path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}
