//! Windows 11 自更新 UAC 提权协调闭环、原普通用户令牌 4 级重启优先级与失败留痕外置回归测试。
//!
//! @author kongweiguang

use std::{fs, path::Path};

use nndesk_infrastructure::{
    platform::win_elevation::{WindowsProcessElevationState, classify_windows_elevation},
    take_last_update_failure_notice,
    updater::{
        LAST_UPDATE_ERROR_FILE_NAME, WINDOWS_INNO_UNINSTALL_SUBKEY,
        extract_inno_install_log_failure_detail, render_windows_installer_script,
    },
};

/// 验证生成的 Windows 提权安装脚本使用 `ProcessStartInfo(Verb='runas')`、UTF-8 Base64 路径解码、4 级重启优先级与 1223 捕获。
#[test]
fn windows_installer_script_enforces_runas_uac_without_relaunch_and_ordered_candidates() {
    let script = render_windows_installer_script(
        9527,
        Path::new(r"C:\Users\demo\.nndesk\updates\staging\0.2.0\setup.exe"),
        Path::new(r"C:\Users\demo\.nndesk\updates\staging\0.2.0"),
        Path::new(r"C:\Users\demo\AppData\Local\Programs\nnDesk\nnDesk.exe"),
        Some(Path::new(r"C:\Program Files\nnDesk\")),
        Some(Path::new(r"C:\Users\demo\.nndesk\updates\last-install.log")),
    );

    // 1) 必须通过 ProcessStartInfo(UseShellExecute=true, Verb='runas') 唤起真实 UAC 并保留 Win32Exception 链，且彻底移除 '/RELAUNCH'。
    assert!(script.contains("$psi.UseShellExecute = $true"));
    assert!(script.contains("$psi.Verb = 'runas'"));
    assert!(script.contains("[System.Diagnostics.Process]::Start($psi)"));
    assert!(script.contains("$proc.WaitForExit()"));
    assert!(!script.contains("'/RELAUNCH'"));
    assert!(script.contains("'/SILENT'"));
    assert!(script.contains("'/SUPPRESSMSGBOXES'"));
    assert!(script.contains("'/NORESTART'"));
    assert!(script.contains("'/SP-'"));
    assert!(script.contains("'/CLOSEAPPLICATIONS'"));

    // 2) 严格校验 4 级定位顺序：$installDir -> HKLM Uninstall InstallLocation -> $env:ProgramFiles -> $fallbackExe，且携带工作目录。
    assert!(script.contains("Decode-Utf8Base64"));
    let idx_install_dir = script
        .find("Join-Path $installDir 'nnDesk.exe'")
        .expect("priority 1: $installDir\\nnDesk.exe");
    let idx_hklm_reg = script
        .find("Get-ItemProperty -LiteralPath $uninstallRegPath -Name 'InstallLocation'")
        .expect("priority 2: HKLM InstallLocation");
    let idx_program_files = script
        .find(r"Join-Path $env:ProgramFiles 'nnDesk\nnDesk.exe'")
        .expect("priority 3: $env:ProgramFiles\\nnDesk\\nnDesk.exe");
    let idx_fallback = script
        .find("$candidates += $fallbackExe")
        .expect("priority 4: $fallbackExe");
    assert!(idx_install_dir < idx_hklm_reg);
    assert!(idx_hklm_reg < idx_program_files);
    assert!(idx_program_files < idx_fallback);
    assert!(script.contains("-WorkingDirectory $workDir"));
    assert!(script.contains("-WorkingDirectory $fallbackDir"));

    // 3) 必须沿完整 InnerException 链捕获 UAC 取消（1223）并用 try/finally 保证暂存目录与脚本自身清理。
    assert!(script.contains("while ($null -ne $curEx)"));
    assert!(script.contains("1223"));
    assert!(script.contains("} finally {"));
    assert!(!WINDOWS_INNO_UNINSTALL_SUBKEY.is_empty());
    assert!(!LAST_UPDATE_ERROR_FILE_NAME.is_empty());
}

/// 验证 `take_last_update_failure_notice` 正确剥离 UTF-8 BOM、一次性消费删除并拒绝超大异常文件。
#[test]
fn take_last_update_failure_notice_strips_utf8_bom_and_consumes_once() {
    let temp = tempfile::tempdir().expect("tempdir");
    let updates_root = temp.path().join("updates");
    fs::create_dir_all(&updates_root).unwrap();

    // 无错误标记文件时返回 None。
    assert_eq!(take_last_update_failure_notice(&updates_root), None);

    // 模拟 Windows PowerShell 5.1 `Set-Content -Encoding UTF8` 写入带 UTF-8 BOM 的文本。
    let err_path = updates_root.join(LAST_UPDATE_ERROR_FILE_NAME);
    let mut bom_content = vec![0xEF, 0xBB, 0xBF];
    bom_content.extend_from_slice("  用户取消了 UAC 管理员提权确认（退出码 1223）\r\n".as_bytes());
    fs::write(&err_path, bom_content).unwrap();

    let first = take_last_update_failure_notice(&updates_root);
    assert_eq!(
        first.as_deref(),
        Some("用户取消了 UAC 管理员提权确认（退出码 1223）")
    );
    assert!(
        !err_path.exists(),
        "读取一次后必须立即删除 last-update-error.txt"
    );
    assert_eq!(take_last_update_failure_notice(&updates_root), None);

    // 仅含 BOM 和空白的空标记文件也应被清理并返回 None。
    fs::write(&err_path, "\u{feff}   \r\n").unwrap();
    assert_eq!(take_last_update_failure_notice(&updates_root), None);
    assert!(!err_path.exists());

    // 超过 64 KiB 的异常损坏文件必须安全丢弃并删除，防止重复读取大文件。
    fs::write(&err_path, vec![b'x'; 70 * 1024]).unwrap();
    assert_eq!(take_last_update_failure_notice(&updates_root), None);
    assert!(!err_path.exists());
}

/// 返回一个已退出的短生命周期 Windows 子进程 PID，供协调脚本立即越过等待旧进程循环。
#[cfg(windows)]
fn exited_windows_pid() -> u32 {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = std::process::Command::new("cmd.exe")
        .args(["/C", "exit", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .expect("spawn short-lived cmd");
    let pid = child.id();
    let _ = child.wait();
    pid
}

/// 为生产协调脚本前置隔离桩：拦截 `-Verb RunAs` 避免 CI 弹出真实系统 UAC 模态框、支持模拟用户拒绝 UAC（1223）、
/// 隔离注册表 `HKLM` 查询与 `$env:ProgramFiles`，并记录非提权普通用户重启调用。
#[cfg(windows)]
fn build_isolated_ps_harness(
    production_script: &str,
    simulate_uac_cancel: bool,
    mock_reg_install_location: Option<&str>,
    mock_program_files: &Path,
    runas_record: &Path,
    user_launch_record: &Path,
) -> String {
    let cancel_flag = if simulate_uac_cancel { "1" } else { "0" };
    let reg_val = mock_reg_install_location.unwrap_or("").replace('\'', "''");
    let has_reg = if mock_reg_install_location.is_some() {
        "1"
    } else {
        "0"
    };
    let pf_escaped = mock_program_files.to_string_lossy().replace('\'', "''");
    let runas_escaped = runas_record.to_string_lossy().replace('\'', "''");
    let launch_escaped = user_launch_record.to_string_lossy().replace('\'', "''");

    format!(
        r#"$env:ProgramFiles = '{pf_escaped}'
function Get-ItemProperty {{
    param([string]$LiteralPath, [string]$Name, $ErrorAction)
    if ('{has_reg}' -eq '1') {{
        return [pscustomobject]@{{ InstallLocation = '{reg_val}' }}
    }}
    return $null
}}
function Invoke-NnDeskElevatedSetup {{
    param([string]$FilePath, [string]$Arguments)
    Set-Content -LiteralPath '{runas_escaped}' -Value "RunAs|$FilePath" -Encoding UTF8
    if ('{cancel_flag}' -eq '1') {{
        # 忠实模拟真实 PS 5.1 `[System.Diagnostics.Process]::Start($psi)` 抛出的 MethodInvocationException -> Win32Exception(1223) 异常链。
        $inner = New-Object System.ComponentModel.Win32Exception(1223, 'The operation was canceled by the user')
        throw (New-Object System.Management.Automation.MethodInvocationException('Exception calling "Start" with "1" argument(s)', $inner))
    }}
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = $Arguments
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $p = [System.Diagnostics.Process]::Start($psi)
    $p.WaitForExit()
    $code = $p.ExitCode
    $p.Dispose()
    return $code
}}
function Start-Process {{
    param([string]$FilePath, [string]$Verb, [string]$WorkingDirectory, [string[]]$ArgumentList, [switch]$Wait, [switch]$PassThru)
    Set-Content -LiteralPath '{launch_escaped}' -Value "$Verb|$FilePath" -Encoding UTF8
}}
{production_script}"#
    )
}

/// 验证真机 PowerShell 5.1 中 4 级重启优先级均以普通用户令牌命中且清理历史失败标记。
#[cfg(windows)]
#[test]
fn windows_powershell_relaunch_honors_all_four_priority_levels_as_medium_user() {
    use nndesk_infrastructure::updater::spawn_windows_powershell_apply_script;

    let temp = tempfile::tempdir().expect("tempdir");
    let pid = exited_windows_pid();

    // 准备 4 个层级的目录与可执行文件占位符。
    let p1_dir = temp.path().join("p1_install_dir");
    let p2_dir = temp.path().join("p2_hklm_reg_dir");
    let p3_pf_root = temp.path().join("p3_program_files");
    let p3_dir = p3_pf_root.join("nnDesk");
    let p4_dir = temp.path().join("p4_legacy_fallback");
    for dir in [&p1_dir, &p2_dir, &p3_dir, &p4_dir] {
        fs::create_dir_all(dir).unwrap();
    }

    let p1_exe = p1_dir.join("nnDesk.exe");
    let p2_exe = p2_dir.join("nnDesk.exe");
    let p3_exe = p3_dir.join("nnDesk.exe");
    let p4_exe = p4_dir.join("nnDesk.exe");
    for exe in [&p1_exe, &p2_exe, &p3_exe, &p4_exe] {
        fs::write(exe, b"MZ").unwrap();
    }

    // 依次测试第 1、2、3、4 级命中：每次移除前序优先级文件/目录，验证精确落入下一优先级且无 RunAs 动词。
    for (case_idx, target_dir, reg_dir, expected_exe) in [
        (
            1,
            Some(p1_dir.as_path()),
            Some(format!("\"{}\\\"", p2_dir.display())),
            &p1_exe,
        ),
        (
            2,
            None,
            Some(format!("\"{}\\\"", p2_dir.display())),
            &p2_exe,
        ),
        (3, None, None, &p3_exe),
        (4, None, None, &p4_exe),
    ] {
        if case_idx == 4 {
            fs::remove_file(&p3_exe).unwrap();
        }
        let updates_root = temp.path().join(format!("updates-{case_idx}"));
        let staging_dir = updates_root.join("staging");
        fs::create_dir_all(&staging_dir).unwrap();
        let fake_setup = staging_dir.join("ok-setup.cmd");
        fs::write(&fake_setup, "@echo off\r\nexit /b 0\r\n").unwrap();
        let install_log = updates_root.join("last-install.log");
        // 预置陈旧错误文件，验证升级成功后也会一并清理。
        fs::write(updates_root.join(LAST_UPDATE_ERROR_FILE_NAME), "old error").unwrap();

        let runas_rec = temp.path().join(format!("runas-{case_idx}.txt"));
        let launch_rec = temp.path().join(format!("launch-{case_idx}.txt"));
        let prod_script = render_windows_installer_script(
            pid,
            &fake_setup,
            &staging_dir,
            &p4_exe,
            target_dir,
            Some(&install_log),
        );
        let harness = build_isolated_ps_harness(
            &prod_script,
            false,
            reg_dir.as_deref(),
            &p3_pf_root,
            &runas_rec,
            &launch_rec,
        );

        let mut child = spawn_windows_powershell_apply_script(&updates_root, pid, &harness)
            .expect("spawn powershell");
        assert!(child.wait().expect("wait ps").success());

        let runas_line = fs::read_to_string(&runas_rec).expect("runas recorded");
        assert!(
            runas_line
                .trim_start_matches('\u{feff}')
                .starts_with("RunAs|"),
            "case {case_idx}: installer must run with -Verb RunAs"
        );
        let launched_line = fs::read_to_string(&launch_rec).expect("relaunch recorded");
        assert_eq!(
            launched_line.trim_start_matches('\u{feff}').trim(),
            format!("|{}", expected_exe.display()),
            "case {case_idx}: relaunch must have empty Verb (normal user) and hit priority {case_idx}"
        );
        assert_eq!(
            take_last_update_failure_notice(&updates_root),
            None,
            "case {case_idx}: successful upgrade must clean stale last-update-error.txt"
        );
    }
}

/// 验证 UAC 取消（1223）与安装器非零中止均写出一次性失败回显并恢复旧版客户端。
#[cfg(windows)]
#[test]
fn windows_powershell_records_failure_notice_and_relaunches_fallback_on_uac_cancel_or_abort() {
    use nndesk_infrastructure::updater::spawn_windows_powershell_apply_script;

    let temp = tempfile::tempdir().expect("tempdir");
    let pid = exited_windows_pid();
    let mock_pf = temp.path().join("empty_pf");
    fs::create_dir_all(&mock_pf).unwrap();
    let fallback_exe = temp.path().join("old-nnDesk.exe");
    fs::write(&fallback_exe, b"MZ-old").unwrap();

    // 场景 A：用户在 UAC 弹窗点击“否”（抛出 Win32Exception 1223）。
    {
        let updates_root = temp.path().join("updates-uac-cancel");
        let staging_dir = updates_root.join("staging");
        fs::create_dir_all(&staging_dir).unwrap();
        let fake_setup = staging_dir.join("never-runs.cmd");
        fs::write(&fake_setup, "@echo off\r\nexit /b 0\r\n").unwrap();
        let install_log = updates_root.join("last-install.log");

        let runas_rec = temp.path().join("runas-cancel.txt");
        let launch_rec = temp.path().join("launch-cancel.txt");
        let prod_script = render_windows_installer_script(
            pid,
            &fake_setup,
            &staging_dir,
            &fallback_exe,
            None,
            Some(&install_log),
        );
        let harness =
            build_isolated_ps_harness(&prod_script, true, None, &mock_pf, &runas_rec, &launch_rec);

        let mut child = spawn_windows_powershell_apply_script(&updates_root, pid, &harness)
            .expect("spawn powershell");
        assert!(child.wait().expect("wait ps").success());

        let launched = fs::read_to_string(&launch_rec).expect("fallback launched");
        assert_eq!(
            launched.trim_start_matches('\u{feff}').trim(),
            format!("|{}", fallback_exe.display()),
            "UAC 取消后必须以普通用户态恢复拉起 fallbackExe"
        );
        let notice =
            take_last_update_failure_notice(&updates_root).expect("UAC 取消必须写出错误提示");
        assert!(
            notice.contains("UAC") && notice.contains("1223"),
            "notice={notice}"
        );
        assert_eq!(take_last_update_failure_notice(&updates_root), None);
        assert!(!staging_dir.exists());
    }

    // 场景 B：安装器已写出半截 last-install.log 后以非零退出码（2）中止。
    {
        let updates_root = temp.path().join("updates-inno-abort");
        let staging_dir = updates_root.join("staging");
        fs::create_dir_all(&staging_dir).unwrap();
        let install_log = updates_root.join("last-install.log");
        let fake_setup = staging_dir.join("abort-setup.cmd");
        fs::write(
            &fake_setup,
            format!(
                "@echo off\r\necho EAbort > \"{}\"\r\nexit /b 2\r\n",
                install_log.display()
            ),
        )
        .unwrap();

        let runas_rec = temp.path().join("runas-abort.txt");
        let launch_rec = temp.path().join("launch-abort.txt");
        let prod_script = render_windows_installer_script(
            pid,
            &fake_setup,
            &staging_dir,
            &fallback_exe,
            None,
            Some(&install_log),
        );
        let harness =
            build_isolated_ps_harness(&prod_script, false, None, &mock_pf, &runas_rec, &launch_rec);

        let mut child = spawn_windows_powershell_apply_script(&updates_root, pid, &harness)
            .expect("spawn powershell");
        assert!(child.wait().expect("wait ps").success());

        let launched = fs::read_to_string(&launch_rec).expect("fallback launched");
        assert_eq!(
            launched.trim_start_matches('\u{feff}').trim(),
            format!("|{}", fallback_exe.display())
        );
        // Inno 产出的原始日志必须被保留不被覆盖，且同目录写出 last-update-error.txt。
        let kept_log = fs::read_to_string(&install_log).expect("inno log preserved");
        assert!(kept_log.contains("EAbort"));
        let notice =
            take_last_update_failure_notice(&updates_root).expect("非零退出码必须写出错误提示");
        assert!(notice.contains('2'), "notice={notice}");
        assert_eq!(take_last_update_failure_notice(&updates_root), None);
    }
}

/// 验证含 Unicode 智能弯引号（`‘`/`’`）、ASCII 单引号、`$`、空格与中文的路径在真实 PS 5.1 中零解析错误并完整执行，
/// 同时验证 `Process::Start` 真实异常链可直接提取 `Win32Exception` 而不被 PS 5.1 吞掉。
#[cfg(windows)]
#[test]
fn windows_powershell_handles_smart_quotes_special_chars_and_real_win32_exception_chain() {
    use nndesk_infrastructure::updater::spawn_windows_powershell_apply_script;

    let temp = tempfile::tempdir().expect("tempdir");
    let pid = exited_windows_pid();
    let tricky_root = temp.path().join("O’Brien ‘测试’ $1 (nnDesk)'s");
    let updates_root = tricky_root.join("updates");
    let staging_dir = updates_root.join("staging");
    let install_dir = tricky_root.join("Program Files").join("nnDesk");
    fs::create_dir_all(&staging_dir).unwrap();
    fs::create_dir_all(&install_dir).unwrap();

    let installed_exe = install_dir.join("nnDesk.exe");
    fs::write(&installed_exe, b"MZ-new").unwrap();
    let fake_setup = staging_dir.join("ok-setup.cmd");
    fs::write(&fake_setup, "@echo off\r\nexit /b 0\r\n").unwrap();
    let install_log = updates_root.join("last-install.log");

    let runas_rec = temp.path().join("tricky-runas.txt");
    let launch_rec = temp.path().join("tricky-launch.txt");
    let mock_pf = temp.path().join("tricky-pf");
    fs::create_dir_all(&mock_pf).unwrap();

    let prod_script = render_windows_installer_script(
        pid,
        &fake_setup,
        &staging_dir,
        &installed_exe,
        Some(&install_dir),
        Some(&install_log),
    );
    let harness =
        build_isolated_ps_harness(&prod_script, false, None, &mock_pf, &runas_rec, &launch_rec);
    let mut child = spawn_windows_powershell_apply_script(&updates_root, pid, &harness)
        .expect("spawn powershell");
    assert!(
        child.wait().expect("wait ps").success(),
        "含智能弯引号/单引号/$ 的路径在真实 PS 5.1 中必须成功执行无解析崩溃"
    );
    let launched = fs::read_to_string(&launch_rec).expect("launch recorded");
    assert_eq!(
        launched.trim_start_matches('\u{feff}').trim(),
        format!("|{}", installed_exe.display())
    );

    // 真实调用生产脚本内置 `Invoke-NnDeskElevatedSetup` 指向不存在的可执行文件，验证真实 PS 5.1
    // `[System.Diagnostics.Process]::Start($psi)` 保留 `Win32Exception(ERROR_FILE_NOT_FOUND = 2)` 而非退化为 1。
    let err_updates = temp.path().join("real-win32ex-updates");
    let err_staging = err_updates.join("staging");
    fs::create_dir_all(&err_staging).unwrap();
    let missing_setup = err_staging.join("definitely-missing-nndesk-setup.exe");
    let err_log = err_updates.join("last-install.log");
    let real_script = render_windows_installer_script(
        pid,
        &missing_setup,
        &err_staging,
        &installed_exe,
        None,
        Some(&err_log),
    );
    let launch_rec2 = temp.path().join("real-win32ex-launch.txt");
    let launch_rec2_esc = launch_rec2.to_string_lossy().replace('\'', "''");
    let only_stub_relaunch = format!(
        "function Start-Process {{ param([string]$FilePath, [string]$Verb, [string]$WorkingDirectory) Set-Content -LiteralPath '{launch_rec2_esc}' -Value \"$Verb|$FilePath\" -Encoding UTF8 }}\n{real_script}"
    );
    let mut child2 = spawn_windows_powershell_apply_script(&err_updates, pid, &only_stub_relaunch)
        .expect("spawn powershell for real win32ex");
    assert!(child2.wait().expect("wait ps 2").success());
    let notice = take_last_update_failure_notice(&err_updates)
        .expect("真实 Process::Start 失败必须写出 last-update-error.txt");
    assert!(
        notice.contains("退出码 2"),
        "真实 PS 5.1 必须沿 InnerException 链提取到 Win32Exception NativeErrorCode=2，实际：{notice}"
    );
}

/// 覆盖 `classify_windows_elevation` 的全部 4 种令牌组合，确保假提权受限令牌被准确识别。
#[test]
fn classify_windows_elevation_distinguishes_all_four_token_states() {
    assert_eq!(
        classify_windows_elevation(true, true),
        WindowsProcessElevationState::RealAdmin
    );
    assert_eq!(
        classify_windows_elevation(false, true),
        WindowsProcessElevationState::RealAdmin
    );
    assert_eq!(
        classify_windows_elevation(true, false),
        WindowsProcessElevationState::RestrictedElevatedToken
    );
    assert_eq!(
        classify_windows_elevation(false, false),
        WindowsProcessElevationState::StandardUnelevated
    );
}

/// 验证 Inno Setup 真实日志（含缺管理员权限弹窗、常规弹窗、异常行与孤立 EAbort）的诊断提取与消费拼装。
#[test]
fn extract_inno_install_log_failure_detail_and_enriches_generic_notice() {
    let real_admin_log = concat!(
        "\u{feff}",
        "2026-12-31 17:19:25.592   Log opened. (Time zone: UTC+08:00)\r\n",
        "2026-12-31 17:19:25.593   User privileges: None\r\n",
        "2026-12-31 17:19:25.593   Defaulting to OK for suppressed message box (OK):\r\n",
        "                          You must be logged in as an administrator when installing this program.\r\n",
        "2026-12-31 17:19:25.593   Got EAbort exception.\r\n",
        "2026-12-31 17:19:25.593   Log closed.\r\n",
    );
    let admin_detail =
        extract_inno_install_log_failure_detail(real_admin_log).expect("admin detail");
    assert!(admin_detail.contains("管理员权限"), "detail={admin_detail}");
    assert!(admin_detail.contains("开始菜单"), "detail={admin_detail}");

    let generic_msgbox_log = concat!(
        "2026-12-31 17:19:25.593   Message box (OK):\r\n",
        "                          An error occurred while trying to replace the existing file:\r\n",
        "                          DeleteFile failed; code 5.\r\n",
        "2026-12-31 17:19:25.594   Deinitializing Setup.\r\n",
    );
    assert_eq!(
        extract_inno_install_log_failure_detail(generic_msgbox_log).as_deref(),
        Some(
            "An error occurred while trying to replace the existing file: DeleteFile failed; code 5."
        )
    );

    let exception_log = concat!(
        "2026-12-31 17:19:25.593   Exception message: Out of disk space on C:\r\n",
        "2026-12-31 17:19:25.594   Log closed.\r\n",
    );
    assert_eq!(
        extract_inno_install_log_failure_detail(exception_log).as_deref(),
        Some("Exception message: Out of disk space on C:")
    );

    // 多条 suppressed message box 共存时，应优先取最后一条真正导致中止的弹窗正文。
    let multi_msgbox_log = concat!(
        "2026-12-31 17:19:25.500   Defaulting to Yes for suppressed message box (Yes/No):\r\n",
        "                          An older version is installed. Continue?\r\n",
        "2026-12-31 17:19:25.593   Defaulting to OK for suppressed message box (OK):\r\n",
        "                          You must be logged in as an administrator when installing this program.\r\n",
        "2026-12-31 17:19:25.594   Got EAbort exception.\r\n",
    );
    let multi_detail =
        extract_inno_install_log_failure_detail(multi_msgbox_log).expect("last msgbox wins");
    assert!(
        multi_detail.contains("管理员权限"),
        "expected last msgbox detail, got={multi_detail}"
    );

    // 孤立 `Got EAbort exception.` 不应返回噪音详情。
    assert_eq!(
        extract_inno_install_log_failure_detail(
            "2026-12-31 17:19:25.593   Got EAbort exception.\n"
        ),
        None
    );

    // 验证 take_last_update_failure_notice 仅对笼统退出码提示附加 last-install.log 诊断，且保留日志文件。
    let temp = tempfile::tempdir().expect("tempdir");
    let updates_root = temp.path().join("updates");
    fs::create_dir_all(&updates_root).unwrap();
    let log_path = updates_root.join("last-install.log");
    let err_path = updates_root.join(LAST_UPDATE_ERROR_FILE_NAME);

    fs::write(&log_path, real_admin_log).unwrap();
    fs::write(&err_path, "\u{feff}升级安装程序未完成（退出码 1）\r\n").unwrap();
    let enriched = take_last_update_failure_notice(&updates_root).expect("enriched notice");
    assert!(
        enriched.starts_with("升级安装程序未完成（退出码 1）：") && enriched.contains("管理员权限"),
        "enriched={enriched}"
    );
    assert!(
        log_path.exists(),
        "消费失败提示后必须保留 last-install.log 供排查"
    );

    // UAC 1223 提示保持原样不被 last-install.log 干扰。
    fs::write(&err_path, "用户取消了 UAC 管理员提权确认（退出码 1223）").unwrap();
    let uac_notice = take_last_update_failure_notice(&updates_root).expect("uac notice");
    assert_eq!(uac_notice, "用户取消了 UAC 管理员提权确认（退出码 1223）");
}

/// 验证真机 Windows 权级探测可用，且带启动确认标记与取消哨兵的协调脚本在真实 PS 5.1 中完整闭环。
#[cfg(windows)]
#[test]
fn windows_elevation_probe_and_startup_ack_script_lifecycle() {
    use nndesk_infrastructure::{
        platform::win_elevation::current_process_elevation_state,
        updater::{
            render_windows_installer_script_with_ack, spawn_windows_powershell_apply_script,
        },
    };

    let state = current_process_elevation_state().expect("probe current process elevation");
    assert!(matches!(
        state,
        WindowsProcessElevationState::RealAdmin
            | WindowsProcessElevationState::StandardUnelevated
            | WindowsProcessElevationState::RestrictedElevatedToken
    ));

    let temp = tempfile::tempdir().expect("tempdir");
    let pid = exited_windows_pid();
    let updates_root = temp.path().join("updates");
    let staging_dir = updates_root.join("staging");
    let mock_pf = temp.path().join("pf");
    fs::create_dir_all(&staging_dir).unwrap();
    fs::create_dir_all(&mock_pf).unwrap();

    let ack_path = updates_root.join("apply").join("startup-ack.txt");
    let ack_seen_marker = temp.path().join("ack-seen.txt");
    let fake_setup = staging_dir.join("ok.cmd");
    // 模拟安装器运行期间观测 startup-ack.txt 是否已写出。
    fs::write(
        &fake_setup,
        format!(
            "@echo off\r\nif exist \"{}\" echo SEEN > \"{}\"\r\nexit /b 0\r\n",
            ack_path.display(),
            ack_seen_marker.display()
        ),
    )
    .unwrap();
    let fallback_exe = temp.path().join("old-nnDesk.exe");
    fs::write(&fallback_exe, b"MZ").unwrap();
    let runas_rec = temp.path().join("ack-runas.txt");
    let launch_rec = temp.path().join("ack-launch.txt");

    let prod_script = render_windows_installer_script_with_ack(
        pid,
        &fake_setup,
        &staging_dir,
        &fallback_exe,
        None,
        None,
        Some(&ack_path),
    );
    assert!(prod_script.contains("$startupCancelFile"));
    assert!(prod_script.contains("if (-not $abortedByCancel)"));
    let harness =
        build_isolated_ps_harness(&prod_script, false, None, &mock_pf, &runas_rec, &launch_rec);
    let mut child = spawn_windows_powershell_apply_script(&updates_root, pid, &harness)
        .expect("spawn powershell with ack");
    assert!(child.wait().expect("wait ps").success());

    let seen = fs::read_to_string(&ack_seen_marker).expect("ack file must exist before setup");
    assert!(seen.contains("SEEN"));
    assert!(
        !ack_path.exists(),
        "finally 块必须清理 startup-ack.txt 避免残留"
    );

    // 取消哨兵回归：若 timeout 已写出 .cancel，晚到的协调脚本不得执行安装或删除 stagingDir。
    let cancel_updates = temp.path().join("updates-canceled");
    let cancel_staging = cancel_updates.join("staging");
    let cancel_apply = cancel_updates.join("apply");
    fs::create_dir_all(&cancel_staging).unwrap();
    fs::create_dir_all(&cancel_apply).unwrap();
    let payload_keep = cancel_staging.join("keep.bin");
    fs::write(&payload_keep, b"keep").unwrap();
    let cancel_ack = cancel_apply.join("late-ack.txt");
    let cancel_sentinel = cancel_ack.with_extension("cancel");
    fs::write(&cancel_sentinel, b"canceled").unwrap();
    let cancel_runas = temp.path().join("cancel-runas.txt");
    let cancel_launch = temp.path().join("cancel-launch.txt");
    let cancel_script = render_windows_installer_script_with_ack(
        pid,
        &fake_setup,
        &cancel_staging,
        &fallback_exe,
        None,
        None,
        Some(&cancel_ack),
    );
    let cancel_harness = build_isolated_ps_harness(
        &cancel_script,
        false,
        None,
        &mock_pf,
        &cancel_runas,
        &cancel_launch,
    );
    let mut cancel_child =
        spawn_windows_powershell_apply_script(&cancel_updates, pid, &cancel_harness)
            .expect("spawn canceled powershell");
    assert!(cancel_child.wait().expect("wait canceled ps").success());
    assert!(!cancel_runas.exists(), "取消哨兵存在时不得启动安装程序");
    assert!(
        payload_keep.exists(),
        "取消哨兵存在时不得删除 stagingDir 载荷"
    );
    assert!(!cancel_ack.exists());
    assert!(!cancel_sentinel.exists());
}

/// 探测当前桌面外壳窗口（`GetShellWindow()`）所属 `explorer.exe` 进程的真实管理员令牌状态。
///
/// 设计原因：标准 UAC（`EnableLUA=1`）桌面上 `explorer.exe` 为非提权普通令牌，而在 GitHub Actions
/// `windows-latest`（`EnableLUA=0` 的 `runneradmin`）上外壳本身即以管理员令牌运行。
/// COM `IShellDispatch2::ShellExecute` 忠实继承外壳令牌，因此断言目标应为外壳自身真实态。
/// 返回 `None` 表示当前会话无桌面外壳窗口（应跳过测试）；全部句柄与 SID 由 RAII 守卫释放。
#[cfg(windows)]
fn probe_explorer_shell_is_admin() -> Option<bool> {
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{AllocateAndInitializeSid, FreeSid, PSID, SECURITY_NT_AUTHORITY, TOKEN_QUERY},
        System::{
            SystemServices::{DOMAIN_ALIAS_RID_ADMINS, SECURITY_BUILTIN_DOMAIN_RID},
            Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
        },
        UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId},
    };

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        /// 测试结束或早退时释放 Windows 内核句柄，防止句柄泄漏。
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: 句柄由 `OpenProcess` 或 `OpenProcessToken` 成功返回并由本守卫独占。
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct OwnedSid(PSID);
    impl Drop for OwnedSid {
        /// 释放 `AllocateAndInitializeSid` 分配的安全标识符内存。
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: SID 由 `AllocateAndInitializeSid` 成功分配并由本守卫独占。
                unsafe {
                    let _ = FreeSid(self.0);
                }
            }
        }
    }

    // SAFETY: Win32 查询当前桌面外壳窗口句柄，无副作用。
    let shell_hwnd = unsafe { GetShellWindow() };
    if shell_hwnd.is_invalid() {
        return None;
    }
    let mut shell_pid = 0_u32;
    // SAFETY: `shell_hwnd` 已判非无效，`shell_pid` 为栈上有效可写变量。
    unsafe {
        GetWindowThreadProcessId(shell_hwnd, Some(&mut shell_pid));
    }
    if shell_pid == 0 {
        return None;
    }
    // SAFETY: 仅请求只读最小信息权限查询外壳进程令牌。
    let proc_handle = OwnedHandle(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, shell_pid) }
            .expect("打开桌面外壳进程查询句柄失败"),
    );
    let mut raw_token = HANDLE::default();
    // SAFETY: `proc_handle.0` 有效且 `raw_token` 为栈上输出槽位。
    unsafe { OpenProcessToken(proc_handle.0, TOKEN_QUERY, &mut raw_token) }
        .expect("打开桌面外壳进程令牌失败");
    let token_handle = OwnedHandle(raw_token);

    let mut raw_sid = PSID::default();
    // SAFETY: 构造标准 `BUILTIN\Administrators` SID，成功返回后由 `OwnedSid` 托管释放。
    unsafe {
        AllocateAndInitializeSid(
            &SECURITY_NT_AUTHORITY,
            2,
            SECURITY_BUILTIN_DOMAIN_RID as u32,
            DOMAIN_ALIAS_RID_ADMINS as u32,
            0,
            0,
            0,
            0,
            0,
            0,
            &mut raw_sid,
        )
    }
    .expect("构造 Administrators SID 失败");
    let admin_sid = OwnedSid(raw_sid);

    // 直接通过 `TOKEN_QUERY` 查询 `TokenGroups`，核验 `Administrators` SID 是否处于启用且非 DENY_ONLY 状态；
    // 无需 `TOKEN_DUPLICATE` / `DuplicateToken`，在标准 UAC 降权外壳与 `EnableLUA=0` 提权外壳上均准确可靠。
    use windows::Win32::{
        Security::{EqualSid, GetTokenInformation, TOKEN_GROUPS, TokenGroups},
        System::SystemServices::{SE_GROUP_ENABLED, SE_GROUP_USE_FOR_DENY_ONLY},
    };
    let mut needed = 0_u32;
    // SAFETY: 首次传入 `None` 缓冲以探测所需字节长度，预期返回 `ERROR_INSUFFICIENT_BUFFER`。
    let _ = unsafe { GetTokenInformation(token_handle.0, TokenGroups, None, 0, &mut needed) };
    assert!(needed > 0, "GetTokenInformation(TokenGroups) 返回空长度");
    // 使用 `Vec<u64>` 确保缓冲满足 `TOKEN_GROUPS` 的 8 字节指针自然对齐。
    let mut buf = vec![0_u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
    let buf_len = (buf.len() * std::mem::size_of::<u64>()) as u32;
    // SAFETY: `token_handle.0` 有效且缓冲可写、长度足够、8 字节对齐。
    unsafe {
        GetTokenInformation(
            token_handle.0,
            TokenGroups,
            Some(buf.as_mut_ptr().cast()),
            buf_len,
            &mut needed,
        )
    }
    .expect("查询桌面外壳进程令牌组信息失败");
    // SAFETY: `GetTokenInformation(TokenGroups)` 成功后缓冲起始为有效的变长 `TOKEN_GROUPS` 结构。
    let groups = unsafe { &*buf.as_ptr().cast::<TOKEN_GROUPS>() };
    // SAFETY: `groups.GroupCount` 由内核在刚写入的有效缓冲中返回。
    let entries =
        unsafe { std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize) };
    let is_admin = entries.iter().any(|entry| {
        let enabled = (entry.Attributes & (SE_GROUP_ENABLED as u32)) != 0
            && (entry.Attributes & (SE_GROUP_USE_FOR_DENY_ONLY as u32)) == 0;
        // SAFETY: `entry.Sid` 与 `admin_sid.0` 均指向有效的 SID。
        enabled && unsafe { EqualSid(entry.Sid, admin_sid.0) }.is_ok()
    });
    Some(is_admin)
}

