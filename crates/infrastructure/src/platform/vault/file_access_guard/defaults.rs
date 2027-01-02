//! 宿主机默认黑名单根目录、活动控制台身份探针与 `SYSTEM` 服务允许根收敛逻辑。
//!
//! 拆分自 `vault/file_access_guard/mod.rs`。
//!
//! @author kongweiguang

#[cfg(feature = "desktop")]
use std::fs;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(feature = "desktop")]
use super::paths::{
    canonical_compare_key, is_filesystem_root, is_key_within_root, validate_raw_path_syntax,
};
use super::types::ConsoleIdentityProbe;
#[cfg(feature = "desktop")]
use crate::platform::win_session::ActiveConsoleUserDirs;
use crate::paths::{DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME};

/// 收集默认绝对黑名单根目录：当前 `config_root`、NNDesk 已知配置根目录及平台系统敏感目录。
pub fn collect_default_forbidden_roots(config_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![config_root.to_path_buf()];
    if let Ok(default_layout) = DataDirLayout::resolve_default() {
        roots.push(default_layout.root().to_path_buf());
    }
    if let Ok(svc_layout) = DataDirLayout::resolve_windows_service_default() {
        roots.push(svc_layout.root().to_path_buf());
    }
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(RELEASE_DATA_DIR_NAME));
        roots.push(home.join(DEV_DATA_DIR_NAME));
    }
    if let Some(appdata) = dirs::config_dir() {
        roots.push(appdata.join("nnDesk"));
    }
    if let Some(local_data) = dirs::data_local_dir() {
        roots.push(local_data.join("nnDesk"));
    }
    #[cfg(windows)]
    {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let sys_drive = std::env::var_os("SystemDrive")
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "C:".to_owned());
        roots.push(sys_root);
        roots.push(PathBuf::from(format!(
            r"{sys_drive}\System Volume Information"
        )));
        roots.push(PathBuf::from(format!(r"{sys_drive}\Recovery")));
        roots.push(PathBuf::from(format!(
            r"{sys_drive}\Program Files\WindowsApps"
        )));
        if let Some(prog_data) = std::env::var_os("ProgramData") {
            roots.push(PathBuf::from(prog_data).join("nnDesk"));
        }
    }
    #[cfg(not(windows))]
    {
        for sensitive in [
            "/etc",
            "/private/etc",
            "/System",
            "/var/db",
            "/proc",
            "/sys",
            "/dev",
            "/boot",
        ] {
            roots.push(PathBuf::from(sensitive));
        }
    }
    roots
}

/// 生产环境默认活体身份探针；裁剪构建没有 Windows 会话模块时始终返回未知身份。
#[cfg(feature = "desktop")]
pub(super) fn default_console_identity_probe() -> ConsoleIdentityProbe {
    Arc::new(crate::platform::win_session::resolve_active_console_user_identity)
}

/// 裁剪构建无法证明控制台身份，因此绑定身份后必须保持 fail closed。
#[cfg(not(feature = "desktop"))]
pub(super) fn default_console_identity_probe() -> ConsoleIdentityProbe {
    Arc::new(|| None)
}

/// 从已验证用户快照构建唯一的服务态允许根规则：有效 Profile 优先，PUBLIC 仅在其存在时可追加。
#[cfg(feature = "desktop")]
pub(super) fn collect_system_service_allowed_roots(
    user_dirs: Option<&ActiveConsoleUserDirs>,
    public_dir: Option<&Path>,
    forbidden_keys: &[String],
) -> Vec<PathBuf> {
    let Some(profile) = user_dirs
        .and_then(|dirs| dirs.profile.as_deref())
        .and_then(|path| validate_system_service_allowed_root(path, forbidden_keys))
    else {
        return Vec::new();
    };
    let mut allowed = vec![profile];
    if let Some(public) =
        public_dir.and_then(|path| validate_system_service_allowed_root(path, forbidden_keys))
        && canonical_compare_key(&allowed[0]) != canonical_compare_key(&public)
    {
        allowed.push(public);
    }
    allowed
}

/// 校验单个服务态允许根，任何一环失败都丢弃候选，绝不盲信快照或 `%PUBLIC%` 环境变量。
#[cfg(feature = "desktop")]
fn validate_system_service_allowed_root(
    raw_path: &Path,
    forbidden_keys: &[String],
) -> Option<PathBuf> {
    if raw_path.as_os_str().is_empty() || raw_path.to_string_lossy().trim().is_empty() {
        return None;
    }
    validate_raw_path_syntax(raw_path).ok()?;
    let canonical = fs::canonicalize(raw_path).ok()?;
    if !canonical.is_dir() || is_filesystem_root(&canonical) {
        return None;
    }
    let key = canonical_compare_key(&canonical);
    let hits_forbidden = key.contains("/systemprofile/")
        || key.ends_with("/systemprofile")
        || forbidden_keys
            .iter()
            .any(|root| is_key_within_root(&key, root));
    (!hits_forbidden).then_some(canonical)
}
