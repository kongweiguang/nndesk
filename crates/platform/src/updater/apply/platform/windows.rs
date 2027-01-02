//! Windows 管理员 Inno Setup 自更新 UAC 提权协调脚本生成、后台执行与单次失败回显消费。
//!
//! 根因治本说明：
//! - **PS 5.1 UAC 取消（1223）精准捕获**：Windows PowerShell 5.1 的 `Start-Process` 会在内部吞掉
//!   `Win32Exception` 的 `InnerException`，导致真实环境永远无法识别 `NativeErrorCode == 1223`；
//!   因此改用 `[System.Diagnostics.ProcessStartInfo]` + `[System.Diagnostics.Process]::Start($psi)`（`$psi.UseShellExecute = $true; $psi.Verb = 'runas'`），
//!   并沿完整 `InnerException` 链提取 `Win32Exception`；
//! - **彻底杜绝路径解析崩溃与脚本注入**：所有路径均在 Rust 侧进行 UTF-8 Base64 编码，脚本内通过
//!   `Decode-Utf8Base64` 还原，天然免疫单引号 `'`、PS 5.1 识别为定界符的 Unicode 弯引号（`‘`/`’`/`‚`/`‛`）、`$`、空格与中文；
//! - **杜绝旧每用户安装目录被锁**：协调 `powershell.exe` 显式设置 `.current_dir(updates_root)` 且重启客户端时传 `-WorkingDirectory`。
//!
//! @author kongweiguang

mod install_log;
mod script;

#[cfg(windows)]
use std::{fs, path::Path, path::PathBuf};

pub use self::install_log::{
    extract_inno_install_log_failure_detail, take_last_update_failure_notice,
};
pub use self::script::{render_windows_installer_script, render_windows_installer_script_with_ack};
#[cfg(windows)]
use crate::{
    error::InfraError,
    platform::win_elevation::{
        WindowsProcessElevationState, current_process_elevation_state, launch_via_explorer_shell,
        resolve_windows_powershell_exe,
    },
};

/// Windows 升级协调脚本在 UAC 取消或安装器异常退出时写出的单次失败提示文件名。
pub const LAST_UPDATE_ERROR_FILE_NAME: &str = "last-update-error.txt";

