//! 无头被控端运行模式分发器：衔接 CLI 选项、Windows SCM 服务、Session 0 监管器、
//! 安全持久化 `--terminal-helper` 守护进程与信号优雅停机。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    AppError, AudioEndpointPort, ShutdownDeadline, ports::media::VirtualDisplayPort,
};
use nndesk_infrastructure::{
    DataDirLayout, InfraError, ServiceDispatchHooks, SystemVirtualDisplayPort,
    WindowsServiceConfig, WindowsSessionSupervisorBackend, create_audio_endpoint_port,
    create_persistent_terminal_port, install_windows_service, run_windows_service_dispatcher,
    uninstall_windows_service, virtual_display_state_path,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::{
    cli::{HostCliOptions, HostRunMode, format_usage},
    headless_host::{HeadlessHostConfig, HeadlessHostRuntime},
    supervisor::{Session0Supervisor, SupervisorConfig},
    terminal_ipc::{RemoteTerminalBackend, run_terminal_helper_pipe_server},
    terminal_security::{
        TerminalHelperSpawner, WindowsTerminalHelperSpawner, ensure_current_process_non_system_user,
    },
};

const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);

/// RAII 虚拟显示器与默认麦克风联合还原守卫：确保任何提前退出或 panic 展开路径都会强制还原显示与录音端点。
pub struct VirtualDisplayRestoreGuard {
    virtual_display: Arc<dyn VirtualDisplayPort>,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
}

impl VirtualDisplayRestoreGuard {
    /// 绑定需要兜底还原的虚拟显示器端口实例。
    pub fn new(virtual_display: Arc<dyn VirtualDisplayPort>) -> Self {
        Self {
            virtual_display,
            audio_endpoint: None,
        }
    }

    /// 额外绑定需要兜底还原的系统默认麦克风端口。
    pub fn with_audio_endpoint(mut self, audio_endpoint: Arc<dyn AudioEndpointPort>) -> Self {
        self.audio_endpoint = Some(audio_endpoint);
        self
    }
}

impl Drop for VirtualDisplayRestoreGuard {
    fn drop(&mut self) {
        if let Err(err) = self.virtual_display.restore_all() {
            warn!("退出守卫还原虚拟显示器拓扑失败：{err}");
        }
        if let Some(ref ep) = self.audio_endpoint
            && let Err(err) = ep.restore_original_default_mic()
        {
            warn!("退出守卫还原系统默认麦克风失败：{err}");
        }
    }
}

/// 根据解析后的 CLI 参数执行对应的无头被控端运行或运维模式。
pub fn execute_cli(options: HostCliOptions) -> Result<(), AppError> {
    match options.mode.clone() {
        HostRunMode::ShowHelp => {
            println!("{}", format_usage());
            Ok(())
        }
        HostRunMode::InstallService => {
            let mut config = WindowsServiceConfig::for_current_exe(&options.service_name)?;
            config.config_root = options.config_root;
            install_windows_service(&config)?;
            info!(service = %config.service_name, "Windows 宿主服务已安装");
            Ok(())
        }
        HostRunMode::UninstallService => {
            uninstall_windows_service(&options.service_name)?;
            info!(service = %options.service_name, "Windows 宿主服务已卸载");
            Ok(())
        }
        HostRunMode::RunConsole => run_headless_until_signal(options, None, None, false),
        HostRunMode::RunWorker {
            session_id,
            desktop,
        } => run_headless_until_signal(options, session_id, desktop, true),
        HostRunMode::RunTerminalHelper {
            session_id,
            pipe_name,
            user_sid,
        } => run_terminal_helper_until_signal(&options, session_id, &pipe_name, &user_sid),
        HostRunMode::RunService => run_windows_service_mode(options),
    }
}

/// 解析本次启动应使用的 `DataDirLayout`。
pub fn resolve_layout(options: &HostCliOptions) -> Result<DataDirLayout, AppError> {
    match &options.config_root {
        Some(root) => Ok(DataDirLayout::from_root(root.clone())?),
        None => Ok(DataDirLayout::resolve_default()?),
    }
}

fn run_terminal_helper_until_signal(
    options: &HostCliOptions,
    session_id: u32,
    pipe_name: &str,
    expected_user_sid: &str,
) -> Result<(), AppError> {
    // 纵深防御：在创建任何 PTY 前二次校验当前进程令牌绝非 SYSTEM 且与预期登录用户 SID 完全一致！
    let verified_sid = ensure_current_process_non_system_user(Some(expected_user_sid))?;
    let _layout = resolve_layout(options)?;
    let rt = build_tokio_runtime()?;
    let port = create_persistent_terminal_port();

    rt.block_on(async move {
        let cancel = CancellationToken::new();
        let server_cancel = cancel.child_token();
        let port_for_srv = Arc::clone(&port);
        let pipe = pipe_name.to_owned();
        let sid_str = verified_sid.clone();
        info!(session_id, %pipe, "持久化 --terminal-helper 已通过非 SYSTEM 令牌核验并就绪");

        let srv_task = tokio::spawn(async move {
            run_terminal_helper_pipe_server(&pipe, &sid_str, port_for_srv, server_cancel).await
        });

        wait_for_shutdown_signal().await;
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), srv_task).await;
        let _ = port.kill_all_sessions();
        Ok(())
    })
}

