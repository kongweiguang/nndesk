//! UAC 提权运维动作白名单、诊断记录回传解析与 Explorer 跳板结果解析。
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[cfg(windows)]
use super::ELEVATED_DIAG_DIR_SDDL;
use super::{
    ELEVATED_OP_DIAGNOSTIC_FILENAME, HOST_INSTALL_SERVICE_ARG, HOST_SETUP_STEAM_AUDIO_ARG,
    HOST_SETUP_VDD_ARG, HOST_UNINSTALL_SERVICE_ARG,
};
use crate::error::InfraError;

/// `extract_matching_elevated_error` 返回诊断文本的最大 Unicode 字符数，防止异常长错误淹没 UI 提示框。
const MAX_ELEVATED_ERROR_CHARS: usize = 480;

/// UAC 提权子进程（`nndesk-host.exe` 运维模式）回写给桌面普通用户父进程的结构化诊断记录。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ElevatedOpDiagnostic {
    /// 执行该提权操作的子进程 PID（用于与 `GetProcessId` 精确核对，防止误读陈旧诊断）。
    pub pid: u32,
    /// 受控提权白名单 CLI 参数（如 `--install-service`、`--setup-vdd`）。
    pub action: String,
    /// 记录写入时的 Unix 毫秒时间戳。
    pub timestamp_unix_ms: i64,
    /// 运维操作是否成功完成。
    pub ok: bool,
    /// 失败时的中文可操作错误详情；成功时为 `None`。
    pub error: Option<String>,
}

/// 解析跨进程提权诊断文件的默认路径。
///
/// Windows 下固定落于 `%ProgramData%\nnDesk\last-elevated-op.json`（缺失环境变量时回退 `C:\ProgramData`），
/// 使提权子进程写入后普通用户父进程可按严格目录 ACL 只读回查失败原因；非 Windows 下仅返回临时目录占位路径。
pub fn elevated_op_diagnostic_path() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var_os("ProgramData")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("nnDesk").join(ELEVATED_OP_DIAGNOSTIC_FILENAME)
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir()
            .join("nndesk")
            .join(ELEVATED_OP_DIAGNOSTIC_FILENAME)
    }
}

/// 将提权运维诊断记录原子写入指定路径（供正式逻辑与外部临时目录回归测试共用）。
///
/// 安全约束：Windows 下若目标文件或父目录已存在且为重解析点（符号链接/联接点），直接拒绝覆写以防提权进程误写敏感系统文件。
pub fn write_elevated_op_diagnostic_to_path(
    path: &Path,
    pid: u32,
    action: &str,
    outcome: Result<(), &str>,
) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        use windows::{
            Win32::Storage::FileSystem::{
                FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
            },
            core::PCWSTR,
        };

        let check_not_reparse = |candidate: &Path, label: &str| -> Result<(), InfraError> {
            let wide: Vec<u16> = candidate
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: `wide` 为以 NUL 结尾的 UTF-16 路径缓冲。
            let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
            if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                return Err(InfraError::invalid_input(
                    "diagnostic_path",
                    format!("{label} {} 为重解析点，已拒绝写入", candidate.display()),
                ));
            }
            Ok(())
        };

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            check_not_reparse(parent, "诊断目录")?;
        }
        check_not_reparse(path, "诊断文件")?;
    }

    let diag = ElevatedOpDiagnostic {
        pid,
        action: action.to_owned(),
        timestamp_unix_ms: chrono::Utc::now().timestamp_millis(),
        ok: outcome.is_ok(),
        error: outcome.err().map(str::to_owned),
    };
    let bytes = serde_json::to_vec_pretty(&diag).map_err(|err| InfraError::InvalidInput {
        field: "elevated_op_diagnostic",
        reason: format!("序列化提权运维诊断失败：{err}"),
    })?;
    crate::storage::atomic::atomic_write_file(path, &bytes)
}