/// 真实 Windows COM 集成测试：验证 Rust `windows 0.62.2` 的 Explorer 桌面外壳委托链路
/// 能拉起与当前 `explorer.exe` 外壳令牌一致的 PowerShell 子进程（标准 UAC 为 `IsAdmin=False`，
/// `EnableLUA=0` 的管理员外壳 CI runner 为 `IsAdmin=True`）。
///
/// 无头无桌面会话（如无 `explorer.exe` 的 CI runner）时优雅跳过。
#[cfg(windows)]
#[test]
fn windows_explorer_shell_launches_clean_unelevated_process() {
    use std::time::{Duration, Instant};

    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
    use nndesk_infrastructure::platform::win_elevation::{
        encode_powershell_encoded_command, launch_via_explorer_shell,
        resolve_windows_powershell_exe,
    };

    let Some(explorer_is_admin) = probe_explorer_shell_is_admin() else {
        return;
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let out_file = temp.path().join("explorer-probe.txt");
    let out_b64 = BASE64_STANDARD.encode(out_file.to_string_lossy().as_bytes());
    let ps_script = format!(
        "$p = [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{out_b64}')); $adm = (New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator); Set-Content -LiteralPath $p -Value \"IsAdmin=$adm\" -Encoding UTF8"
    );
    let encoded = encode_powershell_encoded_command(&ps_script);
    let ps_exe = resolve_windows_powershell_exe();
    let ps_args =
        format!("-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand {encoded}");

    if let Err(err) = launch_via_explorer_shell(&ps_exe, &ps_args, Some(temp.path()), "open", 0) {
        let msg = err.to_string();
        if msg.contains("查找桌面外壳窗口") || msg.contains("连接 IShellWindows") {
            return;
        }
        panic!("Explorer 桌面外壳 COM 代理启动失败：{msg}");
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if out_file.is_file() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let content = fs::read_to_string(&out_file).expect("Explorer 代理启动的探针应写出结果文件");
    let expected = if explorer_is_admin {
        "IsAdmin=True"
    } else {
        "IsAdmin=False"
    };
    assert_eq!(
        content.trim_start_matches('\u{feff}').trim(),
        expected,
        "经 Explorer 桌面外壳启动的进程应忠实继承外壳令牌权限（explorer_is_admin={explorer_is_admin}）"
    );
}
