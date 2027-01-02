//! 运行态安装形态探测：复用 `kong_desktop_platform` 的原生注册表与命名互斥体原语
//! （消除重复 `RegGetValueW` / `CreateMutexW` FFI 及黑框风险）。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use kong_core::strip_verbatim_prefix;
use kong_desktop_platform::{RegistryHive, WindowsNamedMutex, read_windows_registry_sz};
use uuid::Uuid;

/// NNDesk Windows 管理员 Inno Setup 固定 AppId（与 `resources/windows/nndesk.iss` 严格一致）。
pub const WINDOWS_INNO_APP_ID: &str = "{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}";

/// NNDesk Windows 管理员 Inno Setup `AppMutex` 命名互斥体（与 `resources/windows/nndesk.iss` 严格一致）。
pub const WINDOWS_INNO_APP_MUTEX: &str = r"Global\nnDesk_Running_Mutex";

/// NNDesk Windows Inno Setup 卸载注册表子键（正式版位于 `HKLM`，历史每用户版位于 `HKCU`）。
pub const WINDOWS_INNO_UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}_is1";

/// Windows 安装器运行互斥体 RAII 守卫（委托 `kong_desktop_platform::WindowsNamedMutex`）。
#[derive(Debug)]
pub struct WindowsAppMutexGuard(
    #[allow(dead_code, reason = "RAII guard keeps OS named mutex alive until drop")]
    WindowsNamedMutex,
);

/// 持有与 `resources/windows/nndesk.iss` `AppMutex` 一致的全局命名互斥体。
pub fn acquire_windows_installer_app_mutex() -> Option<WindowsAppMutexGuard> {
    if !cfg!(windows) {
        return None;
    }
    WindowsNamedMutex::acquire(WINDOWS_INNO_APP_MUTEX)
        .ok()
        .map(WindowsAppMutexGuard)
}

/// 当前运行中的 NNDesk 安装形态，用于选择应用内升级策略或只读手动提示。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CurrentInstallKind {
    WindowsInnoMachine { install_dir: PathBuf },
    WindowsInnoLegacyUser { install_dir: PathBuf },
    MacosAppBundle { bundle_path: PathBuf },
    LinuxAppImage { appimage_path: PathBuf },
    Portable { install_dir: PathBuf },
    ManualOnly { reason: String },
}

impl CurrentInstallKind {
    /// 返回当前安装形态是否允许应用内下载并触发安装/升级流程。
    pub fn can_self_install(&self) -> bool {
        !matches!(self, Self::ManualOnly { .. })
    }

    /// 当仅支持手动升级时返回可读原因。
    pub fn manual_update_reason(&self) -> Option<&str> {
        match self {
            Self::ManualOnly { reason } => Some(reason.as_str()),
            _ => None,
        }
    }
}

/// 探测当前进程的实际安装形态。
pub fn detect_current_install_kind() -> CurrentInstallKind {
    let Ok(current_exe) = std::env::current_exe() else {
        return CurrentInstallKind::ManualOnly {
            reason: "无法解析当前程序路径，请前往 GitHub Releases 手动下载新版本".to_owned(),
        };
    };

    #[cfg(windows)]
    {
        let machine_dir = read_windows_registry_sz(
            RegistryHive::Hklm,
            WINDOWS_INNO_UNINSTALL_SUBKEY,
            "InstallLocation",
        )
        .ok()
        .flatten()
        .map(PathBuf::from);
        let legacy_user_dir = read_windows_registry_sz(
            RegistryHive::Hkcu,
            WINDOWS_INNO_UNINSTALL_SUBKEY,
            "InstallLocation",
        )
        .ok()
        .flatten()
        .map(PathBuf::from);
        detect_windows_install_kind(
            &current_exe,
            machine_dir.as_deref(),
            legacy_user_dir.as_deref(),
        )
    }
    #[cfg(target_os = "macos")]
    {
        detect_macos_install_kind(&current_exe)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = (RegistryHive::Hklm, read_windows_registry_sz);
        let appimage_env = std::env::var_os("APPIMAGE").map(PathBuf::from);
        detect_linux_install_kind(&current_exe, appimage_env.as_deref())
    }
}

/// 测试指定目录是否允许当前用户创建与删除常规文件。
pub fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".nndesk-write-probe-{}", Uuid::new_v4()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 依据 `current_exe` 与 `HKLM`/`HKCU` 登记目录判定 Windows 安装形态。
pub fn detect_windows_install_kind(
    current_exe: &Path,
    machine_install_dir: Option<&Path>,
    legacy_user_install_dir: Option<&Path>,
) -> CurrentInstallKind {
    if current_exe.parent().is_none() {
        return CurrentInstallKind::ManualOnly {
            reason: "无法解析当前程序所在目录，请前往 GitHub Releases 手动更新".to_owned(),
        };
    }

    if let Some(reg_dir) = machine_install_dir
        && windows_installed_binary_matches(current_exe, reg_dir)
    {
        let resolved_dir = fs::canonicalize(reg_dir).unwrap_or_else(|_| reg_dir.to_path_buf());
        return CurrentInstallKind::WindowsInnoMachine {
            install_dir: strip_verbatim_prefix(&resolved_dir),
        };
    }

    if let Some(reg_dir) = legacy_user_install_dir
        && windows_installed_binary_matches(current_exe, reg_dir)
    {
        let resolved_dir = fs::canonicalize(reg_dir).unwrap_or_else(|_| reg_dir.to_path_buf());
        return CurrentInstallKind::WindowsInnoLegacyUser {
            install_dir: strip_verbatim_prefix(&resolved_dir),
        };
    }

    CurrentInstallKind::ManualOnly {
        reason: "当前为开发或未安装运行态，请运行官方安装程序安装或升级".to_owned(),
    }
}

