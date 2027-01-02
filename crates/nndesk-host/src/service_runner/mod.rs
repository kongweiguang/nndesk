//! 无头被控端运行模式分发器：衔接 CLI 选项、Windows SCM 服务、Session 0 监管器、
//! 安全持久化 `--terminal-helper` 守护进程与信号优雅停机。
//!
//! @author kongweiguang

mod modes;

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    AppError, AudioEndpointPort,
    ports::{media::VirtualDisplayPort, storage::SecretVault},
};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, HOST_INSTALL_SERVICE_ARG, HOST_SETUP_STEAM_AUDIO_ARG,
    HOST_SETUP_VDD_ARG, HOST_UNINSTALL_SERVICE_ARG, InfraError, LocalSealedKeyFileProvider,
    WindowsServiceConfig, find_bundled_vdd_dir, install_or_update_windows_service, setup_bundled_vdd_driver,
    setup_steam_virtual_audio, uninstall_managed_vdd_driver, uninstall_windows_service,
    write_elevated_op_diagnostic,
};
use tracing::{info, warn};

use self::modes::{
    run_headless_until_signal, run_terminal_helper_until_signal, run_windows_service_mode,
};
use crate::{
    cli::{HostCliOptions, HostRunMode, format_usage},
    cloud_sync::HOST_ACCOUNT_SESSION_VAULT_KEY,
    control_ipc::IDENTITY_ADOPTED_MARKER_FILENAME,
    headless_host::UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
    host_prefs::HostRuntimePrefs,
};

pub(super) const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);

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
    if options.disable_hw_codec {
        nndesk_media::set_hardware_codec_disabled_by_cli(true);
    }
    match options.mode.clone() {
        HostRunMode::ShowHelp => {
            println!("{}", format_usage());
            Ok(())
        }
        HostRunMode::InstallService => run_and_record_elevated_op(HOST_INSTALL_SERVICE_ARG, || {
            let mut config = WindowsServiceConfig::for_current_exe(&options.service_name)?;
            let resolved_root = match options.config_root {
                Some(root) => root,
                None if cfg!(windows) => DataDirLayout::resolve_windows_service_default()?
                    .root()
                    .to_path_buf(),
                None => DataDirLayout::resolve_default()?.root().to_path_buf(),
            };
            config.config_root = Some(resolved_root);
            install_or_update_windows_service(&config)?;
            info!(
                service = %config.service_name,
                config_root = ?config.config_root,
                "Windows 宿主服务已安装并启动"
            );
            Ok(())
        }),
        HostRunMode::UninstallService => {
            run_and_record_elevated_op(HOST_UNINSTALL_SERVICE_ARG, || {
                uninstall_windows_service(&options.service_name)?;
                cleanup_service_state_on_uninstall(&options);
                info!(service = %options.service_name, "Windows 宿主服务已卸载");
                Ok(())
            })
        }
        HostRunMode::SetupVdd { driver_dir } => {
            run_and_record_elevated_op(HOST_SETUP_VDD_ARG, || {
                let resolved_dir = match driver_dir {
                    Some(dir) => dir,
                    None => find_bundled_vdd_dir().ok_or_else(|| {
                        AppError::from(InfraError::InvalidInput {
                            field: "driver_dir",
                            reason: "未在安装目录同级 drivers\\vdd 下找到随包虚拟显示器驱动"
                                .to_owned(),
                        })
                    })?,
                };
                let summary = setup_bundled_vdd_driver(&resolved_dir)?;
                info!(driver_dir = %resolved_dir.display(), %summary, "虚拟显示器驱动安装/修复完成");
                println!("{summary}");
                Ok(())
            })
        }
        HostRunMode::UninstallVdd => {
            let summary = uninstall_managed_vdd_driver()?;
            info!(%summary, "托管虚拟显示器驱动卸载流程完成");
            println!("{summary}");
            Ok(())
        }
        HostRunMode::SetupSteamAudio => {
            run_and_record_elevated_op(HOST_SETUP_STEAM_AUDIO_ARG, || {
                let summary = setup_steam_virtual_audio()?;
                info!(%summary, "Steam 虚拟音频驱动启用流程完成");
                println!("{summary}");
                Ok(())
            })
        }
        HostRunMode::RunConsole => run_headless_until_signal(options, None, None, false),
        HostRunMode::RunWorker {
            session_id,
            desktop,
        } => {
            nndesk_infrastructure::platform::clipboard_files::enable_windows_service_clipboard_probe();
            let _com_sec_guard =
                match nndesk_infrastructure::platform::configure_service_worker_com_security() {
                    Ok(guard) => Some(guard),
                    Err(err) => {
                        warn!("初始化 Worker 交互式 COM 安全策略失败（不影响主流程）：{err}");
                        None
                    }
                };
            run_headless_until_signal(options, session_id, desktop, true)
        }
        HostRunMode::RunTerminalHelper {
            session_id,
            pipe_name,
            user_sid,
        } => run_terminal_helper_until_signal(&options, session_id, &pipe_name, &user_sid),
        HostRunMode::RunService => run_windows_service_mode(options),
    }
}

