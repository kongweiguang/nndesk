//! NNDesk 桌面端唯一组合根库模块：对外暴露 `DesktopRuntime`、`HostRuntimeService`、
//! `LiveViewerSession` 与桌面主启动入口 `run()`，兼顾可执行程序与真实 E2E 环回集成测试。
//!
//! @author kongweiguang

pub mod acceptance_capturer;
pub mod account_sync;
mod app_catalog;
pub mod desktop_prefs;
pub mod device_hygiene;
pub mod file_browser_client;
pub mod host_bulk;
pub mod host_control;
pub mod host_control_os;
pub mod host_ext_handlers;
pub mod host_file_security;
pub mod host_file_transfer_io;
pub mod host_fs_browser;
pub mod host_net_diag;
pub mod host_pumps;
pub mod host_service;
pub mod link_diagnostics_bridge;
#[cfg(target_os = "macos")]
mod mac_window_ops;
pub mod peer_credentials;
pub mod port_forward_runtime;
pub mod runtime;
pub mod server_client;
pub mod service_host_client;
pub mod session_bridge;
pub mod session_device_prefs;
pub mod session_window_bounds;
pub mod shared_peer;
pub mod single_instance;
mod standalone_viewer;
pub mod terminal_client;
pub mod transfer_manager;
pub mod tray;
pub mod ui_bridge;
pub mod update_manager;
pub mod viewer_clock_sync;
pub mod viewer_force_relay;
pub mod viewer_pumps;
pub mod viewer_session;
pub mod viewer_virtual_files;
pub mod viewer_wire_seq;
pub mod virtual_clip_bridge;
pub mod win_cursor_lock;
pub mod win_key_hook;
pub mod win_key_message;
pub mod win_taskbar_identity;
#[cfg(target_os = "windows")]
pub mod win_video_surface;
pub mod win_window_icon;
pub mod win_window_ops;
pub mod windowing;

use std::time::Duration;

use nndesk_application::ShutdownDeadline;
use nndesk_infrastructure::DataDirLayout;
use nndesk_transport::TransportEndpoint;
use single_instance::{SingleInstanceGuard, SingleInstanceOutcome};
use tracing::{error, info, warn};

const SHUTDOWN_BUDGET: Duration = Duration::from_secs(6);

/// 桌面端本次进程的启动模式：区分交互式打开主控台与开机自启静默驻留系统托盘。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LaunchMode {
    #[default]
    Interactive,
    MinimizedToTray,
}

/// 桌面端命令行参数解析结果，供可执行入口与外置集成测试共同复用。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CliAction {
    PrintVersion,
    PrintHelp,
    Run {
        launch_mode: LaunchMode,
        disable_hw_codec: bool,
    },
}

/// 解析桌面端 CLI 参数（支持 `-V`/`--version`、`-h`/`--help`、`--disable-hw-codec`、`--minimized` 及别名 `--tray`）。
///
/// 设计取舍：未知参数保持忽略以兼容 OS 或启动器注入的附加标记（如 macOS `-psn_*`），
/// 避免因外部未知选项阻断正常启动。
pub fn parse_cli_args<I, S>(args: I) -> CliAction
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut launch_mode = LaunchMode::Interactive;
    let mut disable_hw_codec = false;
    for arg in args {
        match arg.as_ref() {
            "--version" | "-V" => return CliAction::PrintVersion,
            "--help" | "-h" => return CliAction::PrintHelp,
            "--disable-hw-codec" => disable_hw_codec = true,
            "--minimized" | "--tray" => launch_mode = LaunchMode::MinimizedToTray,
            _ => {}
        }
    }
    CliAction::Run {
        launch_mode,
        disable_hw_codec,
    }
}

/// 构造 `--help` / `-h` 帮助文本，确保文档与 `parse_cli_args` 支持的标志严格一致。
pub fn format_cli_help(version: &str) -> String {
    nndesk_ui::i18n::tf("desktop.cli.help", &[("version", version)])
}

/// 默认交互式启动入口（兼容旧调用方，委托给 `run_with_launch_mode(LaunchMode::Interactive)`）。
pub fn run() {
    run_with_launch_mode(LaunchMode::Interactive);
}