/// 在提权子进程返回前尽力回写结构化诊断文件，供父进程精确还原真实失败原因。
///
/// 设计约束：
/// - 仅在 `%ProgramData%\nnDesk` 根目录授予 `BUILTIN\Users` 非传播对象继承只读权限（`(A;OINP;FR;;;BU)(A;;FRFX;;;BU)`），
///   保证普通用户可读根目录诊断文件且不会向子目录（包括未来未加 `D:P` 的子目录与 `host\`）传播任何 `BU` 继承 ACE；
/// - 诊断落盘或 ACL 失败仅记录告警日志，绝不覆盖主业务返回结果。
pub fn write_elevated_op_diagnostic(action: &str, outcome: Result<(), &str>) {
    #[cfg(windows)]
    {
        let path = elevated_op_diagnostic_path();
        if let Some(parent) = path.parent()
            && let Err(err) = crate::platform::win_service::apply_sddl_dacl_to_directory_win(
                parent,
                ELEVATED_DIAG_DIR_SDDL,
                "elevated_diag_dir_acl",
            )
        {
            tracing::warn!(
                path = %parent.display(),
                %err,
                "配置提权诊断目录 ACL 失败，父进程可能无法读取子进程诊断详情"
            );
        }
        if let Err(err) =
            write_elevated_op_diagnostic_to_path(&path, std::process::id(), action, outcome)
        {
            tracing::warn!(
                path = %path.display(),
                action,
                %err,
                "写入提权运维诊断文件失败（不影响主操作退出码）"
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (action, outcome);
    }
}

/// 纯函数：从诊断 JSON 中提取与本次子进程 PID 和动作精确匹配的失败原因。
///
/// 安全与准确性约束：严格校验 `pid == expected_pid`、`action == expected_action` 与 `!ok`，
/// 防止父进程在子进程提前崩溃未写文件时误展示上一次操作残留的旧错误；按字符边界安全截断至 480 字。
pub fn extract_matching_elevated_error(
    raw_json: &str,
    expected_pid: u32,
    expected_action: &str,
) -> Option<String> {
    let diag: ElevatedOpDiagnostic = serde_json::from_str(raw_json).ok()?;
    if diag.pid != expected_pid || diag.action != expected_action || diag.ok {
        return None;
    }
    let trimmed = diag.error?.trim().to_owned();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_ELEVATED_ERROR_CHARS).collect();
    Some(truncated)
}

/// 纯函数：格式化提权运维子进程非零退出时的面向用户错误说明。
///
/// 若捕获到匹配的诊断详情则优先展示真实原因并附带退出码；否则区分 NTSTATUS 异常码（十六进制）与常规退出码。
pub fn format_elevated_setup_exit_error(
    action_arg: &str,
    exit_code: u32,
    diagnostic_error: Option<&str>,
) -> String {
    if let Some(detail) = diagnostic_error {
        format!("{detail}（子进程退出码 {exit_code}）")
    } else if exit_code >= 0x8000_0000 {
        format!("驱动维护子进程（nndesk-host.exe {action_arg}）异常退出，状态码 0x{exit_code:08X}")
    } else {
        format!("驱动维护子进程（nndesk-host.exe {action_arg}）执行失败，退出码 {exit_code}")
    }
}

/// Explorer 桌面外壳代理提权跳板脚本回传的结果结构。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExplorerElevatedTrampolineResult {
    /// 提权子进程已启动并正常退出，携带 PID（供关联诊断文件）与真实退出码。
    Exited { pid: u32, exit_code: u32 },
    /// 发起 UAC 或拉起提权子进程本身失败（例如用户拒绝 UAC 返回 `1223`）。
    LaunchFailed { win32_code: u32, message: String },
}

/// 纯函数：解析 Explorer 代理提权跳板脚本写出的 `ok|<pid>|<exit_code>` 或 `err|<win32_code>|<message>`。
///
/// 剥离 PowerShell 5.1 UTF-8 BOM 并拒绝格式不合法或 PID/退出码无法解析的损坏输出。
pub fn parse_explorer_elevated_trampoline_result(
    raw: &str,
) -> Option<ExplorerElevatedTrampolineResult> {
    let cleaned = raw.trim_start_matches('\u{feff}').trim();
    let mut parts = cleaned.splitn(3, '|');
    let kind = parts.next()?;
    match kind {
        "ok" => {
            let pid = parts.next()?.trim().parse::<u32>().ok()?;
            let exit_code = parts.next()?.trim().parse::<u32>().ok()?;
            Some(ExplorerElevatedTrampolineResult::Exited { pid, exit_code })
        }
        "err" => {
            let win32_code = parts.next()?.trim().parse::<u32>().ok()?;
            let message = parts.next().unwrap_or("").trim().to_owned();
            Some(ExplorerElevatedTrampolineResult::LaunchFailed {
                win32_code,
                message,
            })
        }
        _ => None,
    }
}

/// 允许通过 UAC 提权委派给 `nndesk-host.exe` 执行的受控白名单运维动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DriverSetupAction {
    /// 安装或修复随包 MttVDD 驱动并配置 `C:\VirtualDisplayDriver` 目录权限。
    SetupVdd,
    /// 通过 `newdev.dll!DiInstallDriverW` 启用本机 Steam 官方 WHQL 虚拟音频驱动。
    SetupSteamAudio,
    /// 安装或校准并启动 `NNDeskHostService` 后台系统服务（用于熄屏唤醒、锁屏与 UAC 穿透）。
    InstallHostService,
    /// 停止并卸载 `NNDeskHostService` 后台系统服务。
    UninstallHostService,
}

impl DriverSetupAction {
    /// 返回严格白名单化的 `nndesk-host.exe` 命令行参数，杜绝外部拼接任意命令。
    pub const fn cli_arg(self) -> &'static str {
        match self {
            Self::SetupVdd => HOST_SETUP_VDD_ARG,
            Self::SetupSteamAudio => HOST_SETUP_STEAM_AUDIO_ARG,
            Self::InstallHostService => HOST_INSTALL_SERVICE_ARG,
            Self::UninstallHostService => HOST_UNINSTALL_SERVICE_ARG,
        }
    }
}
