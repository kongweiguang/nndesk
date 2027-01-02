//! 更新包隔离解压与产物结构安全校验。
//!
//! 拆分自 `staging.rs`，集中管理 PE/ELF 魔数检验、macOS `.app.tar.gz` 与 Unix `.tar.gz`
//! 隔离解压及符号链接拦截，避免单文件耦合下载流与文件系统安全扫描逻辑。
//!
//! @author kongweiguang

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    error::InfraError,
    updater::manifest::{UpdateArchiveFormat, VerifiedUpdateRelease},
};

use super::{ExtractedUpdatePayload, PreparedUpdatePayload};

/// 按发布产物格式完成最终结构安全校验或隔离解压，产出可直接交付安装器的 `PreparedUpdatePayload`。
pub fn prepare_update_payload(
    artifact_path: &Path,
    release: &VerifiedUpdateRelease,
    staging_dir: &Path,
) -> Result<PreparedUpdatePayload, InfraError> {
    match release.archive_format {
        UpdateArchiveFormat::WindowsSetupExe => {
            verify_file_magic(artifact_path, b"MZ", "Windows 安装程序 PE 头")?;
            Ok(PreparedUpdatePayload::WindowsInstaller {
                version: release.version.clone(),
                release_tag: release.release_tag.clone(),
                staging_dir: staging_dir.to_path_buf(),
                installer_path: artifact_path.to_path_buf(),
            })
        }
        UpdateArchiveFormat::LinuxAppImage => {
            verify_file_magic(artifact_path, b"\x7fELF", "Linux AppImage ELF 头")?;
            Ok(PreparedUpdatePayload::LinuxAppImage {
                version: release.version.clone(),
                release_tag: release.release_tag.clone(),
                staging_dir: staging_dir.to_path_buf(),
                appimage_path: artifact_path.to_path_buf(),
            })
        }
        UpdateArchiveFormat::MacosAppTarGz => {
            let app_bundle_path =
                extract_and_validate_macos_app_bundle(artifact_path, staging_dir)?;
            Ok(PreparedUpdatePayload::MacosAppBundle {
                version: release.version.clone(),
                release_tag: release.release_tag.clone(),
                staging_dir: staging_dir.to_path_buf(),
                app_bundle_path,
            })
        }
        UpdateArchiveFormat::TarGz => {
            let extracted = extract_and_validate_binaries(artifact_path, release, staging_dir)?;
            Ok(PreparedUpdatePayload::PortableBinaries(extracted))
        }
    }
}

/// 读取文件起始字节校验魔数（如 Windows PE `MZ` 或 Linux ELF `\x7fELF`），拦截异常产物文件。
fn verify_file_magic(path: &Path, expected_prefix: &[u8], label: &str) -> Result<(), InfraError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| InfraError::storage_io("stat_staged_artifact", error))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(InfraError::Update {
            reason: format!("更新包产物不是常规文件：{}", path.display()),
        });
    }
    let mut file = fs::File::open(path)
        .map_err(|error| InfraError::storage_io("open_staged_artifact", error))?;
    let mut header = vec![0u8; expected_prefix.len()];
    file.read_exact(&mut header)
        .map_err(|_| InfraError::Update {
            reason: format!("更新包内容过短，缺少合法 {label}"),
        })?;
    if header.as_slice() != expected_prefix {
        return Err(InfraError::Update {
            reason: format!("更新包文件头与预期 {label} 不匹配，已拒绝安装"),
        });
    }
    Ok(())
}

/// 将已校验的 macOS `.app.tar.gz` 隔离解压，禁止任何符号链接并核验 `nnDesk.app` 必需入口文件。
fn extract_and_validate_macos_app_bundle(
    archive_path: &Path,
    staging_dir: &Path,
) -> Result<PathBuf, InfraError> {
    let extract_dir = staging_dir.join("extracted");
    if extract_dir.exists() {
        fs::remove_dir_all(&extract_dir)
            .map_err(|error| InfraError::storage_io("clean_macos_extract_dir", error))?;
    }
    fs::create_dir_all(&extract_dir)
        .map_err(|error| InfraError::storage_io("create_macos_extract_dir", error))?;

    run_archive_extract(
        archive_path,
        UpdateArchiveFormat::MacosAppTarGz,
        &extract_dir,
    )?;
    reject_symlinks_recursive(&extract_dir)?;

    let mut top_apps = Vec::new();
    for entry in fs::read_dir(&extract_dir)
        .map_err(|error| InfraError::storage_io("read_macos_extract_dir", error))?
    {
        let entry =
            entry.map_err(|error| InfraError::storage_io("iter_macos_extract_dir", error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| InfraError::storage_io("stat_macos_top_entry", error))?;
        if meta.is_dir()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("nnDesk.app"))
        {
            top_apps.push(path);
        }
    }

    if top_apps.len() != 1 {
        return Err(InfraError::Update {
            reason: format!(
                "macOS 更新包顶层应包含唯一 nnDesk.app 目录，实际发现 {} 个",
                top_apps.len()
            ),
        });
    }
    let bundle = top_apps.remove(0);
    let plist = bundle.join("Contents/Info.plist");
    let main_bin = bundle.join("Contents/MacOS/nnDesk");
    if !plist.is_file() || !main_bin.is_file() {
        return Err(InfraError::Update {
            reason: "macOS 更新包内的 nnDesk.app 缺少 Contents/Info.plist 或 Contents/MacOS/nnDesk"
                .to_owned(),
        });
    }
    Ok(bundle)
}

