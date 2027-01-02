//! 桌面端 CLI 参数解析与 `--help` 帮助文本回归测试（覆盖 `--minimized` / `--tray` 静默启动标志）。
//!
//! @author kongweiguang

use nndesk_desktop::{
    CliAction, LaunchMode, clear_startup_error_log, format_cli_help,
    format_startup_error_dialog_body, parse_cli_args, startup_error_log_path,
    write_startup_error_log,
};

#[test]
fn parses_default_interactive_and_silent_launch_flags() {
    assert_eq!(
        parse_cli_args::<[&str; 0], _>([]),
        CliAction::Run {
            launch_mode: LaunchMode::Interactive,
            disable_hw_codec: false,
        }
    );
    assert_eq!(
        parse_cli_args(["--minimized"]),
        CliAction::Run {
            launch_mode: LaunchMode::MinimizedToTray,
            disable_hw_codec: false,
        }
    );
    assert_eq!(
        parse_cli_args(["--tray"]),
        CliAction::Run {
            launch_mode: LaunchMode::MinimizedToTray,
            disable_hw_codec: false,
        }
    );
}

#[test]
fn parses_combined_and_unknown_os_flags() {
    assert_eq!(
        parse_cli_args(["-psn_0_12345", "--disable-hw-codec", "--minimized"]),
        CliAction::Run {
            launch_mode: LaunchMode::MinimizedToTray,
            disable_hw_codec: true,
        }
    );
    assert_eq!(
        parse_cli_args(["--tray", "--disable-hw-codec"]),
        CliAction::Run {
            launch_mode: LaunchMode::MinimizedToTray,
            disable_hw_codec: true,
        }
    );
    assert_eq!(
        parse_cli_args(["--disable-hw-codec"]),
        CliAction::Run {
            launch_mode: LaunchMode::Interactive,
            disable_hw_codec: true,
        }
    );
}

#[test]
fn parses_version_and_help_flags_and_documents_silent_startup() {
    assert_eq!(parse_cli_args(["-V"]), CliAction::PrintVersion);
    assert_eq!(parse_cli_args(["--version"]), CliAction::PrintVersion);
    assert_eq!(parse_cli_args(["-h"]), CliAction::PrintHelp);
    assert_eq!(parse_cli_args(["--help"]), CliAction::PrintHelp);
    assert_eq!(
        parse_cli_args(["--minimized", "--help"]),
        CliAction::PrintHelp
    );

    let help = format_cli_help("1.2.3");
    assert!(help.contains("nnDesk 1.2.3"));
    assert!(help.contains("--minimized"));
    assert!(help.contains("--tray"));
    assert!(help.contains("--disable-hw-codec"));
}

#[test]
fn startup_error_log_writes_formats_and_clears_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("nndesk-data");
    let msg = "schema v4 rejected";

    let log_path = write_startup_error_log(&root, msg).expect("write startup error log");
    assert_eq!(log_path, startup_error_log_path(&root));
    let written = std::fs::read_to_string(&log_path).expect("read startup error log");
    assert!(written.contains(env!("CARGO_PKG_VERSION")));
    assert!(written.contains(msg));

    let formatted = format_startup_error_dialog_body(msg, Some(&root), Some(&log_path));
    assert!(formatted.contains(msg));
    assert!(formatted.contains(&root.display().to_string()));
    assert!(formatted.contains(&log_path.display().to_string()));
    assert_eq!(format_startup_error_dialog_body(msg, None, None), msg);

    clear_startup_error_log(&root);
    assert!(!log_path.exists());
    // 重复清理必须幂等且不报错。
    clear_startup_error_log(&root);
}