/// 初始化结构化日志、按 `launch_mode` 执行单实例锁裁决（交互式唤醒主窗口，静默模式仅探活不弹窗）、
/// 持有 Windows 安装器检测互斥体、启动 Tokio 与六层组合根、运行原生 GPUI 窗口并在退出时执行有界优雅回收。
pub fn run_with_launch_mode(launch_mode: LaunchMode) {
    init_tracing();

    let layout = match DataDirLayout::resolve_default() {
        Ok(layout) => layout,
        Err(err) => {
            eprintln!(
                "{}",
                nndesk_ui::i18n::tf("desktop.cli.data_dir_error", &[("error", &err.to_string())])
            );
            std::process::exit(1);
        }
    };

    // 在拉起 Tokio、打开 SQLite 与绑定 Iroh 之前最先执行单实例裁决：
    // 交互式重复启动交接前台激活权并唤醒已有主控制台；静默重复启动仅 PING 探活后安静退出，避免抢焦点。
    let single_instance = match SingleInstanceGuard::acquire_or_activate_with_mode(
        layout.root(),
        launch_mode,
    ) {
        Ok(SingleInstanceOutcome::Primary(guard)) => guard,
        Ok(SingleInstanceOutcome::ActivatedExisting { primary_pid }) => {
            info!(
                primary_pid,
                "检测到已有 nnDesk 实例正在运行，已唤醒主控制台窗口，当前重复进程退出"
            );
            return;
        }
        Ok(SingleInstanceOutcome::AlreadyRunningSilent { primary_pid }) => {
            info!(
                primary_pid,
                "检测到已有 nnDesk 实例正在运行，静默启动模式不唤醒主窗口，当前重复进程安静退出"
            );
            return;
        }
        Ok(SingleInstanceOutcome::AlreadyRunningUnreachable) => {
            warn!(
                "检测到已有 nnDesk 实例持有单实例锁但未响应唤醒，为防止配置与连接冲突已放弃重复启动"
            );
            return;
        }
        Err(err) => {
            warn!("初始化单实例保护失败，降级继续启动：{err}");
            // 仅在极端文件系统异常时降级继续，避免阻断用户正常启动。
            return run_without_single_instance(layout, launch_mode);
        }
    };

    if !run_as_primary(layout, Some(single_instance), launch_mode) {
        std::process::exit(1);
    }
}

/// 极端异常回退路径：当无法在数据目录创建单实例 IPC 文件时仍允许主程序运行。
fn run_without_single_instance(layout: DataDirLayout, launch_mode: LaunchMode) {
    if !run_as_primary(layout, None, launch_mode) {
        std::process::exit(1);
    }
}

/// 作为唯一主实例执行组合根启动、原生 GPUI 事件循环与有界优雅退出回收（返回 `false` 表示启动失败）。
fn run_as_primary(
    layout: DataDirLayout,
    single_instance: Option<SingleInstanceGuard>,
    launch_mode: LaunchMode,
) -> bool {
    let _installer_mutex_guard =
        nndesk_infrastructure::updater::acquire_windows_installer_app_mutex();

    let tokio_rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-tokio")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!(
                "{}",
                nndesk_ui::i18n::tf(
                    "desktop.cli.tokio_init_error",
                    &[("error", &err.to_string())]
                )
            );
            return false;
        }
    };

    // 将组合根异步初始化与退出统一放到 Tokio 工作线程执行，确保主线程始终保持干净 COM 状态供 GPUI STA 初始化。
    let rt_handle = tokio_rt.handle().clone();
    let desktop_runtime = match tokio_rt.block_on(
        tokio_rt
            .spawn(async move { runtime::DesktopRuntime::start(rt_handle, layout, false).await }),
    ) {
        Ok(Ok(rt)) => rt,
        Ok(Err(err)) => {
            error!("NNDesk 桌面端组合根启动失败：{err}");
            eprintln!(
                "{}",
                nndesk_ui::i18n::tf("desktop.cli.startup_failed", &[("error", &err.to_string())])
            );
            return false;
        }
        Err(err) => {
            error!("NNDesk 桌面端组合根初始化任务异常终止：{err}");
            eprintln!(
                "{}",
                nndesk_ui::i18n::tf(
                    "desktop.cli.startup_panicked",
                    &[("error", &err.to_string())]
                )
            );
            return false;
        }
    };

    if let Some(guard) = &single_instance {
        guard.attach_window_command_sender(desktop_runtime.window_command_sender());
    }

    info!(
        endpoint_id = %desktop_runtime.endpoint.local_endpoint_id().short_label(),
        ?launch_mode,
        "NNDesk 桌面端组合根就绪，进入 GPUI 原生事件循环"
    );

    let shutdown_handle = single_instance
        .as_ref()
        .map(SingleInstanceGuard::shutdown_handle);
    windowing::run_native_windows_with_mode(
        std::sync::Arc::clone(&desktop_runtime),
        shutdown_handle,
        launch_mode,
    );

    if let Some(guard) = &single_instance {
        guard.begin_shutdown();
    }

    let shutdown_deadline = ShutdownDeadline::from_timeout(SHUTDOWN_BUDGET);
    let rt_for_shutdown = std::sync::Arc::clone(&desktop_runtime);
    match tokio_rt
        .block_on(tokio_rt.spawn(async move { rt_for_shutdown.shutdown(shutdown_deadline).await }))
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            error!("NNDesk 退出回收超时或出现异常：{err}");
        }
        Err(err) => {
            error!("NNDesk 退出回收任务异常终止：{err}");
        }
    }
    tokio_rt.shutdown_timeout(Duration::from_secs(2));
    drop(single_instance);
    true
}

/// 初始化默认 `tracing-subscriber` 环境日志过滤（优先读取 `RUST_LOG`，默认 `info`）。
fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}
