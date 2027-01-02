//! Windows UAC 提权启动 `nndesk-host.exe` 与受限令牌 Explorer 跳板代理实现。
//!
//! @author kongweiguang

use std::{
    fs,
    mem::size_of,
    path::Path,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError, HANDLE, WAIT_OBJECT_0},
        System::Threading::{GetExitCodeProcess, GetProcessId, WaitForSingleObject},
        UI::{
            Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_HIDE,
        },
    },
    core::PCWSTR,
};

use super::{
    DriverSetupAction, ExplorerElevatedTrampolineResult, elevated_op_diagnostic_path,
    extract_matching_elevated_error, format_elevated_setup_exit_error,
    parse_explorer_elevated_trampoline_result, resolve_host_exe_path_from,
};
use crate::{
    error::InfraError,
    platform::{
        win_elevation::{
            WindowsProcessElevationState, current_process_elevation_state,
            launch_via_explorer_shell, resolve_windows_powershell_exe,
        },
        win_power_win32::to_wide_null,
        win_session::quote_windows_command_arg,
    },
};

/// UAC 提权调用 `nndesk-host.exe` 的最大等待超时（120 秒）。
const ELEVATED_SETUP_WAIT_MS: u32 = 120_000;

struct OwnedProcessHandle(HANDLE);
impl Drop for OwnedProcessHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 配对释放 `ShellExecuteExW` 返回的进程句柄。
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// 定位同目录 `nndesk-host.exe`，发起受控白名单 UAC 提权执行并等待退出。
///
/// 当当前进程处于假提权受限令牌（`RestrictedElevatedToken`）下时，直接调用 `ShellExecuteExW("runas")`
/// 会被系统跳过 UAC 并无权执行；此时自动改经 Explorer 桌面外壳代理启动跳板脚本触发真实 UAC。
pub(super) fn launch_elevated_host_driver_setup_win(
    action: DriverSetupAction,
) -> Result<(), InfraError> {
    let current_exe = std::env::current_exe().map_err(|err| InfraError::SystemControl {
        action: "launch_elevated_host_driver_setup",
        reason: format!("无法定位当前可执行文件路径：{err}"),
    })?;
    let host_exe =
        resolve_host_exe_path_from(&current_exe).ok_or_else(|| InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format!(
                "未在 {} 同目录中找到 nndesk-host.exe，无法发起受控提权驱动安装",
                current_exe.display()
            ),
        })?;

    match current_process_elevation_state() {
        Ok(WindowsProcessElevationState::RestrictedElevatedToken) => {
            return launch_elevated_host_via_explorer_trampoline(&host_exe, action);
        }
        Err(err) => {
            tracing::warn!(
                "查询当前进程真实管理员权级失败，继续尝试常规 ShellExecuteExW(runas)：{err}"
            );
        }
        Ok(
            WindowsProcessElevationState::StandardUnelevated
            | WindowsProcessElevationState::RealAdmin,
        ) => {}
    }

    let verb = to_wide_null("runas");
    let file = to_wide_null(&host_exe.to_string_lossy());
    // 严格仅传递白名单枚举参数，绝不拼接外部自由文本。
    let params = to_wide_null(action.cli_arg());
    let dir = host_exe
        .parent()
        .map(|p| to_wide_null(&p.to_string_lossy()));

    let mut exec_info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        lpDirectory: dir
            .as_ref()
            .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr())),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    // SAFETY: 所有宽字符串缓冲在 `ShellExecuteExW` 调用期间保持有效，`cbSize` 已正确初始化。
    if let Err(err) = unsafe { ShellExecuteExW(&mut exec_info) } {
        let last_err = unsafe { GetLastError() };
        if err.code() == ERROR_CANCELLED.to_hresult() || last_err == ERROR_CANCELLED {
            return Err(InfraError::PermissionDenied {
                action: "launch_elevated_host_driver_setup",
                reason: "用户取消了管理员权限确认（UAC）".to_owned(),
            });
        }
        return Err(InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format!("提权启动 nndesk-host.exe {} 失败：{err}", action.cli_arg()),
        });
    }

    if exec_info.hProcess.is_invalid() {
        return Ok(());
    }
    let proc_guard = OwnedProcessHandle(exec_info.hProcess);
    // SAFETY: `proc_guard.0` 为有效进程句柄，立刻捕获 PID 以便退出失败时与诊断文件精确核对。
    let child_pid = unsafe { GetProcessId(proc_guard.0) };
    // SAFETY: 等待受控提权运维子进程退出（上限 120s），随后检查真实退出码。
    let wait_rc = unsafe { WaitForSingleObject(proc_guard.0, ELEVATED_SETUP_WAIT_MS) };
    if wait_rc != WAIT_OBJECT_0 {
        return Err(InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format!(
                "等待提权驱动维护子进程（{}）完成超时或异常（状态 {:?}）",
                action.cli_arg(),
                wait_rc
            ),
        });
    }
    let mut exit_code = 0u32;
    if let Err(err) = unsafe { GetExitCodeProcess(proc_guard.0, &mut exit_code) } {
        return Err(InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format!("读取驱动维护子进程退出码失败：{err}"),
        });
    }
    if exit_code != 0 {
        let diag_error = fs::read_to_string(elevated_op_diagnostic_path())
            .ok()
            .and_then(|raw| extract_matching_elevated_error(&raw, child_pid, action.cli_arg()));
        return Err(InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format_elevated_setup_exit_error(
                action.cli_arg(),
                exit_code,
                diag_error.as_deref(),
            ),
        });
    }
    Ok(())
}

