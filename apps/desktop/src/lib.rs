//! NNDesk 桌面端唯一组合根库模块：对外暴露 `DesktopRuntime`、`HostRuntimeService`、
//! `LiveViewerSession` 与桌面主启动入口 `run()`，兼顾可执行程序与真实 E2E 环回集成测试。
//!
//! @author kongweiguang

pub mod account;
pub mod embedded_host;
pub mod platform_shell;
pub mod runtime;
pub mod tools;
pub mod ui_bridge;
pub mod viewer;
pub mod windowing;

// 下沉至 `nndesk-client` / `nndesk-agent` / `nndesk-platform` 的共用模块兼容导出。
pub use nndesk_agent::file_transfer_io as host_file_transfer_download;
pub use nndesk_agent::fs_browser as host_fs_browser;
pub use nndesk_agent::{acceptance_capturer, host_file_security};

/// 共享传输适配器与平台辅助兼容导出（单一真值实现位于 `nndesk-agent` / `nndesk-client`）。
pub mod shared_peer {
    pub use nndesk_agent::loopback_peer::{
        SelfLoopbackPeerTransport, build_self_loopback_target, enrich_peer_address_with_hints,
        is_access_denied_or_uac_reason,
    };
    pub use nndesk_agent::shared_peer::{
        SharedPeerTransport, current_device_os, detect_os_hostname, display_infos_to_descriptors,
        format_media_start_failure, generate_pin_entropy, now_unix_us,
        resolve_effective_device_name,
    };
    pub use nndesk_client::device_hygiene::extract_local_physical_unicast_ips;
}
pub use nndesk_client::clock_sync as viewer_clock_sync;
pub use nndesk_client::device_prefs as session_device_prefs;
pub use nndesk_client::wire_seq as viewer_wire_seq;
pub use nndesk_client::{
    app_catalog, device_hygiene, mouse_coalescer, peer_credentials,
    port_forward as port_forward_runtime,
};
pub use nndesk_platform::cloud::server_client;

