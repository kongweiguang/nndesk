//! Windows 管理员 Inno Setup 提权升级协调 PowerShell 脚本生成器（纯函数）。
//!
//! 拆分自 `updater/apply/platform/windows.rs`，便于跨平台单测校验参数编码与状态流转。
//! 所有路径均在 Rust 侧执行 UTF-8 Base64 编码，彻底规避 PS 5.1 单引号、弯引号与空格解析漏洞。
//!
//! @author kongweiguang

use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

use crate::updater::install::WINDOWS_INNO_UNINSTALL_SUBKEY;

use super::LAST_UPDATE_ERROR_FILE_NAME;

/// 生成 Windows 管理员 Inno Setup 提权升级协调 PowerShell 脚本（纯函数，便于跨平台单测校验参数与状态流转）。
///
/// 设计原因、约束与取舍：
/// - 使用 `[System.Diagnostics.ProcessStartInfo]`（`UseShellExecute = $true` + `Verb = 'runas'`）直接由系统 `appinfo`
///   唤起真实 UAC 并保留完整 `Win32Exception(1223)` 异常链，彻底移除 `/RELAUNCH`；
/// - `$exitCode -eq 0` 时由本非提权脚本按 4 级优先级定位并以原普通用户令牌及对应工作目录重启客户端；
/// - UAC 被取消（Win32 `1223`）或 `$exitCode -ne 0` 时写出 `last-update-error.txt` 并拉起 `$fallbackExe`；
/// - `try { ... } finally { ... }` 保证无论中途何种异常都能回收暂存目录与协调脚本自身。
pub fn render_windows_installer_script(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    install_log_path: Option<&Path>,
) -> String {
    render_windows_installer_script_with_ack(
        target_pid,
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        install_log_path,
        None,
    )
}