/// 在受限降权令牌下经 Explorer 桌面外壳运行一次性 PowerShell 跳板脚本，以正常令牌唤起 UAC 并回传 PID/退出码。
///
/// 所有路径经 UTF-8 Base64 编码免疫特殊字符注入；临时目录在函数返回或超时后自动清理。
fn launch_elevated_host_via_explorer_trampoline(
    host_exe: &Path,
    action: DriverSetupAction,
) -> Result<(), InfraError> {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

    const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
    const POLL_INTERVAL: Duration = Duration::from_millis(100);

    let temp_dir = tempfile::Builder::new()
        .prefix("nndesk-elev-")
        .tempdir()
        .map_err(|err| InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format!("创建 Explorer 提权跳板临时目录失败：{err}"),
        })?;
    let script_path = temp_dir.path().join("elevate.ps1");
    let started_file = temp_dir.path().join("started.txt");
    let result_tmp = temp_dir.path().join("result.tmp");
    let result_file = temp_dir.path().join("result.txt");
    let host_dir = host_exe.parent().unwrap_or_else(|| Path::new("."));

    let b64 = |text: &str| BASE64_STANDARD.encode(text.as_bytes());
    let host_exe_b64 = b64(&host_exe.to_string_lossy());
    let arg_b64 = b64(action.cli_arg());
    let host_dir_b64 = b64(&host_dir.to_string_lossy());
    let started_file_b64 = b64(&started_file.to_string_lossy());
    let result_tmp_b64 = b64(&result_tmp.to_string_lossy());
    let result_file_b64 = b64(&result_file.to_string_lossy());

    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