/// 依据 `current_exe` 判定 macOS `.app` Bundle 安装态、只读 DMG 卷或裸二进制态。
pub fn detect_macos_install_kind(current_exe: &Path) -> CurrentInstallKind {
    if let Some(bundle_path) = resolve_macos_app_bundle_path(current_exe) {
        let Some(parent) = bundle_path.parent() else {
            return CurrentInstallKind::ManualOnly {
                reason: "无法解析应用所在父目录，请前往 GitHub Releases 下载 DMG 手动更新"
                    .to_owned(),
            };
        };
        if is_dir_writable(parent) {
            return CurrentInstallKind::MacosAppBundle { bundle_path };
        }
        return CurrentInstallKind::ManualOnly {
            reason:
                "当前 nnDesk 运行在只读磁盘映像或无写入权限的目录中，请先拖入“应用程序”后再更新，或前往发布页下载 DMG"
                    .to_owned(),
        };
    }

    match current_exe.parent() {
        Some(parent) if is_dir_writable(parent) => CurrentInstallKind::Portable {
            install_dir: parent.to_path_buf(),
        },
        _ => CurrentInstallKind::ManualOnly {
            reason: "当前程序目录无写入权限，请前往 GitHub Releases 下载 DMG 手动更新".to_owned(),
        },
    }
}

/// 依据 `current_exe` 与 `APPIMAGE` 环境变量判定 Linux `AppImage`、系统包管理器（`.deb`）或便携态。
pub fn detect_linux_install_kind(
    current_exe: &Path,
    appimage_env: Option<&Path>,
) -> CurrentInstallKind {
    if let Some(appimage_path) = appimage_env.filter(|path| !path.as_os_str().is_empty()) {
        let Ok(meta) = fs::symlink_metadata(appimage_path) else {
            return CurrentInstallKind::ManualOnly {
                reason: "当前 AppImage 文件路径无效，请前往 GitHub Releases 手动下载新版本"
                    .to_owned(),
            };
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return CurrentInstallKind::ManualOnly {
                reason: "当前 AppImage 路径不是可替换的常规文件，请前往 GitHub Releases 手动更新"
                    .to_owned(),
            };
        }
        let Some(parent) = appimage_path.parent() else {
            return CurrentInstallKind::ManualOnly {
                reason: "无法解析 AppImage 所在目录，请前往 GitHub Releases 手动更新".to_owned(),
            };
        };
        if is_dir_writable(parent) {
            return CurrentInstallKind::LinuxAppImage {
                appimage_path: appimage_path.to_path_buf(),
            };
        }
        return CurrentInstallKind::ManualOnly {
            reason: "当前 AppImage 所在目录无写入权限，请将其移至用户目录或前往发布页手动更新"
                .to_owned(),
        };
    }

    if is_linux_system_managed_path(current_exe) {
        return CurrentInstallKind::ManualOnly {
            reason: "当前版本由系统包管理器（DEB）安装，请前往 GitHub Releases 下载新版安装包升级"
                .to_owned(),
        };
    }

    match current_exe.parent() {
        Some(parent) if is_dir_writable(parent) => CurrentInstallKind::Portable {
            install_dir: parent.to_path_buf(),
        },
        _ => CurrentInstallKind::ManualOnly {
            reason: "当前程序目录无写入权限，请前往 GitHub Releases 手动下载新版本".to_owned(),
        },
    }
}

/// 从 `current_exe` 向上解析 macOS `<App>.app` 根目录。
pub fn resolve_macos_app_bundle_path(current_exe: &Path) -> Option<PathBuf> {
    let macos_dir = current_exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    let bundle_name = bundle_dir.file_name()?.to_str()?;
    bundle_name
        .to_ascii_lowercase()
        .ends_with(".app")
        .then(|| bundle_dir.to_path_buf())
}

/// 判断 Linux 可执行路径是否位于系统包管理器托管目录。
pub fn is_linux_system_managed_path(executable: &Path) -> bool {
    const SYSTEM_PREFIXES: &[&str] = &["/usr", "/bin", "/sbin", "/opt", "/lib", "/lib64"];
    SYSTEM_PREFIXES
        .iter()
        .any(|prefix| executable.starts_with(Path::new(prefix)))
}

fn windows_installed_binary_matches(executable: &Path, registered_dir: &Path) -> bool {
    let is_nndesk_exe = executable
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("nnDesk.exe"));
    if !is_nndesk_exe {
        return false;
    }
    let Some(parent) = executable.parent() else {
        return false;
    };
    let Ok(actual_dir) = fs::canonicalize(parent) else {
        return false;
    };
    let Ok(expected_dir) = fs::canonicalize(registered_dir) else {
        return false;
    };
    actual_dir == expected_dir
}