/// 卸载服务后尽力清理服务目录的身份移交标记、配置修订号与敏感 Vault 凭据，
/// 防止重新启用/重装服务时旧密码、旧账号短暂复活或旧 `config_revision` 拒绝新装首轮 rev 1 移交（Codex M05 / P1-01）。
///
/// 设计原因：清理失败仅记录警告日志而不阻断卸载返回成功，避免残留权限异常导致用户无法卸载服务。
pub async fn cleanup_service_state_for_layout(layout: &DataDirLayout) {
    let marker_path = layout.root().join(IDENTITY_ADOPTED_MARKER_FILENAME);
    match std::fs::remove_file(&marker_path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            warn!(path = %marker_path.display(), "卸载服务时清理身份移交标记失败：{err}");
        }
    }
    if HostRuntimePrefs::file_path(layout.root()).is_file() {
        let mut prefs = HostRuntimePrefs::load_from_root(layout.root());
        if prefs.config_revision != 0 {
            prefs.config_revision = 0;
            if let Err(err) = prefs.save_atomic(layout.root()) {
                warn!("卸载服务时重置服务配置修订号失败：{err}");
            }
        }
    }
    let vault = EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    );
    if let Err(err) = vault
        .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
    {
        warn!("卸载服务时清理 Vault 无人值守密钥失败：{err}");
    }
    if let Err(err) = vault.delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY).await {
        warn!("卸载服务时清理 Vault 云端账号会话失败：{err}");
    }
}

/// 在同步卸载 CLI 入口创建有界临时运行时并执行服务目录状态清理。
fn cleanup_service_state_on_uninstall(options: &HostCliOptions) {
    let layout = match resolve_layout(options) {
        Ok(layout) => layout,
        Err(err) => {
            warn!("卸载服务时解析服务目录失败，跳过状态清理：{err}");
            return;
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            warn!("卸载服务时初始化异步运行时清理状态失败：{err}");
            return;
        }
    };
    rt.block_on(cleanup_service_state_for_layout(&layout));
}

/// 解析本次启动应使用的 `DataDirLayout`（服务/Worker/安装卸载模式在 Windows 下默认落于 `%ProgramData%\nnDesk\host`）。
pub fn resolve_layout(options: &HostCliOptions) -> Result<DataDirLayout, AppError> {
    match &options.config_root {
        Some(root) => Ok(DataDirLayout::from_root(root.clone())?),
        None if cfg!(windows)
            && matches!(
                options.mode,
                HostRunMode::RunService
                    | HostRunMode::RunWorker { .. }
                    | HostRunMode::InstallService
                    | HostRunMode::UninstallService
            ) =>
        {
            Ok(DataDirLayout::resolve_windows_service_default()?)
        }
        None => Ok(DataDirLayout::resolve_default()?),
    }
}

/// 执行受控提权运维操作并在返回前统一回写诊断文件，确保父进程能精准还原真实失败原因。
fn run_and_record_elevated_op(
    action_arg: &str,
    op: impl FnOnce() -> Result<(), AppError>,
) -> Result<(), AppError> {
    let outcome = op();
    match &outcome {
        Ok(()) => write_elevated_op_diagnostic(action_arg, Ok(())),
        Err(err) => {
            let detail = err.to_string();
            write_elevated_op_diagnostic(action_arg, Err(&detail));
        }
    }
    outcome
}

pub(super) fn build_tokio_runtime() -> Result<tokio::runtime::Runtime, AppError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nndesk-host")
        .build()
        .map_err(|err| AppError::Internal(format!("初始化 Tokio 运行时失败：{err}")))
}

pub(super) async fn wait_for_shutdown_signal() {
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
