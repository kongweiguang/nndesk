//! 跨平台更新安装、原子二进制替换重启、陈旧 `.old`/暂存目录回收与安全打开 Release 页面。
//!
//! 设计取舍：
//! - Windows 无法直接覆盖正在运行的可执行文件，因此通过独立脱离子进程（PowerShell 脚本）等待当前真实 PID
//!   退出后再执行“重命名旧文件为 `.old` → 移入新文件 → 失败回滚 → 拉起新版”，并由主程序自行调用优雅退出；
//! - macOS / Linux 支持原地重命名正在运行的可执行文件，直接做原子替换并在成功后拉起新版进程；
//! - 所有清理逻辑均跳过符号链接，只清理本更新器目录与同目录 `.old` 常规文件。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use uuid::Uuid;

use crate::{error::InfraError, updater::staging::ExtractedUpdatePayload};

/// 启动时清理历史更新遗留的 `.old` 备份二进制及已过期的暂存/脚本目录。
pub fn cleanup_stale_update_files(updates_root: &Path, current_exe: Option<&Path>) {
    if let Some(exe_path) = current_exe {
        cleanup_old_sibling_binary(exe_path);
        if let Some(parent) = exe_path.parent() {
            let host_name = if cfg!(windows) {
                "nndesk-host.exe"
            } else {
                "nndesk-host"
            };
            cleanup_old_sibling_binary(&parent.join(host_name));
        }
    }

    for sub in ["staging", "apply"] {
        let dir = updates_root.join(sub);
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.file_type().is_symlink() && meta.is_dir() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// 检测目标可执行文件所在目录是否允许当前用户写入（避免只读挂载目录在安装中途失败）。
pub fn is_install_dir_writable(exe_path: &Path) -> bool {
    let Some(parent) = exe_path.parent() else {
        return false;
    };
    let probe = parent.join(format!(".nndesk-write-probe-{}", Uuid::new_v4()));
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

/// 将已校验解压的二进制载荷应用到当前可执行文件目录并拉起新版进程；返回 `Ok(())` 后调用方应立即优雅退出。
pub fn apply_extracted_update_and_relaunch(
    payload: &ExtractedUpdatePayload,
    current_exe: &Path,
    updates_root: &Path,
) -> Result<(), InfraError> {
    let exe_meta = fs::symlink_metadata(current_exe)
        .map_err(|error| InfraError::storage_io("stat_current_exe", error))?;
    if exe_meta.file_type().is_symlink() || !exe_meta.is_file() {
        return Err(InfraError::Update {
            reason: "当前程序路径不是可替换的常规文件，请前往发布页手动更新".to_owned(),
        });
    }
    if !is_install_dir_writable(current_exe) {
        return Err(InfraError::Update {
            reason: "当前程序安装目录无写入权限，请以合适权限运行或前往发布页手动替换".to_owned(),
        });
    }

    #[cfg(windows)]
    {
        spawn_windows_apply_helper(payload, current_exe, updates_root)
    }
    #[cfg(not(windows))]
    {
        let _ = updates_root;
        apply_unix_in_place_and_relaunch(payload, current_exe)
    }
}

/// 在系统默认浏览器中安全打开受信任的 HTTPS 发布页 URL（拒绝非 `https://` 协议）。
pub fn open_url_in_browser(url: &str) -> Result<(), InfraError> {
    if !url.starts_with("https://") {
        return Err(InfraError::Update {
            reason: "拒绝打开非 HTTPS 协议链接".to_owned(),
        });
    }

    #[cfg(windows)]
    let status = Command::new("cmd").args(["/C", "start", "", url]).status();
    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(url).status();
    #[cfg(all(unix, not(target_os = "macos")))]
    let status = Command::new("xdg-open").arg(url).status();

    let status = status.map_err(|error| InfraError::Update {
        reason: format!("启动系统浏览器失败：{error}"),
    })?;
    if !status.success() {
        return Err(InfraError::Update {
            reason: format!("系统浏览器返回非零退出码：{:?}", status.code()),
        });
    }
    Ok(())
}

/// 仅删除与指定可执行文件同名的 `.old` 常规备份文件，绝不跟随符号链接。
fn cleanup_old_sibling_binary(binary_path: &Path) {
    let backup = old_backup_path(binary_path);
    let Ok(meta) = fs::symlink_metadata(&backup) else {
        return;
    };
    if !meta.file_type().is_symlink() && meta.is_file() {
        let _ = fs::remove_file(&backup);
    }
}

/// 构造可执行文件的同目录 `.old` 备份路径。
fn old_backup_path(binary_path: &Path) -> PathBuf {
    let mut os = binary_path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

/// Windows 平台写出并拉起独立 PowerShell 替换脚本：等待当前 PID 退出 → 原子替换 → 启动新版。
#[cfg(windows)]
fn spawn_windows_apply_helper(
    payload: &ExtractedUpdatePayload,
    current_exe: &Path,
    updates_root: &Path,
) -> Result<(), InfraError> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    let apply_dir = updates_root.join("apply");
    fs::create_dir_all(&apply_dir)
        .map_err(|error| InfraError::storage_io("create_update_apply_dir", error))?;

    let pid = std::process::id();
    let script_path = apply_dir.join(format!("apply-{pid}-{}.ps1", Uuid::new_v4()));
    let target_exe = escape_ps(&current_exe.to_string_lossy());
    let staged_exe = escape_ps(&payload.desktop_binary.to_string_lossy());
    let staging_dir = escape_ps(&payload.staging_dir.to_string_lossy());
    let target_host = current_exe
        .parent()
        .map(|p| escape_ps(&p.join("nndesk-host.exe").to_string_lossy()))
        .unwrap_or_default();
    let staged_host = payload
        .host_binary
        .as_ref()
        .map(|p| escape_ps(&p.to_string_lossy()))
        .unwrap_or_default();

    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
$targetPid = {pid}
$targetExe = '{target_exe}'
$stagedExe = '{staged_exe}'
$targetHost = '{target_host}'
$stagedHost = '{staged_host}'
$stagingDir = '{staging_dir}'
$backupExe = "$targetExe.old"

for ($i = 0; $i -lt 150; $i++) {{
    if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 200
}}

if (Test-Path -LiteralPath $backupExe) {{
    Remove-Item -LiteralPath $backupExe -Force -ErrorAction SilentlyContinue
}}

$movedOld = $false
for ($attempt = 0; $attempt -lt 25; $attempt++) {{
    try {{
        Move-Item -LiteralPath $targetExe -Destination $backupExe -Force
        $movedOld = $true
        break
    }} catch {{
        Start-Sleep -Milliseconds 200
    }}
}}
if (-not $movedOld) {{
    exit 1
}}

try {{
    Move-Item -LiteralPath $stagedExe -Destination $targetExe -Force
}} catch {{
    if (Test-Path -LiteralPath $backupExe) {{
        Move-Item -LiteralPath $backupExe -Destination $targetExe -Force -ErrorAction SilentlyContinue
    }}
    exit 1
}}

if (-not [string]::IsNullOrWhiteSpace($stagedHost) -and (Test-Path -LiteralPath $stagedHost)) {{
    try {{
        $backupHost = "$targetHost.old"
        if (Test-Path -LiteralPath $backupHost) {{
            Remove-Item -LiteralPath $backupHost -Force -ErrorAction SilentlyContinue
        }}
        if (Test-Path -LiteralPath $targetHost) {{
            Move-Item -LiteralPath $targetHost -Destination $backupHost -Force
        }}
        Move-Item -LiteralPath $stagedHost -Destination $targetHost -Force
    }} catch {{
        # 若无头系统服务正在占用 nndesk-host.exe，保留现有服务程序，不影响主客户端升级重启。
    }}
}}

Start-Process -FilePath $targetExe
Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#
    );

    fs::write(&script_path, script.as_bytes())
        .map_err(|error| InfraError::storage_io("write_windows_update_script", error))?;

    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map_err(|error| InfraError::Update {
            reason: format!("启动 Windows 更新替换进程失败：{error}"),
        })?;

    Ok(())
}

/// macOS / Linux 原地原子替换二进制并拉起新版进程（失败时自动回滚至 `.old`）。
#[cfg(not(windows))]
fn apply_unix_in_place_and_relaunch(
    payload: &ExtractedUpdatePayload,
    current_exe: &Path,
) -> Result<(), InfraError> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(&payload.desktop_binary, fs::Permissions::from_mode(0o755))
        .map_err(|error| InfraError::storage_io("chmod_staged_desktop", error))?;
    if let Some(host_src) = &payload.host_binary {
        let _ = fs::set_permissions(host_src, fs::Permissions::from_mode(0o755));
    }

    let backup = old_backup_path(current_exe);
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }

    // 同目录准备临时新文件，确保 rename 同文件系统原子生效。
    let parent = current_exe.parent().ok_or_else(|| InfraError::Update {
        reason: "无法解析当前程序父目录".to_owned(),
    })?;
    let incoming = parent.join(format!(".nndesk-incoming-{}", Uuid::new_v4()));
    fs::copy(&payload.desktop_binary, &incoming)
        .map_err(|error| InfraError::storage_io("copy_staged_desktop", error))?;
    fs::set_permissions(&incoming, fs::Permissions::from_mode(0o755))
        .map_err(|error| InfraError::storage_io("chmod_incoming_desktop", error))?;

    fs::rename(current_exe, &backup)
        .map_err(|error| InfraError::storage_io("backup_current_desktop", error))?;
    if let Err(error) = fs::rename(&incoming, current_exe) {
        let _ = fs::rename(&backup, current_exe);
        let _ = fs::remove_file(&incoming);
        return Err(InfraError::storage_io("replace_current_desktop", error));
    }

    if let Some(host_src) = &payload.host_binary {
        let host_dst = parent.join("nndesk-host");
        let host_tmp = parent.join(format!(".nndesk-host-incoming-{}", Uuid::new_v4()));
        if fs::copy(host_src, &host_tmp).is_ok()
            && fs::set_permissions(&host_tmp, fs::Permissions::from_mode(0o755)).is_ok()
        {
            let host_backup = old_backup_path(&host_dst);
            let _ = fs::remove_file(&host_backup);
            if host_dst.exists() {
                let _ = fs::rename(&host_dst, &host_backup);
            }
            if fs::rename(&host_tmp, &host_dst).is_err() {
                let _ = fs::rename(&host_backup, &host_dst);
                let _ = fs::remove_file(&host_tmp);
            }
        }
    }

    Command::new(current_exe)
        .spawn()
        .map_err(|error| InfraError::Update {
            reason: format!("替换完成但重启新版失败，请手动重新打开 nnDesk：{error}"),
        })?;
    let _ = fs::remove_dir_all(&payload.staging_dir);
    Ok(())
}

/// 对 PowerShell 单引号字面量中的单引号进行双写转义。
#[cfg(windows)]
fn escape_ps(raw: &str) -> String {
    raw.replace('\'', "''")
}