fn run_headless_until_signal(
    options: HostCliOptions,
    worker_session_id: Option<u32>,
    worker_desktop: Option<String>,
    is_service_worker: bool,
) -> Result<(), AppError> {
    let layout = resolve_layout(&options)?;
    let rt = build_tokio_runtime()?;
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    let audio_endpoint = create_audio_endpoint_port(layout.root());
    if !options.loopback_only {
        let _ = audio_endpoint.recover_stale_endpoint_on_startup();
    }
    let _restore_guard = VirtualDisplayRestoreGuard::new(Arc::clone(&virtual_display))
        .with_audio_endpoint(Arc::clone(&audio_endpoint));

    let terminal_backend = if let Some(ref explicit_pipe) = options.terminal_pipe {
        RemoteTerminalBackend::NamedPipe {
            pipe_name: explicit_pipe.clone(),
        }
    } else if is_service_worker {
        match worker_session_id {
            Some(sid) => RemoteTerminalBackend::ManifestDir {
                root: layout.root().to_path_buf(),
                session_id: sid,
            },
            None => RemoteTerminalBackend::Disabled {
                reason: "Worker 缺少目标会话 ID，已拒绝远程终端请求".to_owned(),
            },
        }
    } else if ensure_current_process_non_system_user(None).is_ok() {
        RemoteTerminalBackend::Local(create_persistent_terminal_port())
    } else {
        RemoteTerminalBackend::Disabled {
            reason: "当前宿主运行于系统特权账户，严禁直接创建本地终端".to_owned(),
        }
    };

    rt.block_on(async move {
        if let Some(sid) = worker_session_id {
            info!(
                session_id = sid,
                desktop = worker_desktop.as_deref().unwrap_or("winsta0\\default"),
                "交互式用户会话 Worker 进程启动"
            );
        }
        let mut cfg = HeadlessHostConfig::production(layout, options.loopback_only);
        cfg.virtual_display = Some(Arc::clone(&virtual_display));
        cfg.audio_endpoint = (!options.loopback_only).then(|| Arc::clone(&audio_endpoint));
        cfg.terminal_backend = terminal_backend;
        cfg.follow_input_desktop = is_service_worker;
        let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;

        wait_for_shutdown_signal().await;
        info!("收到停机信号，开始按 ShutdownDeadline 优雅回收无头被控端");
        host.shutdown(ShutdownDeadline::from_timeout(DEFAULT_SHUTDOWN_TIMEOUT))
            .await
    })
}

fn run_windows_service_mode(options: HostCliOptions) -> Result<(), AppError> {
    let layout = resolve_layout(&options)?;
    let exe_path = std::env::current_exe()
        .map_err(|err| AppError::from(InfraError::storage_io("获取服务可执行路径", err)))?;
    let mut base_worker_args = vec![
        "--config-root".to_owned(),
        layout.root().to_string_lossy().into_owned(),
    ];
    if options.loopback_only {
        base_worker_args.push("--loopback-only".to_owned());
    }

    let backend = Arc::new(WindowsSessionSupervisorBackend::new(
        exe_path.clone(),
        base_worker_args,
    ));
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    let audio_endpoint = create_audio_endpoint_port(layout.root());
    let _ = audio_endpoint.recover_stale_endpoint_on_startup();
    let helper_spawner: Arc<dyn TerminalHelperSpawner> = Arc::new(
        WindowsTerminalHelperSpawner::new(exe_path, layout.root().to_path_buf()),
    );

    let supervisor = Arc::new(
        Session0Supervisor::new(
            backend,
            Arc::clone(&virtual_display),
            SupervisorConfig::default(),
        )
        .with_audio_endpoint(Arc::clone(&audio_endpoint))
        .with_terminal_helper(helper_spawner, layout.root().to_path_buf()),
    );

    let stop_cancel = CancellationToken::new();
    let stop_trigger = stop_cancel.clone();
    let wake_handle = supervisor.wake_handle();
    let supervisor_for_body = Arc::clone(&supervisor);
    let vdisp_for_body = Arc::clone(&virtual_display);
    let audio_for_body = Arc::clone(&audio_endpoint);

    let hooks = ServiceDispatchHooks {
        on_stop: Arc::new(move || {
            stop_trigger.cancel();
        }),
        on_session_change: Arc::new(move |event_type| {
            info!(
                event_type,
                "SCM 上报控制台会话变更，立即唤醒 Session 0 监管器"
            );
            wake_handle.notify_one();
        }),
        run_body: Box::new(move || {
            let _restore_guard =
                VirtualDisplayRestoreGuard::new(vdisp_for_body).with_audio_endpoint(audio_for_body);
            let rt = build_tokio_runtime().map_err(|err| InfraError::InvalidInput {
                field: "tokio_runtime",
                reason: err.to_string(),
            })?;
            rt.block_on(async move { supervisor_for_body.run(stop_cancel).await })
                .map_err(|err| InfraError::InvalidInput {
                    field: "session0_supervisor",
                    reason: err.to_string(),
                })
        }),
    };

    run_windows_service_dispatcher(&options.service_name, hooks).map_err(|err| {
        error!("Windows SCM 服务运行异常：{err}");
        AppError::from(err)
    })
}

fn build_tokio_runtime() -> Result<tokio::runtime::Runtime, AppError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-host")
        .build()
        .map_err(|err| AppError::Internal(format!("初始化 Tokio 运行时失败：{err}")))
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
