//! 无头被控端具体运行体实现：持久化终端辅助进程、交互式宿主 Worker 与 Windows SCM 服务（`service_runner` 子模块）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_core::{AppError, ShutdownDeadline, ports::media::VirtualDisplayPort};
use nndesk_platform::{
    InfraError, LocalSealedKeyFileProvider, ServiceDispatchHooks, SystemVirtualDisplayPort,
    WindowsSessionSupervisorBackend, create_audio_endpoint_port, create_persistent_terminal_port,
    ensure_service_data_dir_acl, run_windows_service_dispatcher, virtual_display_state_path,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use super::{
    DEFAULT_SHUTDOWN_TIMEOUT, VirtualDisplayRestoreGuard, build_tokio_runtime, resolve_layout,
    wait_for_shutdown_signal,
};
use crate::{
    cli::HostCliOptions,
    control_ipc::{default_control_pipe_name, run_host_control_pipe_server},
    headless_host::{HeadlessHostConfig, HeadlessHostRuntime},
    supervisor::{Session0Supervisor, SupervisorConfig},
    terminal_ipc::{RemoteTerminalBackend, run_terminal_helper_pipe_server},
    terminal_security::{
        TerminalHelperSpawner, WindowsTerminalHelperSpawner, ensure_current_process_non_system_user,
    },
};

pub(super) fn run_terminal_helper_until_signal(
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

pub(super) fn run_headless_until_signal(
    options: HostCliOptions,
    worker_session_id: Option<u32>,
    worker_desktop: Option<String>,
    is_service_worker: bool,
) -> Result<(), AppError> {
    let layout = resolve_layout(&options)?;
    let rt = build_tokio_runtime()?;
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let sys_vdisp = Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    if !options.loopback_only {
        let recovery = if is_service_worker && cfg!(windows) {
            sys_vdisp.service_worker_startup_self_heal()
        } else {
            sys_vdisp.startup_self_heal()
        };
        if let Err(err) = recovery {
            warn!("无头被控端启动自检还原历史虚拟显示器状态失败：{err}");
        }
    }
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::clone(&sys_vdisp) as Arc<dyn VirtualDisplayPort>;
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
        let mut cfg = HeadlessHostConfig::production(layout.clone(), options.loopback_only);
        if options.disable_hw_codec {
            cfg.prefer_hardware_encoder = false;
            cfg.prefer_vram_zero_copy = false;
        }
        if is_service_worker {
            // 系统服务 Worker 运行在 `LocalSystem` 令牌下，强制使用受目录 ACL 保护的本地密钥文件，
            // 彻底规避每用户 Windows Credential Manager 不可读写导致的 `VaultKeyMismatch`。
            cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
                layout.local_vault_key_path(),
            )));
        }
        cfg.virtual_display = Some(Arc::clone(&virtual_display));
        cfg.system_virtual_display = Some(Arc::clone(&sys_vdisp));
        cfg.audio_endpoint = (!options.loopback_only).then(|| Arc::clone(&audio_endpoint));
        cfg.terminal_backend = terminal_backend;
        cfg.follow_input_desktop = is_service_worker;
        let host = match HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await {
            Ok(host) => {
                let startup_log = layout.root().join("startup-error.log");
                if startup_log.exists() {
                    let _ = std::fs::remove_file(startup_log);
                }
                host
            }
            Err(err) => {
                let _ = std::fs::create_dir_all(layout.root());
                let content = format!(
                    "time: {}\nversion: {}\nerror: {err}\n",
                    chrono::Utc::now().to_rfc3339(),
                    env!("CARGO_PKG_VERSION"),
                );
                let _ = std::fs::write(layout.root().join("startup-error.log"), content);
                return Err(err);
            }
        };

        let restart_trigger = CancellationToken::new();
        let control_cancel = CancellationToken::new();
        let control_task = if is_service_worker && !options.loopback_only {
            let host_for_ipc = Arc::clone(&host);
            let restart_for_ipc = restart_trigger.clone();
            let cancel_for_ipc = control_cancel.clone();
            Some(tokio::spawn(async move {
                if let Err(err) = run_host_control_pipe_server(
                    default_control_pipe_name(),
                    host_for_ipc,
                    restart_for_ipc,
                    true,
                    cancel_for_ipc,
                )
                .await
                {
                    warn!("系统服务控制面命名管道退出异常：{err}");
                }
            }))
        } else {
            None
        };

        tokio::select! {
            _ = wait_for_shutdown_signal() => {
                info!("收到停机信号，开始按 ShutdownDeadline 优雅回收无头被控端");
            }
            _ = restart_trigger.cancelled() => {
                info!("控制面请求身份切换重启，开始优雅退出等待 Session 0 监管器无缝拉起新实例");
            }
        }
        control_cancel.cancel();
        if let Some(task) = control_task {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
        host.shutdown(ShutdownDeadline::from_timeout(DEFAULT_SHUTDOWN_TIMEOUT))
            .await
    })
}

pub(super) fn run_windows_service_mode(options: HostCliOptions) -> Result<(), AppError> {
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
    if options.disable_hw_codec {
        base_worker_args.push("--disable-hw-codec".to_owned());
    }

    let backend = Arc::new(WindowsSessionSupervisorBackend::new(
        exe_path.clone(),
        base_worker_args,
    ));
    let vdisp_state_path = virtual_display_state_path(layout.root());
    let sys_vdisp = Arc::new(SystemVirtualDisplayPort::with_state_file(vdisp_state_path));
    let virtual_display: Arc<dyn VirtualDisplayPort> =
        Arc::clone(&sys_vdisp) as Arc<dyn VirtualDisplayPort>;
    let audio_endpoint = create_audio_endpoint_port(layout.root());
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
    let layout_root_for_body = layout.root().to_path_buf();
    let loopback_only = options.loopback_only;
    let sys_vdisp_for_body = Arc::clone(&sys_vdisp);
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
            let _restore_guard = VirtualDisplayRestoreGuard::new(vdisp_for_body)
                .with_audio_endpoint(Arc::clone(&audio_for_body));
            // 将 ACL 校验、虚拟屏自愈与音频恢复移入 `run_body`（`SERVICE_RUNNING` 之后），
            // 确保 SCM 启动握手零磁盘/显示/子进程阻塞，根治 1053 启动超时竞态。
            if !loopback_only {
                if let Err(err) = ensure_service_data_dir_acl(&layout_root_for_body) {
                    warn!(
                        path = %layout_root_for_body.display(),
                        %err,
                        "服务运行体校准机器级数据目录 ACL 失败"
                    );
                }
                if let Err(err) = sys_vdisp_for_body.startup_self_heal() {
                    warn!("无头被控端启动自检还原历史虚拟显示器状态失败：{err}");
                }
            }
            let _ = audio_for_body.recover_stale_endpoint_on_startup();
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
