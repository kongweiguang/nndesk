//! NNDesk 桌面端唯一组合根库模块：对外暴露 `DesktopRuntime`、`HostRuntimeService`、
//! `LiveViewerSession` 与桌面主启动入口 `run()`，兼顾可执行程序与真实 E2E 环回集成测试。
//!
//! @author kongweiguang

pub mod acceptance_capturer;
pub mod account_sync;
pub mod desktop_prefs;
pub mod file_browser_client;
pub mod host_bulk;
pub mod host_control;
pub mod host_control_os;
pub mod host_file_transfer_io;
pub mod host_fs_browser;
pub mod host_pumps;
pub mod host_service;
pub mod port_forward_runtime;
pub mod runtime;
pub mod server_client;
pub mod session_bridge;
pub mod shared_peer;
pub mod terminal_client;
pub mod transfer_manager;
pub mod tray;
pub mod ui_bridge;
pub mod update_manager;
pub mod viewer_pumps;
pub mod viewer_session;
pub mod win_cursor_lock;
pub mod win_key_hook;
pub mod win_window_ops;
pub mod windowing;

use std::time::Duration;

use nndesk_application::ShutdownDeadline;
use nndesk_infrastructure::DataDirLayout;
use nndesk_transport::TransportEndpoint;
use tracing::{error, info};

const SHUTDOWN_BUDGET: Duration = Duration::from_secs(6);

/// 初始化结构化日志、启动 Tokio 与六层组合根、运行原生 GPUI 窗口并在退出时执行有界优雅回收。
pub fn run() {
    init_tracing();

    let tokio_rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-tokio")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("NNDesk 无法初始化 Tokio 异步运行时：{err}");
            std::process::exit(1);
        }
    };

    let layout = match DataDirLayout::resolve_default() {
        Ok(layout) => layout,
        Err(err) => {
            eprintln!("NNDesk 无法解析数据目录：{err}");
            std::process::exit(1);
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
            eprintln!("NNDesk 桌面端组合根启动失败：{err}");
            std::process::exit(1);
        }
        Err(err) => {
            error!("NNDesk 桌面端组合根初始化任务异常终止：{err}");
            eprintln!("NNDesk 桌面端组合根初始化任务异常终止：{err}");
            std::process::exit(1);
        }
    };

    info!(
        endpoint_id = %desktop_runtime.endpoint.local_endpoint_id().short_label(),
        "NNDesk 桌面端组合根就绪，进入 GPUI 原生事件循环"
    );

    windowing::run_native_windows(std::sync::Arc::clone(&desktop_runtime));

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
