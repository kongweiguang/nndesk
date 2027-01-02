//! Windows 更新提权与 Inno 日志结构化解析回归测试（基于 `kong-updater-apply`）。
//!
//! 根治说明（Bug #16）：
//! - 旧 PowerShell PID 脚本已彻底淘汰，改为独立无界面 `nndesk-update-helper.exe`；
//! - Inno Setup `/LOG` 解析返回结构化 `InnoLogFailureKind`，平台层零硬编码产品中文文案。
//!
//! @author kongweiguang

use std::{fs, path::Path};

use nndesk_platform::updater::{
    InnoLogFailureKind, LAST_UPDATE_ERROR_FILE_NAME, LastUpdateFailure, WindowsInnoOptions,
    build_inno_args, format_inno_quoted_switch, parse_inno_log_failure, take_last_update_failure,
    take_last_update_failure_notice,
};
use tempfile::TempDir;

#[test]
fn inno_options_preserve_close_suppress_and_dir_escaping() {
    let opts = WindowsInnoOptions::new(kong_updater::InstallScope::PerMachine)
        .close_applications(true)
        .suppress_msgboxes(true)
        .target_dir(r"C:\");
    let args = build_inno_args(&opts, Path::new(r"C:\temp\install.log"));
    assert!(args.iter().any(|a| a == "/CLOSEAPPLICATIONS"));
    assert!(args.iter().any(|a| a == "/SUPPRESSMSGBOXES"));
    assert!(args.iter().any(|a| a == "/NORESTART"));
    assert!(args.iter().any(|a| a == r#"/DIR="C:\\""#));
    assert_eq!(format_inno_quoted_switch("DIR", r"C:\"), r#"/DIR="C:\\""#);
}

#[test]
fn parse_inno_log_returns_structured_kind_without_product_copy() {
    let admin_log = "\
2026-04-01 12:00:01.000   Defaulting to OK for suppressed message box (OK):
                          You must be logged in as an administrator when installing this program.
";
    assert_eq!(
        parse_inno_log_failure(admin_log),
        Some(InnoLogFailureKind::AdminPrivilegeRequired)
    );

    let msgbox_log = "\
2026-04-01 12:00:01.000   Message box (OK):
                          Setup cannot write to C:\\Program Files\\nnDesk.
";
    assert!(matches!(
        parse_inno_log_failure(msgbox_log),
        Some(InnoLogFailureKind::MessageBox(detail)) if detail.contains("Setup cannot write")
    ));

    let exc_log = "2026-04-01 12:00:02.000   Exception message: Access denied.";
    assert!(matches!(
        parse_inno_log_failure(exc_log),
        Some(InnoLogFailureKind::Exception(detail)) if detail.contains("Access denied")
    ));
}

#[test]
fn take_last_update_failure_consumes_once_and_strips_bom() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    assert_eq!(take_last_update_failure(root), None);

    fs::write(
        root.join(LAST_UPDATE_ERROR_FILE_NAME),
        "\u{feff}installer exited with code 1\n",
    )
    .expect("write notice");
    assert_eq!(
        take_last_update_failure(root),
        Some(LastUpdateFailure::Message(
            "installer exited with code 1".to_owned()
        ))
    );
    assert_eq!(take_last_update_failure(root), None);

    fs::write(
        root.join(LAST_UPDATE_ERROR_FILE_NAME),
        "installer exited with code 5",
    )
    .expect("write notice");
    fs::write(
        root.join("last-install.log"),
        "2026-04-01 12:00:01.000   Defaulting to OK for suppressed message box (OK):\n                          You must be logged in as an administrator when installing this program.\n",
    )
    .expect("write log");
    assert_eq!(
        take_last_update_failure(root),
        Some(LastUpdateFailure::InnoLog(
            InnoLogFailureKind::AdminPrivilegeRequired
        ))
    );
    assert_eq!(take_last_update_failure_notice(root), None);
}
