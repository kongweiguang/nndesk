//! Windows 服务安装/启动轮询判定与 UAC 提权诊断协议外部回归测试（零 SCM 与真实目录副作用）。
//!
//! @author kongweiguang


use std::{error::Error, path::Path};

use nndesk_infrastructure::{
    ELEVATED_DIAG_DIR_SDDL, ELEVATED_OP_DIAGNOSTIC_FILENAME, ElevatedOpDiagnostic,
    ExplorerElevatedTrampolineResult, HOST_INSTALL_SERVICE_ARG, SERVICE_DATA_DIR_SDDL,
    ServiceStartPollOutcome, classify_service_start_poll, extract_matching_elevated_error,
    format_elevated_setup_exit_error, format_service_win32_error,
    parse_explorer_elevated_trampoline_result, should_harden_service_parent_dir,
    write_elevated_op_diagnostic_to_path,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 覆盖诊断 JSON 的精确匹配、失配过滤、异常文本与多字节中文 480 字符边界截断。
#[test]
fn extract_matching_elevated_error_enforces_pid_action_and_utf8_bounds() -> TestResult {
    let matched = serde_json::to_string(&ElevatedOpDiagnostic {
        pid: 4242,
        action: HOST_INSTALL_SERVICE_ARG.to_owned(),
        timestamp_unix_ms: 1_700_000_000_000,
        ok: false,
        error: Some("  服务启动失败（Win32=5）  ".to_owned()),
    })?;
    assert_eq!(
        extract_matching_elevated_error(&matched, 4242, HOST_INSTALL_SERVICE_ARG),
        Some("服务启动失败（Win32=5）".to_owned())
    );
    // PID 与动作必须严格匹配，防止误读陈旧诊断。
    assert_eq!(
        extract_matching_elevated_error(&matched, 9999, HOST_INSTALL_SERVICE_ARG),
        None
    );
    assert_eq!(
        extract_matching_elevated_error(&matched, 4242, "--setup-vdd"),
        None
    );

    let ok_json = serde_json::to_string(&ElevatedOpDiagnostic {
        pid: 4242,
        action: HOST_INSTALL_SERVICE_ARG.to_owned(),
        timestamp_unix_ms: 1_700_000_000_001,
        ok: true,
        error: Some("不应返回成功记录里的文本".to_owned()),
    })?;
    assert_eq!(
        extract_matching_elevated_error(&ok_json, 4242, HOST_INSTALL_SERVICE_ARG),
        None
    );

    assert_eq!(
        extract_matching_elevated_error("{not-valid-json", 4242, HOST_INSTALL_SERVICE_ARG),
        None
    );

    let blank_json = serde_json::to_string(&ElevatedOpDiagnostic {
        pid: 4242,
        action: HOST_INSTALL_SERVICE_ARG.to_owned(),
        timestamp_unix_ms: 1_700_000_000_002,
        ok: false,
        error: Some("   \n\t  ".to_owned()),
    })?;
    assert_eq!(
        extract_matching_elevated_error(&blank_json, 4242, HOST_INSTALL_SERVICE_ARG),
        None
    );

    // 超过 480 个中文多字节字符时必须按 Unicode 字符边界安全截断。
    let long_cn = "权".repeat(520);
    let long_json = serde_json::to_string(&ElevatedOpDiagnostic {
        pid: 5150,
        action: HOST_INSTALL_SERVICE_ARG.to_owned(),
        timestamp_unix_ms: 1_700_000_000_003,
        ok: false,
        error: Some(long_cn),
    })?;
    let truncated = extract_matching_elevated_error(&long_json, 5150, HOST_INSTALL_SERVICE_ARG)
        .ok_or("应返回截断后的中文诊断文本")?;
    assert_eq!(truncated.chars().count(), 480);
    assert!(truncated.chars().all(|ch| ch == '权'));
    Ok(())
}

/// 验证子进程非零退出格式化在有诊断、NTSTATUS 与普通退出码三条分支的文案契约。
#[test]
fn format_elevated_setup_exit_error_distinguishes_detail_ntstatus_and_plain_code() {
    let with_detail =
        format_elevated_setup_exit_error(HOST_INSTALL_SERVICE_ARG, 1, Some("拒绝访问目录"));
    assert_eq!(with_detail, "拒绝访问目录（子进程退出码 1）");

    let ntstatus = format_elevated_setup_exit_error(HOST_INSTALL_SERVICE_ARG, 0xC000_0135, None);
    assert!(ntstatus.contains(HOST_INSTALL_SERVICE_ARG));
    assert!(ntstatus.contains("0xC0000135"));

    let plain = format_elevated_setup_exit_error(HOST_INSTALL_SERVICE_ARG, 1, None);
    assert!(plain.contains(HOST_INSTALL_SERVICE_ARG));
    assert!(plain.contains("退出码 1"));
    assert!(!plain.contains("0x"));
}

/// 覆盖服务启动轮询判定状态机：运行中、过渡态、带错停止、启动后跌落与连续停止阈值。
#[test]
fn classify_service_start_poll_covers_all_transitions() {
    const STOPPED: u32 = 1;
    const START_PENDING: u32 = 2;
    const RUNNING: u32 = 4;

    assert_eq!(
        classify_service_start_poll("NNDeskHostService", RUNNING, 0, 0, false, 0),
        ServiceStartPollOutcome::Running
    );
    assert_eq!(
        classify_service_start_poll("NNDeskHostService", START_PENDING, 0, 0, true, 0),
        ServiceStartPollOutcome::Pending
    );

    match classify_service_start_poll("NNDeskHostService", STOPPED, 1067, 0, false, 1) {
        ServiceStartPollOutcome::Failed { reason } => {
            assert!(reason.contains("win32_exit=1067"));
        }
        other => panic!("非零 Win32 退出码应立即判失败，实际={other:?}"),
    }
    match classify_service_start_poll("NNDeskHostService", STOPPED, 0, 77, false, 1) {
        ServiceStartPollOutcome::Failed { reason } => {
            assert!(reason.contains("service_exit=77"));
        }
        other => panic!("非零服务专属退出码应立即判失败，实际={other:?}"),
    }
    assert!(matches!(
        classify_service_start_poll("NNDeskHostService", STOPPED, 0, 0, true, 1),
        ServiceStartPollOutcome::Failed { .. }
    ));

    // 无错误码且未经历 START_PENDING 时前 5 拍允许观察，第 6 拍及时判失败。
    for poll in 1..=5 {
        assert_eq!(
            classify_service_start_poll("NNDeskHostService", STOPPED, 0, 0, false, poll),
            ServiceStartPollOutcome::Pending,
            "第 {poll} 拍应继续观察"
        );
    }
    assert!(matches!(
        classify_service_start_poll("NNDeskHostService", STOPPED, 0, 0, false, 6),
        ServiceStartPollOutcome::Failed { .. }
    ));
}

/// 验证关键 Win32 错误码（5、1072、1053 与通用错误）均输出可操作中文排查建议。
#[test]
fn format_service_win32_error_guides_common_failures() {
    let denied = format_service_win32_error("启动", "NNDeskHostService", 5, "Access denied");
    assert!(denied.contains("Win32=5"));
    assert!(denied.contains("安全软件"));
    assert!(denied.contains("LocalSystem"));

    let marked_del = format_service_win32_error("注册", "NNDeskHostService", 1072, "Marked delete");
    assert!(marked_del.contains("Win32=1072"));
    assert!(marked_del.contains("services.msc"));

    let timeout = format_service_win32_error("启动", "NNDeskHostService", 1053, "Timeout");
    assert!(timeout.contains("Win32=1053"));
    assert!(timeout.contains("超时"));

    let generic =
        format_service_win32_error("更新启动配置", "NNDeskHostService", 1069, "Logon fail");
    assert_eq!(
        generic,
        "更新启动配置 Windows 服务 NNDeskHostService 失败（Win32=1069）：Logon fail"
    );
}

/// 使用独立临时目录验证诊断记录原子写入与读回闭环，绝不触碰真实 `%ProgramData%`。
#[test]
fn write_elevated_op_diagnostic_to_path_round_trips_in_temp_dir() -> TestResult {
    let temp = tempfile::tempdir()?;
    let diag_path = temp.path().join(ELEVATED_OP_DIAGNOSTIC_FILENAME);

    write_elevated_op_diagnostic_to_path(
        &diag_path,
        7777,
        HOST_INSTALL_SERVICE_ARG,
        Err("安装服务失败：目录不可写"),
    )?;
    let raw_err = std::fs::read_to_string(&diag_path)?;
    assert_eq!(
        extract_matching_elevated_error(&raw_err, 7777, HOST_INSTALL_SERVICE_ARG),
        Some("安装服务失败：目录不可写".to_owned())
    );

    write_elevated_op_diagnostic_to_path(&diag_path, 8888, HOST_INSTALL_SERVICE_ARG, Ok(()))?;
    let raw_ok = std::fs::read_to_string(&diag_path)?;
    let parsed: ElevatedOpDiagnostic = serde_json::from_str(&raw_ok)?;
    assert_eq!(parsed.pid, 8888);
    assert_eq!(parsed.action, HOST_INSTALL_SERVICE_ARG);
    assert!(parsed.ok);
    assert_eq!(parsed.error, None);
    assert_eq!(
        extract_matching_elevated_error(&raw_ok, 8888, HOST_INSTALL_SERVICE_ARG),
        None
    );
    Ok(())
}

/// 校验服务目录与诊断目录 SDDL 常量均包含 `O:BAD:P` 所有者接管前缀，且父目录仅对 `BU` 使用 `OINP`。
#[test]
fn directory_sddl_constants_take_admin_ownership_and_isolate_subdirectories() {
    assert!(SERVICE_DATA_DIR_SDDL.starts_with("O:BAD:P"));
    assert!(SERVICE_DATA_DIR_SDDL.contains("(A;OICI;FA;;;SY)"));
    assert!(SERVICE_DATA_DIR_SDDL.contains("(A;OICI;FA;;;BA)"));
    assert!(!SERVICE_DATA_DIR_SDDL.contains("BU"));

    assert!(ELEVATED_DIAG_DIR_SDDL.starts_with("O:BAD:P"));
    assert!(ELEVATED_DIAG_DIR_SDDL.contains("(A;OINP;FR;;;BU)"));
    assert!(ELEVATED_DIAG_DIR_SDDL.contains("(A;;FRFX;;;BU)"));
    assert!(!ELEVATED_DIAG_DIR_SDDL.contains("(A;OI;FR;;;BU)"));
    assert!(!ELEVATED_DIAG_DIR_SDDL.contains("(A;OICI;FR;;;BU)"));
}

/// 验证标准 `nnDesk\host` 双层目录布局判定（大小写无关、兼容正反斜杠与尾随分隔符）。
#[test]
fn should_harden_service_parent_dir_matches_nndesk_host_layout() {
    assert!(should_harden_service_parent_dir(Path::new(
        r"C:\ProgramData\nnDesk\host"
    )));
    assert!(should_harden_service_parent_dir(Path::new(
        r"C:\ProgramData\NNDESK\HOST\"
    )));
    assert!(should_harden_service_parent_dir(Path::new(
        "/var/lib/nndesk/host"
    )));
    assert!(should_harden_service_parent_dir(Path::new(r"nnDesk\host")));

    assert!(!should_harden_service_parent_dir(Path::new(
        r"C:\CustomDir\host"
    )));
    assert!(!should_harden_service_parent_dir(Path::new(
        r"C:\ProgramData\nnDesk\other"
    )));
    assert!(!should_harden_service_parent_dir(Path::new(
        r"C:\ProgramData\nnDesk"
    )));
    assert!(!should_harden_service_parent_dir(Path::new("host")));
    assert!(!should_harden_service_parent_dir(Path::new("")));
}

/// 验证 Explorer 代理提权跳板脚本结果解析器对 BOM、成功/失败/取消（1223）及损坏文本的严格处理。
#[test]
fn parse_explorer_elevated_trampoline_result_covers_valid_and_invalid_inputs() {
    assert_eq!(
        parse_explorer_elevated_trampoline_result("\u{feff}ok|1234|0\r\n"),
        Some(ExplorerElevatedTrampolineResult::Exited {
            pid: 1234,
            exit_code: 0
        })
    );
    assert_eq!(
        parse_explorer_elevated_trampoline_result("ok|5678|5"),
        Some(ExplorerElevatedTrampolineResult::Exited {
            pid: 5678,
            exit_code: 5
        })
    );
    assert_eq!(
        parse_explorer_elevated_trampoline_result("\u{feff}err|1223|The operation was canceled"),
        Some(ExplorerElevatedTrampolineResult::LaunchFailed {
            win32_code: 1223,
            message: "The operation was canceled".to_owned()
        })
    );
    assert_eq!(
        parse_explorer_elevated_trampoline_result("err|2|File not found|extra"),
        Some(ExplorerElevatedTrampolineResult::LaunchFailed {
            win32_code: 2,
            message: "File not found|extra".to_owned()
        })
    );
    assert_eq!(parse_explorer_elevated_trampoline_result(""), None);
    assert_eq!(parse_explorer_elevated_trampoline_result("ok|bad|0"), None);
    assert_eq!(parse_explorer_elevated_trampoline_result("ok|1234"), None);
    assert_eq!(
        parse_explorer_elevated_trampoline_result("unknown|1|msg"),
        None
    );
}
