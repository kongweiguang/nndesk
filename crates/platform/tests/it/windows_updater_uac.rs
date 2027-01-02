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
    assert!(args.iter().any(|a| a == r#"/DIR="C:\""#));
    assert_eq!(format_inno_quoted_switch("DIR", r"C:\"), r#"/DIR="C:\""#);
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

#[test]
fn acknowledge_applied_update_writes_ack_and_consumes_receipt_once() {
    use kong_updater::{
        ApplyPlanV2, InstallScope, startup_acknowledgement_matches, write_apply_plan_v2,
    };
    use kong_updater_apply::{LastUpdateReceipt, write_last_update_receipt};
    use nndesk_platform::updater::acknowledge_applied_update_and_collect_feedback;

    let tmp = TempDir::new().expect("tempdir");
    let updates_root = tmp.path().join("updates");
    let install_root = tmp.path().join("install");
    fs::create_dir_all(&install_root).expect("install root");
    let exe_path = install_root.join("nnDesk.exe");
    fs::write(&exe_path, b"MZ").expect("fake exe");

    let version_dir = updates_root.join("apply").join("v0.2.0");
    let tx_id = "nndesk-acktest0001";
    let tx_dir = version_dir
        .join(ApplyPlanV2::TRANSACTIONS_DIR_NAME)
        .join(tx_id);
    fs::create_dir_all(&tx_dir).expect("tx dir");
    let plan = ApplyPlanV2::builder(tx_id, &version_dir, &exe_path)
        .versions("0.1.62", "0.2.0")
        .install_scope(InstallScope::PerMachine)
        .artifact_metadata(
            "https://github.com/kongweiguang/nndesk/releases/download/v0.2.0/nnDesk-setup.exe",
            1024,
            "a".repeat(64),
            "windows-setup-exe",
        )
        .expected_install_root(&install_root)
        .relaunch_path(&exe_path)
        .build();
    write_apply_plan_v2(&tx_dir.join(ApplyPlanV2::PLAN_FILE_NAME), &plan).expect("write plan");

    let receipt = LastUpdateReceipt::succeeded(tx_id, "0.1.62", "0.2.0");
    write_last_update_receipt(&updates_root, &receipt).expect("write receipt");

    // 旧版本重启不得误签新版本确认标记，但仍可消费回执。
    let mismatch = acknowledge_applied_update_and_collect_feedback(&updates_root, "0.1.62");
    assert!(!mismatch.wrote_acknowledgement);
    assert_eq!(mismatch.receipt, Some(receipt.clone()));
    assert!(
        !startup_acknowledgement_matches(plan.acknowledgement_path(), "0.2.0").expect("check ack"),
        "version mismatch must not write startup acknowledgement"
    );

    // 再次写入回执后，以目标版本启动必须写入启动确认并一次性消费回执。
    write_last_update_receipt(&updates_root, &receipt).expect("rewrite receipt");
    let matched = acknowledge_applied_update_and_collect_feedback(&updates_root, "0.2.0");
    assert!(matched.wrote_acknowledgement);
    assert_eq!(matched.receipt, Some(receipt));
    assert!(
        startup_acknowledgement_matches(plan.acknowledgement_path(), "0.2.0").expect("check ack"),
        "matching target version must write startup acknowledgement"
    );

    let second = acknowledge_applied_update_and_collect_feedback(&updates_root, "0.2.0");
    assert!(second.receipt.is_none(), "receipt must be consumed once");
}