/// 生成带可选启动确认握手标记的 Windows 提权升级协调 PowerShell 脚本。
///
/// 当通过 Explorer COM 异步启动时传入 `startup_ack_path`，脚本在定义完解码函数后立即落盘确认标记，
/// 并在 `finally` 中一并清理该标记文件，确保无残留且避免主进程盲目退出。
pub fn render_windows_installer_script_with_ack(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    install_log_path: Option<&Path>,
    startup_ack_path: Option<&Path>,
) -> String {
    let setup_exe_b64 = encode_utf8_b64(&installer_path.to_string_lossy());
    let staging_b64 = encode_utf8_b64(&staging_dir.to_string_lossy());
    let fallback_exe_b64 = encode_utf8_b64(&current_exe.to_string_lossy());
    let uninstall_reg_b64 = encode_utf8_b64(&format!(r"HKLM:\{WINDOWS_INNO_UNINSTALL_SUBKEY}"));

    let (startup_ack_write, startup_cancel_check, staging_cleanup, startup_ack_cleanup) =
        if let Some(ack_path) = startup_ack_path {
            let cancel_path = ack_path.with_extension("cancel");
            let ack_b64 = encode_utf8_b64(&ack_path.to_string_lossy());
            let cancel_b64 = encode_utf8_b64(&cancel_path.to_string_lossy());
            (
                format!(
                    "$startupAckFile = Decode-Utf8Base64 '{ack_b64}'\n$startupCancelFile = Decode-Utf8Base64 '{cancel_b64}'\n$abortedByCancel = $false\nif (Test-Path -LiteralPath $startupCancelFile -ErrorAction SilentlyContinue) {{ $abortedByCancel = $true; Remove-Item -LiteralPath $startupCancelFile, $PSCommandPath -Force -ErrorAction SilentlyContinue; return }}\nSet-Content -LiteralPath $startupAckFile -Value 'started' -Encoding UTF8 -ErrorAction SilentlyContinue\n"
                ),
                "if (Test-Path -LiteralPath $startupCancelFile -ErrorAction SilentlyContinue) { $abortedByCancel = $true; return }\n    ",
                "if (-not $abortedByCancel) { Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue }",
                "    Remove-Item -LiteralPath $startupAckFile, $startupCancelFile -Force -ErrorAction SilentlyContinue\n",
            )
        } else {
            (
                String::new(),
                "",
                "Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue",
                "",
            )
        };

    let mut arg_parts = vec![
        "    '/SILENT'".to_owned(),
        "    '/SUPPRESSMSGBOXES'".to_owned(),
        "    '/NORESTART'".to_owned(),
        "    '/SP-'".to_owned(),
        "    '/CLOSEAPPLICATIONS'".to_owned(),
    ];
    let install_dir_b64 = if let Some(install_dir) = target_install_dir {
        let normalized = normalize_windows_dir_for_inno(install_dir);
        let dir_arg = format_inno_quoted_switch("/DIR", &normalized);
        arg_parts.push(format!(
            "    (Decode-Utf8Base64 '{}')",
            encode_utf8_b64(&dir_arg)
        ));
        encode_utf8_b64(&normalized)
    } else {
        String::new()
    };

    let mut extra_vars = String::new();
    let (pre_log_cleanup, post_success_cleanup, post_failure_logging) = if let Some(log_path) =
        install_log_path
    {
        let log_str = log_path.to_string_lossy();
        let err_file = log_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(LAST_UPDATE_ERROR_FILE_NAME);
        let log_b64 = encode_utf8_b64(&log_str);
        let err_b64 = encode_utf8_b64(&err_file.to_string_lossy());
        extra_vars.push_str(&format!(
            "$installLog = Decode-Utf8Base64 '{log_b64}'\n$updateErrorFile = Decode-Utf8Base64 '{err_b64}'\n"
        ));
        let log_arg = format_inno_quoted_switch("/LOG", &log_str);
        arg_parts.push(format!(
            "    (Decode-Utf8Base64 '{}')",
            encode_utf8_b64(&log_arg)
        ));
        (
            "Remove-Item -LiteralPath $installLog, $updateErrorFile -Force -ErrorAction SilentlyContinue\n",
            "        Remove-Item -LiteralPath $installLog, $updateErrorFile -Force -ErrorAction SilentlyContinue\n",
            "        if (-not (Test-Path -LiteralPath $installLog -ErrorAction SilentlyContinue)) { Set-Content -LiteralPath $installLog -Value \"Installer exited with code $exitCode ($failureReason)\" -Encoding UTF8 -ErrorAction SilentlyContinue }\n        Set-Content -LiteralPath $updateErrorFile -Value $failureReason -Encoding UTF8 -ErrorAction SilentlyContinue\n",
        )
    } else {
        ("", "", "")
    };
    let arg_array_body = arg_parts.join(",\n");
    let install_dir_expr = if install_dir_b64.is_empty() {
        "''".to_owned()
    } else {
        format!("Decode-Utf8Base64 '{install_dir_b64}'")
    };

    format!(
        r#"$ErrorActionPreference = 'Stop'
function Decode-Utf8Base64 {{
    param([string]$Encoded)
    if ([string]::IsNullOrEmpty($Encoded)) {{ return '' }}
    return [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String($Encoded))
}}
{startup_ack_write}if (-not (Get-Command Invoke-NnDeskElevatedSetup -ErrorAction SilentlyContinue)) {{
    function Invoke-NnDeskElevatedSetup {{
        param([string]$FilePath, [string]$Arguments)
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $FilePath
        $psi.Arguments = $Arguments
        $psi.UseShellExecute = $true
        $psi.Verb = 'runas'
        $proc = [System.Diagnostics.Process]::Start($psi)
        if ($null -eq $proc) {{ return 1 }}
        try {{
            $proc.WaitForExit()
            return $proc.ExitCode
        }} finally {{
            $proc.Dispose()
        }}
    }}
}}
$targetPid = {target_pid}
$setupExe = Decode-Utf8Base64 '{setup_exe_b64}'
$installDir = {install_dir_expr}
{extra_vars}$fallbackExe = Decode-Utf8Base64 '{fallback_exe_b64}'
$stagingDir = Decode-Utf8Base64 '{staging_b64}'
$uninstallRegPath = Decode-Utf8Base64 '{uninstall_reg_b64}'
$setupArgs = (@(
{arg_array_body}
)) -join ' '
try {{
    for ($i = 0; $i -lt 150; $i++) {{
        if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{ break }}
        Start-Sleep -Milliseconds 200
    }}
    {startup_cancel_check}{pre_log_cleanup}$exitCode = 1
    $failureReason = ''
    try {{
        $code = Invoke-NnDeskElevatedSetup -FilePath $setupExe -Arguments $setupArgs
        if ($null -ne $code) {{ $exitCode = [int]$code }}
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
        if ($null -ne $win32Ex -and $win32Ex.NativeErrorCode -eq 1223) {{
            $exitCode = 1223
            $failureReason = '用户取消了 UAC 管理员提权确认（退出码 1223）'
        }} else {{
            $exitCode = if ($null -ne $win32Ex -and $win32Ex.NativeErrorCode -ne 0) {{ $win32Ex.NativeErrorCode }} else {{ 1 }}
            $failureReason = "启动升级安装程序失败（退出码 $exitCode）：$($_.Exception.Message)"
        }}
    }}
    if ($exitCode -eq 0) {{
{post_success_cleanup}        $candidates = @()
        if ($installDir -ne '') {{ $candidates += (Join-Path $installDir 'nnDesk.exe') }}
        try {{
            $regItem = Get-ItemProperty -LiteralPath $uninstallRegPath -Name 'InstallLocation' -ErrorAction SilentlyContinue
            if ($null -ne $regItem -and -not [string]::IsNullOrWhiteSpace($regItem.InstallLocation)) {{
                $candidates += (Join-Path ($regItem.InstallLocation.Trim().Trim('"')) 'nnDesk.exe')
            }}
        }} catch {{}}
        if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {{ $candidates += (Join-Path $env:ProgramFiles 'nnDesk\nnDesk.exe') }}
        $candidates += $fallbackExe
        foreach ($relaunchExe in $candidates) {{
            try {{
                if (-not [string]::IsNullOrWhiteSpace($relaunchExe) -and (Test-Path -LiteralPath $relaunchExe -PathType Leaf -ErrorAction SilentlyContinue)) {{
                    $workDir = Split-Path -Parent $relaunchExe
                    Start-Process -FilePath $relaunchExe -WorkingDirectory $workDir
                    break
                }}
            }} catch {{}}
        }}
    }} else {{
        if ([string]::IsNullOrWhiteSpace($failureReason)) {{ $failureReason = "升级安装程序未完成（退出码 $exitCode）" }}
{post_failure_logging}        try {{
            if (-not [string]::IsNullOrWhiteSpace($fallbackExe) -and (Test-Path -LiteralPath $fallbackExe -PathType Leaf -ErrorAction SilentlyContinue)) {{
                $fallbackDir = Split-Path -Parent $fallbackExe
                Start-Process -FilePath $fallbackExe -WorkingDirectory $fallbackDir
            }}
        }} catch {{}}
    }}
}} finally {{
    {staging_cleanup}
{startup_ack_cleanup}    Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
}}
"#
    )
}

/// 规范化 Windows 目录供 Inno `/DIR="..."` 使用：去除尾部多余 `\`，避免与闭合引号组成 `\"` 转义。
fn normalize_windows_dir_for_inno(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\")
    } else if trimmed.is_empty() {
        raw.into_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 生成 Inno Setup 带路径开关（如 `/DIR="..."`、`/LOG="..."`），并对盘符根目录尾部反斜杠做双写防止 `\"` 吞掉闭合引号。
fn format_inno_quoted_switch(switch_name: &str, value: &str) -> String {
    let sanitized = value.replace('"', "");
    if sanitized.ends_with('\\') {
        format!("{switch_name}=\"{sanitized}\\\"")
    } else {
        format!("{switch_name}=\"{sanitized}\"")
    }
}

/// 将任意 UTF-8 字符串编码为标准 Base64，供 PowerShell 脚本免转义安全还原。
fn encode_utf8_b64(raw: &str) -> String {
    BASE64_STANDARD.encode(raw.as_bytes())
}
