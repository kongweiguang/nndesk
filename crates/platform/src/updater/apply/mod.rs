//! 跨平台更新安装分发入口、历史残留回收与安全打开 Release 页面。
//!
//! 全部底层文件清理与外部链接打开已委托 `kong-updater-apply` 与 `kong-desktop-platform`；
//! Windows 升级交接独立无界面 `nndesk-update-helper.exe` 执行，彻底淘汰 PowerShell PID 脚本。
//!
//! @author kongweiguang

pub mod platform;

use std::path::Path;

use kong_desktop_platform::open_external_url_safe;
use kong_updater_apply::cleanup_stale_update_artifacts;

use crate::{
    error::InfraError,
    updater::{
        install_kind::{CurrentInstallKind, is_dir_writable},
        payload::{ExtractedUpdatePayload, PreparedUpdatePayload},
    },
};

pub use platform::unix_relaunch_wait_script;

/// 清理历史更新遗留的 `.old`、`.stale/*.old`、`staging/` 与 `apply/` 目录。
pub fn cleanup_stale_update_files(updates_root: &Path, current_exe: Option<&Path>) {
    cleanup_stale_update_artifacts(updates_root, current_exe);
}

/// 检测目标可执行文件所在目录是否允许当前用户写入。
pub fn is_install_dir_writable(exe_path: &Path) -> bool {
    exe_path.parent().is_some_and(is_dir_writable)
}

/// 按已校验更新载荷与当前安装形态执行对应升级替换与新版重启。
pub fn apply_prepared_update_and_relaunch(
    payload: &PreparedUpdatePayload,
    current_exe: &Path,
    install_kind: &CurrentInstallKind,
    updates_root: &Path,
) -> Result<(), InfraError> {
    if let CurrentInstallKind::ManualOnly { reason } = install_kind {
        return Err(InfraError::Update {
            reason: reason.clone(),
        });
    }

    match payload {
        PreparedUpdatePayload::WindowsInstaller {
            version,
            installer_path,
            staging_dir,
            signed_envelope,
            artifact_url,
            artifact_size,
            artifact_sha256,
            ..
        } => {
            #[cfg(windows)]
            {
                let target_install_dir = match install_kind {
                    CurrentInstallKind::WindowsInnoMachine { install_dir } => {
                        Some(install_dir.as_path())
                    }
                    CurrentInstallKind::WindowsInnoLegacyUser { .. } => None,
                    _ => {
                        return Err(InfraError::Update {
                            reason: "unsupported install kind for Windows installer".to_owned(),
                        });
                    }
                };
                platform::spawn_windows_update_helper(
                    version,
                    installer_path,
                    staging_dir,
                    signed_envelope,
                    artifact_url,
                    *artifact_size,
                    artifact_sha256,
                    current_exe,
                    target_install_dir,
                    updates_root,
                )
            }
            #[cfg(not(windows))]
            {
                let _ = (
                    version,
                    installer_path,
                    staging_dir,
                    signed_envelope,
                    artifact_url,
                    artifact_size,
                    artifact_sha256,
                    current_exe,
                    updates_root,
                );
                Err(InfraError::Update {
                    reason: "Windows installer is unsupported on this platform".to_owned(),
                })
            }
        }
        PreparedUpdatePayload::MacosAppBundle {
            app_bundle_path,
            staging_dir,
            ..
        } => {
            #[cfg(target_os = "macos")]
            {
                let CurrentInstallKind::MacosAppBundle { bundle_path } = install_kind else {
                    return Err(InfraError::Update {
                        reason: "current installation is not a macOS .app bundle".to_owned(),
                    });
                };
                platform::apply_macos_app_bundle_and_relaunch(
                    app_bundle_path,
                    staging_dir,
                    bundle_path,
                )
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (app_bundle_path, staging_dir);
                Err(InfraError::Update {
                    reason: "macOS .app update is unsupported on this platform".to_owned(),
                })
            }
        }
        PreparedUpdatePayload::LinuxAppImage {
            appimage_path,
            staging_dir,
            ..
        } => {
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let CurrentInstallKind::LinuxAppImage {
                    appimage_path: target_appimage,
                } = install_kind
                else {
                    return Err(InfraError::Update {
                        reason: "current installation is not a Linux AppImage".to_owned(),
                    });
                };
                platform::apply_linux_appimage_and_relaunch(
                    appimage_path,
                    staging_dir,
                    target_appimage,
                )
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            {
                let _ = (appimage_path, staging_dir);
                Err(InfraError::Update {
                    reason: "Linux AppImage update is unsupported on this platform".to_owned(),
                })
            }
        }
        PreparedUpdatePayload::PortableBinaries(extracted) => {
            #[cfg(windows)]
            {
                let _ = extracted;
                Err(InfraError::Update {
                    reason: "Windows portable self-update is unsupported".to_owned(),
                })
            }
            #[cfg(not(windows))]
            {
                apply_extracted_update_and_relaunch(extracted, current_exe, updates_root)
            }
        }
    }
}

/// 将已校验解压的便携二进制载荷应用到当前可执行文件目录并拉起新版进程（仅 Unix）。
pub fn apply_extracted_update_and_relaunch(
    payload: &ExtractedUpdatePayload,
    current_exe: &Path,
    updates_root: &Path,
) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        let _ = (payload, current_exe, updates_root);
        Err(InfraError::Update {
            reason: "Windows portable self-update is unsupported".to_owned(),
        })
    }
    #[cfg(not(windows))]
    {
        let _ = updates_root;
        let exe_meta = std::fs::symlink_metadata(current_exe)
            .map_err(|error| InfraError::storage_io("stat_current_exe", error))?;
        if exe_meta.file_type().is_symlink() || !exe_meta.is_file() {
            return Err(InfraError::Update {
                reason: "current executable is not a regular file".to_owned(),
            });
        }
        if !is_install_dir_writable(current_exe) {
            return Err(InfraError::Update {
                reason: "current installation directory is not writable".to_owned(),
            });
        }
        platform::apply_unix_portable_in_place_and_relaunch(payload, current_exe)
    }
}

/// 在系统默认浏览器中安全打开受信任的 HTTPS 链接（委托 `kong_desktop_platform::open_external_url_safe`）。
pub fn open_url_in_browser(url: &str) -> Result<(), InfraError> {
    if !url.starts_with("https://") {
        return Err(InfraError::Update {
            reason: "refusing to open non-HTTPS URL".to_owned(),
        });
    }
    open_external_url_safe(url).map_err(|error| InfraError::Update {
        reason: error.to_string(),
    })
}
