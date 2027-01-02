//! 桌面端 CLI 参数解析与 `--help` 帮助文本回归测试（覆盖 `--minimized` / `--tray` 静默启动标志）。
//!
//! @author kongweiguang

use nndesk_desktop::{CliAction, LaunchMode, format_cli_help, parse_cli_args};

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