/// Windows 平台写出并拉起后台非提权 PowerShell 协调脚本，待当前进程退出后以 `runas` 提权执行 Inno 安装程序，
/// 并在升级完成后由协调脚本自身以原普通用户令牌重启新版 `nnDesk.exe`。
///
/// 令牌逃逸策略：
/// - `StandardUnelevated`：直接拉起隐藏协调脚本，零额外开销；
/// - `RestrictedElevatedToken`：必须经 Explorer 桌面外壳 COM 切回干净非提权令牌启动并等待启动确认文件，
///   严禁回退直接拉起（否则 `runas` 会再次被系统跳过导致死循环失败）；
/// - `RealAdmin`：优先经 Explorer 桌面外壳启动以使升级后重启的 GUI 恢复普通用户权级（防 UIPI 破坏拖放），
///   无桌面外壳（如 CI 无头环境）时安全回退直启。
#[cfg(windows)]
pub(crate) fn spawn_windows_installer_helper(
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<(), InfraError> {
    let target_pid = std::process::id();
    let elevation_state = match current_process_elevation_state() {
        Ok(state) => state,
        Err(err) => {
            tracing::warn!("查询当前进程真实管理员权级失败，回退常规协调启动路径：{err}");
            WindowsProcessElevationState::StandardUnelevated
        }
    };

    match elevation_state {
        WindowsProcessElevationState::StandardUnelevated => spawn_windows_installer_helper_for_pid(
            target_pid,
            installer_path,
            staging_dir,
            current_exe,
            target_install_dir,
            updates_root,
        )
        .map(|_| ()),
        WindowsProcessElevationState::RestrictedElevatedToken => {
            try_spawn_windows_installer_via_explorer(
                target_pid,
                installer_path,
                staging_dir,
                current_exe,
                target_install_dir,
                updates_root,
            )
            .map_err(|err| {
                tracing::warn!(
                    "受限降权令牌下通过 Explorer 桌面外壳启动更新协调脚本失败：{err}"
                );
                InfraError::Update {
                    reason: "当前应用运行在受限权限环境中，无法直接唤起管理员安装程序；请彻底退出 nnDesk 后从开始菜单或桌面重新打开再试，或前往发布页手动安装".to_owned(),
                }
            })
        }
        WindowsProcessElevationState::RealAdmin => {
            if let Err(err) = try_spawn_windows_installer_via_explorer(
                target_pid,
                installer_path,
                staging_dir,
                current_exe,
                target_install_dir,
                updates_root,
            ) {
                tracing::warn!(
                    "管理员态通过 Explorer 桌面外壳启动更新协调脚本失败，回退直启：{err}"
                );
                return spawn_windows_installer_helper_for_pid(
                    target_pid,
                    installer_path,
                    staging_dir,
                    current_exe,
                    target_install_dir,
                    updates_root,
                )
                .map(|_| ());
            }
            Ok(())
        }
    }
}

/// 生成带启动确认与超时取消守卫的升级协调脚本并经 Explorer 桌面外壳启动。
#[cfg(windows)]
fn try_spawn_windows_installer_via_explorer(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<(), InfraError> {
    let install_log_path = updates_root.join("last-install.log");
    let ack_path = updates_root
        .join("apply")
        .join(format!("ack-{target_pid}-{}.txt", uuid::Uuid::new_v4()));
    let script = render_windows_installer_script_with_ack(
        target_pid,
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        Some(&install_log_path),
        Some(&ack_path),
    );
    spawn_windows_powershell_via_explorer_with_ack(updates_root, target_pid, &script, &ack_path)
}

/// 按指定待退出 `target_pid` 生成升级协调脚本并以隐藏控制台拉起 `powershell.exe`。
#[cfg(windows)]
pub fn spawn_windows_installer_helper_for_pid(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<std::process::Child, InfraError> {
    let install_log_path = updates_root.join("last-install.log");
    let script = render_windows_installer_script(
        target_pid,
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        Some(&install_log_path),
    );
    spawn_windows_powershell_apply_script(updates_root, target_pid, &script)
}

/// 在 `updates_root/apply/` 下写出带 UTF-8 BOM 的 `.ps1` 协调脚本并返回其路径。
#[cfg(windows)]
fn write_windows_powershell_apply_script(
    updates_root: &Path,
    target_pid: u32,
    script: &str,
) -> Result<PathBuf, InfraError> {
    use uuid::Uuid;

    const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

    let apply_dir = updates_root.join("apply");
    fs::create_dir_all(&apply_dir)
        .map_err(|error| InfraError::storage_io("create_update_apply_dir", error))?;
    let script_path = apply_dir.join(format!(
        "apply-installer-{target_pid}-{}.ps1",
        Uuid::new_v4()
    ));

    let mut script_bytes = Vec::with_capacity(UTF8_BOM.len() + script.len());
    script_bytes.extend_from_slice(UTF8_BOM);
    script_bytes.extend_from_slice(script.as_bytes());
    fs::write(&script_path, &script_bytes)
        .map_err(|error| InfraError::storage_io("write_windows_installer_script", error))?;
    Ok(script_path)
}

/// 在 `updates_root/apply/` 下写出带 UTF-8 BOM 的 `.ps1` 脚本并以 `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`
/// 启动隐藏 `powershell.exe`；显式将子进程工作目录切至 `updates_root` 避免锁死待清理的旧安装目录。
#[cfg(windows)]
pub fn spawn_windows_powershell_apply_script(
    updates_root: &Path,
    target_pid: u32,
    script: &str,
) -> Result<std::process::Child, InfraError> {
    use std::{
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let script_path = write_windows_powershell_apply_script(updates_root, target_pid, script)?;

    Command::new(resolve_windows_powershell_exe())
        .current_dir(updates_root)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|error| InfraError::Update {
            reason: format!("启动 Windows 安装升级协调进程失败：{error}"),
        })
}

/// 经由 Explorer 桌面外壳代理启动隐藏协调脚本，并等待脚本首行写出启动确认标记后才允许主进程退出。
///
/// 设计约束：`IShellDispatch2::ShellExecute` 为异步投递且不返回子进程句柄，通过 12 秒启动确认握手
/// 兼容 PowerShell 5.1 冷启动与安全软件扫描；超时时会先落盘同级 `.cancel` 取消哨兵再清理脚本，
/// 杜绝晚到的协调实例在 `nnDesk` 未退出时误触发安装或删除暂存目录。
#[cfg(windows)]
fn spawn_windows_powershell_via_explorer_with_ack(
    updates_root: &Path,
    target_pid: u32,
    script: &str,
    startup_ack_path: &Path,
) -> Result<(), InfraError> {
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    const ACK_WAIT_TIMEOUT: Duration = Duration::from_secs(12);
    const ACK_POLL_INTERVAL: Duration = Duration::from_millis(50);

    let cancel_path = startup_ack_path.with_extension("cancel");
    let script_path = write_windows_powershell_apply_script(updates_root, target_pid, script)?;
    let _ = fs::remove_file(startup_ack_path);
    let _ = fs::remove_file(&cancel_path);

    let script_arg =
        crate::win_session::quote_windows_command_arg(&script_path.to_string_lossy(), true)
            .map_err(|err| {
                let _ = fs::remove_file(&script_path);
                InfraError::Update {
                    reason: format!("构造协调脚本参数失败：{err}"),
                }
            })?;
    let ps_exe = resolve_windows_powershell_exe();
    let ps_args = format!(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File {script_arg}"
    );

    if let Err(err) =
        launch_via_explorer_shell(&ps_exe, &ps_args, Some(updates_root), "open", SW_HIDE.0)
    {
        let _ = fs::remove_file(&script_path);
        let _ = fs::remove_file(startup_ack_path);
        let _ = fs::remove_file(&cancel_path);
        return Err(InfraError::Update {
            reason: format!("通过 Explorer 桌面外壳启动更新协调脚本失败：{err}"),
        });
    }

    let deadline = Instant::now() + ACK_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        if startup_ack_path.is_file() {
            return Ok(());
        }
        std::thread::sleep(ACK_POLL_INTERVAL);
    }

    // 先写入取消哨兵再删除脚本，确保已加载到内存但尚未写出确认标记的晚到 PS 进程安全中止。
    let _ = fs::write(&cancel_path, b"canceled");
    let _ = fs::remove_file(&script_path);
    let _ = fs::remove_file(startup_ack_path);
    Err(InfraError::Update {
        reason: "等待 Explorer 代理启动的更新协调脚本就绪超时（12 秒）".to_owned(),
    })
}