/// 递归扫描目录树，发现任何符号链接立即拒绝以防路径穿越与越权覆盖。
fn reject_symlinks_recursive(dir: &Path) -> Result<(), InfraError> {
    for entry in
        fs::read_dir(dir).map_err(|error| InfraError::storage_io("read_extracted_dir", error))?
    {
        let entry = entry.map_err(|error| InfraError::storage_io("iter_extracted_dir", error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| InfraError::storage_io("stat_extracted_entry", error))?;
        if meta.file_type().is_symlink() {
            return Err(InfraError::Update {
                reason: format!("更新包包含不允许的符号链接：{}", path.display()),
            });
        }
        if meta.is_dir() {
            reject_symlinks_recursive(&path)?;
        }
    }
    Ok(())
}

/// 将已通过 SHA-256 校验的 Unix 便携发布归档（`.tar.gz`）解压到全新子目录，严禁符号链接并精确定位目标二进制。
///
/// 约束：Windows 已彻底废弃便携包更新路径，传入 `windows-*` 平台键直接拒绝。
pub fn extract_and_validate_binaries(
    archive_path: &Path,
    release: &VerifiedUpdateRelease,
    staging_dir: &Path,
) -> Result<ExtractedUpdatePayload, InfraError> {
    if release.platform_key.starts_with("windows-") {
        return Err(InfraError::Update {
            reason: "Windows 平台已统一为管理员安装版，不支持便携压缩包更新".to_owned(),
        });
    }

    let extract_dir = staging_dir.join("extracted");
    if extract_dir.exists() {
        fs::remove_dir_all(&extract_dir)
            .map_err(|error| InfraError::storage_io("clean_extract_dir", error))?;
    }
    fs::create_dir_all(&extract_dir)
        .map_err(|error| InfraError::storage_io("create_extract_dir", error))?;

    run_archive_extract(archive_path, release.archive_format, &extract_dir)?;

    let (desktop_name, host_name) = ("nndesk-desktop", "nndesk-host");

    let mut desktop_binary = None;
    let mut host_binary = None;
    scan_extracted_tree(
        &extract_dir,
        desktop_name,
        host_name,
        &mut desktop_binary,
        &mut host_binary,
    )?;

    let desktop_binary = desktop_binary.ok_or_else(|| InfraError::Update {
        reason: format!("更新包内未找到主程序可执行文件：{desktop_name}"),
    })?;

    Ok(ExtractedUpdatePayload {
        version: release.version.clone(),
        release_tag: release.release_tag.clone(),
        staging_dir: staging_dir.to_path_buf(),
        desktop_binary,
        host_binary,
    })
}

/// 调用 `tar -xzf` 解压已校验的 Unix `.tar.gz` / macOS `.app.tar.gz` 更新包。
fn run_archive_extract(
    archive_path: &Path,
    format: UpdateArchiveFormat,
    extract_dir: &Path,
) -> Result<(), InfraError> {
    let output = match format {
        UpdateArchiveFormat::TarGz | UpdateArchiveFormat::MacosAppTarGz => Command::new("tar")
            .arg("-xzf")
            .arg(archive_path)
            .arg("-C")
            .arg(extract_dir)
            .output(),
        UpdateArchiveFormat::WindowsSetupExe | UpdateArchiveFormat::LinuxAppImage => {
            return Err(InfraError::Update {
                reason: "单文件安装包格式无需归档解压".to_owned(),
            });
        }
    }
    .map_err(|error| InfraError::Update {
        reason: format!("启动归档解压工具失败：{error}"),
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(InfraError::Update {
            reason: format!(
                "解压更新包失败（退出码 {:?}）：{stderr}",
                output.status.code()
            ),
        });
    }
    Ok(())
}

/// 递归扫描解压目录：发现任何符号链接立即拒绝，并定位普通常规主程序与可选 host 二进制。
fn scan_extracted_tree(
    dir: &Path,
    desktop_name: &str,
    host_name: &str,
    desktop_binary: &mut Option<PathBuf>,
    host_binary: &mut Option<PathBuf>,
) -> Result<(), InfraError> {
    let entries = fs::read_dir(dir)
        .map_err(|error| InfraError::storage_io("read_extracted_update_dir", error))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| InfraError::storage_io("iter_extracted_update_dir", error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| InfraError::storage_io("stat_extracted_entry", error))?;
        if meta.file_type().is_symlink() {
            return Err(InfraError::Update {
                reason: format!("更新包包含不允许的符号链接：{}", path.display()),
            });
        }
        if meta.is_dir() {
            scan_extracted_tree(&path, desktop_name, host_name, desktop_binary, host_binary)?;
        } else if meta.is_file() {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.eq_ignore_ascii_case(desktop_name) && desktop_binary.is_none() {
                *desktop_binary = Some(path);
            } else if name.eq_ignore_ascii_case(host_name) && host_binary.is_none() {
                *host_binary = Some(path);
            }
        }
    }
    Ok(())
}