// 八大域模块平铺兼容导出（保持外部集成测试与跨模块 `crate::*` 引用零破坏）。
pub use account::account_sync;
pub use embedded_host::{
    host_bulk, host_control, host_control_os, host_ext_handlers, host_file_transfer_io,
    host_net_diag, host_pumps, host_service, service_host_client,
};
#[cfg(target_os = "macos")]
pub use platform_shell::mac_window_ops;
#[cfg(target_os = "macos")]
pub use platform_shell::macos_cursor_lock;
#[cfg(target_os = "windows")]
pub use platform_shell::win_video_surface;
#[cfg(target_os = "linux")]
pub use platform_shell::x11_cursor_lock;
pub use platform_shell::{
    single_instance, tray, update_manager, win_cursor_lock, win_key_hook, win_key_message,
    win_taskbar_identity, win_window_icon, win_window_ops,
};
pub use runtime::desktop_prefs;
pub use tools::{
    file_browser_client, link_diagnostics_bridge, terminal_client, transfer_manager,
    virtual_clip_bridge,
};
pub use viewer::{
    session_bridge, session_window_bounds, standalone_viewer, viewer_force_relay, viewer_pumps,
    viewer_session, viewer_virtual_files,
};

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::Utc;
use nndesk_core::ShutdownDeadline;
use nndesk_net::TransportEndpoint;
use nndesk_platform::DataDirLayout;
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
            let msg =
                nndesk_ui::i18n::tf("desktop.cli.data_dir_error", &[("error", &err.to_string())]);
            report_fatal_startup_error(launch_mode, None, &msg);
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
    let _installer_mutex_guard = nndesk_platform::updater::acquire_windows_installer_app_mutex();

    let data_root = layout.root().to_path_buf();
    let tokio_rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-tokio")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let msg = nndesk_ui::i18n::tf(
                "desktop.cli.tokio_init_error",
                &[("error", &err.to_string())],
            );
            report_fatal_startup_error(launch_mode, Some(&data_root), &msg);
            return false;
        }
    };

    // 将组合根异步初始化与退出统一放到 Tokio 工作线程执行，确保主线程始终保持干净 COM 状态供 GPUI STA 初始化。
    let rt_handle = tokio_rt.handle().clone();
    let desktop_runtime = match tokio_rt.block_on(
        tokio_rt
            .spawn(async move { runtime::DesktopRuntime::start(rt_handle, layout, false).await }),
    ) {
        Ok(Ok(rt)) => {
            clear_startup_error_log(&data_root);
            rt
        }
        Ok(Err(err)) => {
            let msg =
                nndesk_ui::i18n::tf("desktop.cli.startup_failed", &[("error", &err.to_string())]);
            report_fatal_startup_error(launch_mode, Some(&data_root), &msg);
            return false;
        }
        Err(err) => {
            let msg = nndesk_ui::i18n::tf(
                "desktop.cli.startup_panicked",
                &[("error", &err.to_string())],
            );
            report_fatal_startup_error(launch_mode, Some(&data_root), &msg);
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

/// 返回桌面端启动致命错误诊断日志路径（置于数据根目录，便于双击无控制台启动后排查）。
pub fn startup_error_log_path(data_root: &Path) -> PathBuf {
    data_root.join("startup-error.log")
}

/// 覆盖写入最近一次致命启动错误诊断日志，避免多次重试导致文件无限膨胀。
pub fn write_startup_error_log(data_root: &Path, message: &str) -> Option<PathBuf> {
    if fs::create_dir_all(data_root).is_err() {
        return None;
    }
    let path = startup_error_log_path(data_root);
    let content = format!(
        "time: {}\nversion: {}\nerror: {message}\n",
        Utc::now().to_rfc3339(),
        env!("CARGO_PKG_VERSION"),
    );
    fs::write(&path, content).ok()?;
    Some(path)
}

/// 在启动成功后尽力清理历史 `startup-error.log`，避免遗留过期告警误导后续排查。
pub fn clear_startup_error_log(data_root: &Path) {
    let path = startup_error_log_path(data_root);
    if path.exists() {
        let _ = fs::remove_file(path);
    }
}

/// 组装启动失败弹窗正文；存在数据目录与诊断日志路径时附带可复制的排查位置。
pub fn format_startup_error_dialog_body(
    message: &str,
    data_root: Option<&Path>,
    log_path: Option<&Path>,
) -> String {
    match (data_root, log_path) {
        (Some(dir), Some(log)) => nndesk_ui::i18n::tf(
            "desktop.dialog.startup_failed_body",
            &[
                ("error", message),
                ("data_dir", &dir.display().to_string()),
                ("log_path", &log.display().to_string()),
            ],
        ),
        _ => message.to_owned(),
    }
}

/// 统一上报启动阶段致命错误：记录结构化日志、stderr、诊断日志，并在 Windows 无控制台双击场景弹窗。
fn report_fatal_startup_error(launch_mode: LaunchMode, data_root: Option<&Path>, message: &str) {
    error!("{message}");
    eprintln!("{message}");
    let log_path = data_root.and_then(|dir| write_startup_error_log(dir, message));
    #[cfg(target_os = "windows")]
    {
        let body = format_startup_error_dialog_body(message, data_root, log_path.as_deref());
        maybe_show_windows_startup_error_dialog(launch_mode, &body);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (launch_mode, log_path);
}

/// 仅在交互式启动且 stderr 未绑定控制台/管道/文件（如资源管理器双击 GUI 程序）时弹出错误框，
/// 避免终端运行或 CI/E2E 自动化测试被模态 `MessageBoxW` 阻塞。
#[cfg(target_os = "windows")]
fn maybe_show_windows_startup_error_dialog(launch_mode: LaunchMode, body: &str) {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE},
        UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW},
    };

    if launch_mode != LaunchMode::Interactive
        || std::env::var_os("NNDESK_DISABLE_STARTUP_DIALOG").is_some()
        || std::env::var_os("CI").is_some()
    {
        return;
    }
    let forced = std::env::var_os("NNDESK_FORCE_STARTUP_DIALOG").is_some();
    let detached_stderr = unsafe {
        let handle = GetStdHandle(STD_ERROR_HANDLE);
        handle.is_null()
            || handle == INVALID_HANDLE_VALUE
            || GetFileType(handle) == FILE_TYPE_UNKNOWN
    };
    if !forced && !detached_stderr {
        return;
    }
    let title = nndesk_ui::i18n::t("desktop.dialog.startup_failed_title");
    let to_wide =
        |text: &str| -> Vec<u16> { OsStr::new(text).encode_wide().chain(Some(0)).collect() };
    let title_wide = to_wide(title);
    let body_wide = to_wide(body);
    unsafe {
        MessageBoxW(
            null_mut(),
            body_wide.as_ptr(),
            title_wide.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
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