function Decode-Utf8Base64 {{
    param([string]$Encoded)
    if ([string]::IsNullOrEmpty($Encoded)) {{ return '' }}
    return [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String($Encoded))
}}
$hostExe = Decode-Utf8Base64 '{host_exe_b64}'
$hostArg = Decode-Utf8Base64 '{arg_b64}'
$hostDir = Decode-Utf8Base64 '{host_dir_b64}'
$startedFile = Decode-Utf8Base64 '{started_file_b64}'
$resultTmp = Decode-Utf8Base64 '{result_tmp_b64}'
$resultFile = Decode-Utf8Base64 '{result_file_b64}'
Set-Content -LiteralPath $startedFile -Value 'started' -Encoding UTF8 -ErrorAction SilentlyContinue
try {{
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $hostExe
    $psi.Arguments = $hostArg
    $psi.WorkingDirectory = $hostDir
    $psi.UseShellExecute = $true
    $psi.Verb = 'runas'
    $psi.WindowStyle = [System.Diagnostics.ProcessWindowStyle]::Hidden
    $proc = [System.Diagnostics.Process]::Start($psi)
    if ($null -eq $proc) {{
        Set-Content -LiteralPath $resultTmp -Value 'err|1|ProcessStart returned null' -Encoding UTF8
    }} else {{
        try {{
            $childPid = $proc.Id
            $proc.WaitForExit()
            $exitCode = [int]$proc.ExitCode
            Set-Content -LiteralPath $resultTmp -Value "ok|$childPid|$exitCode" -Encoding UTF8
        }} finally {{
            $proc.Dispose()
        }}
    }}
}} catch {{
    $win32Ex = $null
    $curEx = $_.Exception
    while ($null -ne $curEx) {{
        if ($curEx -is [System.ComponentModel.Win32Exception]) {{
            $win32Ex = $curEx
            break
        }}
        $curEx = $curEx.InnerException
    }}
    $code = if ($null -ne $win32Ex -and $win32Ex.NativeErrorCode -ne 0) {{ $win32Ex.NativeErrorCode }} else {{ 1 }}
    $msg = ($_.Exception.Message -replace '[\r\n]+', ' ').Trim()
    Set-Content -LiteralPath $resultTmp -Value "err|$code|$msg" -Encoding UTF8
}} finally {{
    Remove-Item -LiteralPath $PSCommandPath, $startedFile -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $resultTmp -ErrorAction SilentlyContinue) {{
        Move-Item -LiteralPath $resultTmp -Destination $resultFile -Force -ErrorAction SilentlyContinue
    }}
}}
"#
    );

    let mut bytes = Vec::with_capacity(UTF8_BOM.len() + script.len());
    bytes.extend_from_slice(UTF8_BOM);
    bytes.extend_from_slice(script.as_bytes());
    fs::write(&script_path, &bytes).map_err(|err| InfraError::SystemControl {
        action: "launch_elevated_host_driver_setup",
        reason: format!("写入 Explorer 提权跳板脚本失败：{err}"),
    })?;

    let quoted_script =
        quote_windows_command_arg(&script_path.to_string_lossy(), true).map_err(|err| {
            InfraError::SystemControl {
                action: "launch_elevated_host_driver_setup",
                reason: format!("构造 Explorer 提权跳板参数失败：{err}"),
            }
        })?;
    let ps_exe = resolve_windows_powershell_exe();
    let ps_args = format!(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File {quoted_script}"
    );
    launch_via_explorer_shell(&ps_exe, &ps_args, Some(host_dir), "open", SW_HIDE.0).map_err(
        |err| {
            tracing::warn!("受限降权令牌下通过 Explorer 桌面外壳启动驱动提权跳板失败：{err}");
            InfraError::SystemControl {
                action: "launch_elevated_host_driver_setup",
                reason: "无法通过桌面外壳唤起管理员权限确认，请彻底退出 nnDesk 后从开始菜单或桌面重新打开再试".to_owned(),
            }
        },
    )?;

    const START_ACK_TIMEOUT: Duration = Duration::from_secs(12);
    let start_deadline = Instant::now() + START_ACK_TIMEOUT;
    while Instant::now() < start_deadline {
        if started_file.is_file() || result_file.is_file() {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    if !started_file.is_file() && !result_file.is_file() {
        tracing::warn!(
            action = action.cli_arg(),
            "等待 Explorer 代理提权跳板脚本就绪超时（12 秒）"
        );
        return Err(InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: "无法通过桌面外壳唤起管理员权限确认，请彻底退出 nnDesk 后从开始菜单或桌面重新打开再试".to_owned(),
        });
    }

    let deadline = Instant::now() + Duration::from_millis(u64::from(ELEVATED_SETUP_WAIT_MS));
    while Instant::now() < deadline {
        if result_file.is_file() {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    if !result_file.is_file() {
        return Err(InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format!(
                "等待 Explorer 代理提权驱动维护子进程（{}）完成超时",
                action.cli_arg()
            ),
        });
    }
    let raw_result = fs::read_to_string(&result_file).map_err(|err| InfraError::SystemControl {
        action: "launch_elevated_host_driver_setup",
        reason: format!("读取 Explorer 提权跳板执行结果失败：{err}"),
    })?;
    match parse_explorer_elevated_trampoline_result(&raw_result) {
        Some(ExplorerElevatedTrampolineResult::Exited { exit_code: 0, .. }) => Ok(()),
        Some(ExplorerElevatedTrampolineResult::Exited { pid, exit_code }) => {
            let diag_error = fs::read_to_string(elevated_op_diagnostic_path())
                .ok()
                .and_then(|raw| extract_matching_elevated_error(&raw, pid, action.cli_arg()));
            Err(InfraError::SystemControl {
                action: "launch_elevated_host_driver_setup",
                reason: format_elevated_setup_exit_error(
                    action.cli_arg(),
                    exit_code,
                    diag_error.as_deref(),
                ),
            })
        }
        Some(ExplorerElevatedTrampolineResult::LaunchFailed {
            win32_code: 1223, ..
        }) => Err(InfraError::PermissionDenied {
            action: "launch_elevated_host_driver_setup",
            reason: "用户取消了管理员权限确认（UAC）".to_owned(),
        }),
        Some(ExplorerElevatedTrampolineResult::LaunchFailed {
            win32_code,
            message,
        }) => Err(InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format!(
                "提权启动 nndesk-host.exe {} 失败（Win32 错误 {win32_code}）：{message}",
                action.cli_arg()
            ),
        }),
        None => Err(InfraError::SystemControl {
            action: "launch_elevated_host_driver_setup",
            reason: format!("无法解析 Explorer 提权跳板返回结果：{}", raw_result.trim()),
        }),
    }
}
