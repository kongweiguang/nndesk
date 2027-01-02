//! `nndesk-host` CLI 参数解析、Windows 服务命令行转义、桌面分类与 RAII 虚拟屏守卫测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_host::{HostRunMode, VirtualDisplayRestoreGuard, format_usage, parse_cli_args};
use nndesk_infrastructure::{
    DesktopKind, NNDESK_SERVICE_NAME, WINDOWS_DEFAULT_DESKTOP, WINDOWS_WINLOGON_DESKTOP,
    WindowsServiceConfig, build_worker_command_line, query_host_session_snapshot,
    quote_windows_command_arg, should_use_system_token_for_desktop, validate_service_name,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 计数型虚拟显示器桩，仅记录 `restore_all` 调用次数而不触碰真实显示硬件。
#[derive(Default)]
struct CountingRestorePort {
    restore_all_calls: AtomicUsize,
}

impl VirtualDisplayPort for CountingRestorePort {
    fn create_or_activate(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        Ok(VirtualDisplayHandle {
            display_id: 1,
            slot: 0,
            mode: nndesk_domain::VirtualDisplayMode::Extend,
            token: "mock-vdd".to_owned(),
        })
    }

    fn restore_physical_topology(&self, _handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.restore_all_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// 验证全部 5 种运行/运维模式及辅助选项解析正确。
#[test]
fn cli_parses_all_supported_host_modes() -> TestResult {
    let default_opts = parse_cli_args(Vec::<&str>::new())?;
    assert_eq!(default_opts.mode, HostRunMode::RunConsole);
    assert_eq!(default_opts.service_name, NNDESK_SERVICE_NAME);

    let console = parse_cli_args([
        "--run-console",
        "--config-root",
        "C:/tmp/nndesk-iso",
        "--loopback-only",
    ])?;
    assert_eq!(console.mode, HostRunMode::RunConsole);
    assert_eq!(
        console.config_root,
        Some(PathBuf::from("C:/tmp/nndesk-iso"))
    );
    assert!(console.loopback_only);

    let service = parse_cli_args(["--run-service", "--service-name", "NNDeskCustomSvc"])?;
    assert_eq!(service.mode, HostRunMode::RunService);
    assert_eq!(service.service_name, "NNDeskCustomSvc");

    let worker = parse_cli_args([
        "--worker",
        "--session-id",
        "2",
        "--desktop",
        WINDOWS_DEFAULT_DESKTOP,
    ])?;
    assert_eq!(
        worker.mode,
        HostRunMode::RunWorker {
            session_id: Some(2),
            desktop: Some(WINDOWS_DEFAULT_DESKTOP.to_owned()),
        }
    );

    let install = parse_cli_args(["--install-service"])?;
    assert_eq!(install.mode, HostRunMode::InstallService);

    let uninstall = parse_cli_args(["--uninstall-service"])?;
    assert_eq!(uninstall.mode, HostRunMode::UninstallService);

    let help = parse_cli_args(["--help"])?;
    assert_eq!(help.mode, HostRunMode::ShowHelp);

    let setup_vdd_default = parse_cli_args(["--setup-vdd"])?;
    assert_eq!(
        setup_vdd_default.mode,
        HostRunMode::SetupVdd { driver_dir: None }
    );

    let setup_vdd_custom =
        parse_cli_args(["--setup-vdd", "--driver-dir", "C:/nnDesk/drivers/vdd"])?;
    assert_eq!(
        setup_vdd_custom.mode,
        HostRunMode::SetupVdd {
            driver_dir: Some(PathBuf::from("C:/nnDesk/drivers/vdd")),
        }
    );

    let uninstall_vdd = parse_cli_args(["--uninstall-vdd"])?;
    assert_eq!(uninstall_vdd.mode, HostRunMode::UninstallVdd);

    let setup_steam = parse_cli_args(["--setup-steam-audio"])?;
    assert_eq!(setup_steam.mode, HostRunMode::SetupSteamAudio);

    let usage = format_usage();
    assert!(usage.contains("--setup-vdd"));
    assert!(usage.contains("--uninstall-vdd"));
    assert!(usage.contains("--setup-steam-audio"));
    assert!(usage.contains("--driver-dir"));
    Ok(())
}

/// 验证互斥模式、非法参数与注入型服务名均在解析阶段明确拒绝。
#[test]
fn cli_rejects_mutually_exclusive_and_invalid_arguments() {
    assert!(parse_cli_args(["--run-console", "--run-service"]).is_err());
    assert!(parse_cli_args(["--install-service", "--uninstall-service"]).is_err());
    assert!(parse_cli_args(["--setup-vdd", "--uninstall-vdd"]).is_err());
    assert!(parse_cli_args(["--setup-vdd", "--setup-steam-audio"]).is_err());
    assert!(parse_cli_args(["--uninstall-vdd", "--setup-steam-audio"]).is_err());
    assert!(parse_cli_args(["--run-console", "--setup-vdd"]).is_err());
    assert!(parse_cli_args(["--run-console", "--driver-dir", "C:/vdd"]).is_err());
    assert!(parse_cli_args(["--setup-steam-audio", "--driver-dir", "C:/vdd"]).is_err());
    assert!(parse_cli_args(["--setup-vdd", "--driver-dir"]).is_err());
    assert!(parse_cli_args(["--setup-vdd", "--driver-dir", "   "]).is_err());
    assert!(parse_cli_args(["--setup-vdd", "--session-id", "1"]).is_err());
    assert!(parse_cli_args(["--run-console", "--session-id", "1"]).is_err());
    assert!(parse_cli_args(["--worker", "--session-id", "abc"]).is_err());
    assert!(parse_cli_args(["--unknown-flag"]).is_err());
    assert!(parse_cli_args(["--service-name", "bad name & calc"]).is_err());
    assert!(validate_service_name("NNDesk_Host-01").is_ok());
    assert!(validate_service_name("bad\"svc").is_err());
}

/// 验证 SCM 服务启动命令行与 Session 0 Worker 命令行安全转义。
#[test]
fn service_and_worker_command_lines_quote_paths_safely() -> TestResult {
    let svc_cfg = WindowsServiceConfig {
        service_name: "NNDeskHostService".to_owned(),
        display_name: "NNDesk Host".to_owned(),
        binary_path: PathBuf::from("C:/Program Files/NNDesk/nndesk-host.exe"),
        config_root: Some(PathBuf::from("C:/ProgramData/NNDesk Data")),
    };
    let svc_cmd = svc_cfg.build_service_command_line()?;
    assert!(svc_cmd.starts_with("\"C:/Program Files/NNDesk/nndesk-host.exe\" --run-service"));
    assert!(svc_cmd.contains("--config-root \"C:/ProgramData/NNDesk Data\""));

    let worker_cmd = build_worker_command_line(
        &PathBuf::from("C:/Program Files/NNDesk/nndesk-host.exe"),
        &[
            "--worker".to_owned(),
            "--session-id".to_owned(),
            "1".to_owned(),
            "--desktop".to_owned(),
            WINDOWS_DEFAULT_DESKTOP.to_owned(),
        ],
    )?;
    assert!(worker_cmd.contains("--worker --session-id 1 --desktop winsta0\\default"));

    // 回归验证 Win32 `CommandLineToArgvW` 对尾随反斜杠与内嵌双引号的严格反斜杠加倍转义规则。
    assert_eq!(
        quote_windows_command_arg("C:\\ProgramData\\NNDesk Data\\", false)?,
        "\"C:\\ProgramData\\NNDesk Data\\\\\""
    );
    assert_eq!(
        quote_windows_command_arg("arg with \\\"quote\\\"\\\\", false)?,
        "\"arg with \\\\\\\"quote\\\\\\\"\\\\\\\\\""
    );
    assert_eq!(quote_windows_command_arg("", false)?, "\"\"");
    assert_eq!(
        quote_windows_command_arg("simple-arg", false)?,
        "simple-arg"
    );
    assert_eq!(
        quote_windows_command_arg("C:\\Dir\\", true)?,
        "\"C:\\Dir\\\\\""
    );
    assert!(quote_windows_command_arg("bad\0arg", false).is_err());

    let trailing_slash_cfg = WindowsServiceConfig {
        service_name: "NNDeskHostService".to_owned(),
        display_name: "NNDesk Host".to_owned(),
        binary_path: PathBuf::from("C:\\Program Files\\NNDesk\\nndesk-host.exe"),
        config_root: Some(PathBuf::from("C:\\ProgramData\\NNDesk Data\\")),
    };
    let trailing_cmd = trailing_slash_cfg.build_service_command_line()?;
    assert!(trailing_cmd.contains("--config-root \"C:\\ProgramData\\NNDesk Data\\\\\""));
    Ok(())
}

/// 验证输入桌面分类、安全桌面令牌选择策略与只读宿主会话快照采集安全无副作用。
#[test]
fn desktop_classification_and_readonly_session_snapshot_work() {
    assert_eq!(
        DesktopKind::from_desktop_name("Default"),
        DesktopKind::InteractiveDefault
    );
    assert!(DesktopKind::from_desktop_name("Winlogon").is_secure());
    assert_eq!(
        DesktopKind::from_desktop_name("Screen-saver"),
        DesktopKind::ScreenSaver
    );
    assert_eq!(
        DesktopKind::from_desktop_name(""),
        DesktopKind::Disconnected
    );
    assert!(should_use_system_token_for_desktop(
        WINDOWS_WINLOGON_DESKTOP
    ));
    assert!(should_use_system_token_for_desktop("WINSTA0\\WINLOGON"));
    assert!(!should_use_system_token_for_desktop(
        WINDOWS_DEFAULT_DESKTOP
    ));

    // 真实只读探测当前宿主会话快照，验证不崩溃。
    let _snapshot = query_host_session_snapshot();
}

/// 验证 RAII `VirtualDisplayRestoreGuard` 离开作用域时无条件触发 `restore_all()`。
#[test]
fn virtual_display_restore_guard_invokes_restore_all_on_drop() {
    let port = Arc::new(CountingRestorePort::default());
    {
        let _guard =
            VirtualDisplayRestoreGuard::new(Arc::clone(&port) as Arc<dyn VirtualDisplayPort>);
        assert_eq!(port.restore_all_calls.load(Ordering::SeqCst), 0);
    }
    assert_eq!(port.restore_all_calls.load(Ordering::SeqCst), 1);
}
