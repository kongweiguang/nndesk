//! 主控制台「后台系统服务」桥接实现、非 GUI 线程异步等待与生产环境延迟自重启辅助模块（`ui_bridge` 子模块）：
//! - 0ms 读内存缓存的 `HostServiceStatusSnapshot`（不阻塞 GPUI 渲染线程）；
//! - 点击「启用系统服务」或「停用服务」经受控 UAC 白名单动作（`DriverSetupAction::InstallHostService` /
//!   `UninstallHostService`）调用 `nndesk-host.exe` 完成 SCM 注册或卸载，并回读 SCM 真实状态据实反馈；
//! - 生产环境下切换完成后通过绝对路径 PowerShell + 环境变量传参延迟重启当前 `nnDesk.exe`
//!   （完美兼容含空格路径且零命令注入风险），随后优雅退出当前实例以走唯一干净初始化路径。
//!
//! @author kongweiguang

use std::{
    future::Future,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use nndesk_domain::DeviceId;
use nndesk_infrastructure::{
    CONFIG_ROOT_ENV_VAR, DriverSetupAction, HostServiceRuntimeState, NNDESK_SERVICE_NAME,
    launch_elevated_host_driver_setup, query_windows_service_status,
};
use nndesk_ui::{
    HardwareCodecMode, HardwareCodecStatusSnapshot, HostServiceStatusSnapshot,
    bridge::HardwareCodecSettingError,
    i18n::{t, tf},
};
use tracing::warn;

use super::{
    DesktopUiBridge,
    service_ops::{is_isolated_runtime, schedule_self_relaunch_and_quit},
};
use crate::{
    runtime::WindowCommand, service_host_client::ServiceHostClient,
    session_bridge::is_real_gui_thread,
};

/// 硬件编解码协调操作（本机隔离探针最长 15s + 服务侧 20s IPC + 快照回读）的总等待预算。
pub(super) const HARDWARE_CODEC_COORDINATION_TIMEOUT: Duration = Duration::from_secs(45);

/// 在非 GPUI 主渲染线程（后台执行器或无头测试线程）有界等待 Tokio 异步任务完成，全模块严禁使用 `block_on`。
pub(crate) fn await_off_gui<T, E, Fut>(
    runtime_handle: &tokio::runtime::Handle,
    timeout: Duration,
    fut: Fut,
) -> Result<T, E>
where
    T: Send + 'static,
    E: Send + From<String> + 'static,
    Fut: Future<Output = Result<T, E>> + Send + 'static,
{
    if is_real_gui_thread() {
        return Err(E::from(
            t("desktop.bridge.gui_thread_io_blocked").to_owned(),
        ));
    }
    let (tx, rx) = mpsc::sync_channel(1);
    runtime_handle.spawn(async move {
        let _ = tx.send(fut.await);
    });
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(E::from(t("desktop.bridge.async_timeout").to_owned()))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(E::from(t("desktop.bridge.runtime_closed").to_owned()))
        }
    }
}

/// 在预算内退避重试服务控制管道连接；若触发 GUI 主线程安全拦截则立即透传错误，
/// 普通未就绪则短暂退避后重试，直至真正进入 `Ready` 或耗尽预算后返回最新在线状态。
pub(super) fn wait_and_retry_service_ipc(
    svc: &Arc<ServiceHostClient>,
    runtime_handle: &tokio::runtime::Handle,
    budget: Duration,
) -> Result<bool, String> {
    if svc.is_online() {
        return Ok(true);
    }
    let deadline = Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let svc_attempt = Arc::clone(svc);
        match await_off_gui(runtime_handle, remaining, async move {
            svc_attempt.retry_connect_await().await.map(|_| ())
        }) {
            Ok(()) => return Ok(svc.is_online()),
            Err(err) if err == t("desktop.bridge.gui_thread_io_blocked") => return Err(err),
            Err(_) => {
                if svc.is_online() {
                    return Ok(true);
                }
                let sleep_for = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(250));
                if sleep_for.is_zero() {
                    break;
                }
                std::thread::sleep(sleep_for);
            }
        }
    }
    Ok(svc.is_online())
}

/// 纯函数：将基础设施层 `HostServiceRuntimeState` 与当前桌面委派/IPC 状态映射为 UI 只读快照。
pub fn map_host_service_state_to_snapshot_with_ipc(
    state: HostServiceRuntimeState,
    delegated_active: bool,
    ipc_online: bool,
) -> HostServiceStatusSnapshot {
    match state {
        HostServiceRuntimeState::Unsupported => HostServiceStatusSnapshot {
            supported: false,
            installed: false,
            running: false,
            delegated_active: false,
            ipc_online: false,
            starting: false,
            stopping: false,
            ipc_connection_failed: false,
            desired_config_revision: 0,
            synced_config_revision: 0,
        },
        HostServiceRuntimeState::NotInstalled => HostServiceStatusSnapshot {
            supported: true,
            installed: false,
            running: false,
            delegated_active,
            ipc_online: false,
            starting: false,
            stopping: false,
            ipc_connection_failed: false,
            desired_config_revision: 0,
            synced_config_revision: 0,
        },
        HostServiceRuntimeState::Stopped | HostServiceRuntimeState::StopPending => {
            HostServiceStatusSnapshot {
                supported: true,
                installed: true,
                running: false,
                delegated_active,
                ipc_online: false,
                starting: false,
                stopping: matches!(state, HostServiceRuntimeState::StopPending),
                ipc_connection_failed: false,
                desired_config_revision: 0,
                synced_config_revision: 0,
            }
        }
        HostServiceRuntimeState::Running => HostServiceStatusSnapshot {
            supported: true,
            installed: true,
            running: true,
            delegated_active,
            ipc_online,
            starting: false,
            stopping: false,
            ipc_connection_failed: false,
            desired_config_revision: 0,
            synced_config_revision: 0,
        },
        HostServiceRuntimeState::StartPending => HostServiceStatusSnapshot {
            supported: true,
            installed: true,
            running: true,
            delegated_active,
            ipc_online: false,
            starting: true,
            stopping: false,
            ipc_connection_failed: false,
            desired_config_revision: 0,
            synced_config_revision: 0,
        },
    }
}

/// 兼容既有二参调用：默认以委派态推导 IPC 在线态，供旧测试与简单展示场景使用。
pub fn map_host_service_state_to_snapshot(
    state: HostServiceRuntimeState,
    delegated_active: bool,
) -> HostServiceStatusSnapshot {
    map_host_service_state_to_snapshot_with_ipc(state, delegated_active, delegated_active)
}

/// 查询 SCM 后台系统服务状态并投影为 UI 快照；SCM 查询失败时显式报错，绝不误报为「未安装」。
pub fn probe_host_service_snapshot_with_ipc(
    delegated_active: bool,
    ipc_online: bool,
) -> Result<HostServiceStatusSnapshot, String> {
    if !cfg!(windows) {
        return Ok(HostServiceStatusSnapshot::default());
    }
    let state = query_windows_service_status(NNDESK_SERVICE_NAME).map_err(|err| {
        tf(
            "desktop.service.query_status_failed",
            &[("error", &err.to_string())],
        )
    })?;
    Ok(map_host_service_state_to_snapshot_with_ipc(
        state,
        delegated_active,
        ipc_online,
    ))
}

/// 兼容既有单参入口：SCM 查询异常时返回「已安装但未运行」保护态而非误报未安装。
pub fn probe_host_service_snapshot(delegated_active: bool) -> HostServiceStatusSnapshot {
    match probe_host_service_snapshot_with_ipc(delegated_active, delegated_active) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            warn!("{err}");
            HostServiceStatusSnapshot {
                supported: true,
                installed: true,
                running: false,
                delegated_active,
                ipc_online: false,
                starting: false,
                stopping: false,
                ipc_connection_failed: false,
                desired_config_revision: 0,
                synced_config_revision: 0,
            }
        }
    }
}

impl DesktopUiBridge {
    /// 轮换本机临时验证码：服务委派模式下经命名管道通知系统服务轮换（GUI 主线程零阻塞投递），内嵌模式下本地同步轮换。
    pub(super) fn refresh_temporary_pin_impl(&self) -> Result<String, String> {
        if let Some(ref svc) = self.runtime.service_host {
            if is_real_gui_thread() {
                let svc_bg = Arc::clone(svc);
                self.runtime.runtime_handle.spawn(async move {
                    let _ = svc_bg.rotate_pin().await;
                });
                return Ok(svc.temporary_pin());
            }
            let svc_bg = Arc::clone(svc);
            return await_off_gui(
                &self.runtime.runtime_handle,
                Duration::from_secs(4),
                async move { svc_bg.rotate_pin().await },
            );
        }
        self.runtime.rotate_pin().map_err(|err| err.to_string())
    }

    /// 向主窗口事件循环投递打开指定设备端口映射抽屉指令。
    pub(super) fn open_port_forward_impl(&self, device_id: DeviceId) -> Result<(), String> {
        self.runtime
            .window_command_sender()
            .send(WindowCommand::OpenConsolePortForwardDrawer {
                device_id: Some(device_id),
            })
            .map_err(|err| {
                tf(
                    "desktop.service.open_port_forward_cmd_failed",
                    &[("error", &err.to_string())],
                )
            })
    }

    /// 向主窗口事件循环投递打开指定设备独立文件传输窗口指令。
    pub(super) fn open_file_transfer_window_impl(&self, device_id: DeviceId) -> Result<(), String> {
        self.runtime
            .window_command_sender()
            .send(WindowCommand::OpenFileTransferWindow { device_id })
            .map_err(|err| {
                tf(
                    "desktop.service.open_file_transfer_cmd_failed",
                    &[("error", &err.to_string())],
                )
            })
    }

    /// 受控 UAC 提权安装并启动 Windows 后台系统服务，回读 SCM 确认运行后自动重启桌面端切入服务委派模式；
    /// 若服务已在运行而当前实例尚未切入委派态（如用户从外部启动了服务），免提权直接重启生效；
    /// 若已委派但控制通道暂未就绪，在 5s 预算内退避重连，仍未就绪则返回可操作提示而非粗暴自重启桌面端。
    pub(super) fn enable_host_service_impl(&self) -> Result<String, String> {
        let delegated = self.runtime.is_service_delegated();
        let initial_ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let initial_ipc_failed = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.connection_failed());
        let mut current = probe_host_service_snapshot_with_ipc(delegated, initial_ipc_online)?;
        let current_scm_running = current.running && !current.starting && !current.stopping;
        current.ipc_online = current.ipc_online && current_scm_running;
        current.ipc_connection_failed =
            !current.ipc_online && current_scm_running && initial_ipc_failed;

        if current.stopping {
            *self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = current;
            return Ok(t("desktop.service.stopping").to_owned());
        }
        if current.starting {
            *self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = current;
            return Ok(t("desktop.service.starting").to_owned());
        }
        if current.running && !delegated && !is_isolated_runtime() {
            *self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = current;
            if schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx) {
                return Ok(t("desktop.service.ready_relaunching").to_owned());
            }
            return Err(t("desktop.service.running_relaunch_failed").to_owned());
        }
        if current.running && delegated {
            if !current.ipc_online {
                if let Some(svc) = self.runtime.service_host.as_ref() {
                    wait_and_retry_service_ipc(
                        svc,
                        &self.runtime.runtime_handle,
                        Duration::from_secs(5),
                    )?;
                }
                let retry_ipc_online = self
                    .runtime
                    .service_host
                    .as_ref()
                    .is_some_and(|svc| svc.is_online());
                let retry_ipc_failed = self
                    .runtime
                    .service_host
                    .as_ref()
                    .is_some_and(|svc| svc.connection_failed());
                current.ipc_online = retry_ipc_online;
                current.ipc_connection_failed = !retry_ipc_online && retry_ipc_failed;
                *self
                    .runtime
                    .cached_host_service_status
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = current.clone();
                if retry_ipc_online {
                    return Ok(t("desktop.service.enabled_running").to_owned());
                }
                return Err(t("desktop.service.ipc_not_ready").to_owned());
            }
            *self
                .runtime
                .cached_host_service_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = current;
            return Ok(t("desktop.service.enabled_running").to_owned());
        }
        launch_elevated_host_driver_setup(DriverSetupAction::InstallHostService).map_err(
            |err| {
                tf(
                    "desktop.service.enable_failed",
                    &[("error", &err.to_string())],
                )
            },
        )?;
        let ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let mut fresh =
            probe_host_service_snapshot_with_ipc(delegated, ipc_online).map_err(|err| {
                tf(
                    "desktop.service.query_after_enable_failed",
                    &[("error", &err)],
                )
            })?;
        if delegated
            && fresh.running
            && !fresh.starting
            && !fresh.stopping
            && let Some(svc) = self.runtime.service_host.as_ref()
        {
            wait_and_retry_service_ipc(svc, &self.runtime.runtime_handle, Duration::from_secs(5))?;
        }
        let ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let ipc_connection_failed = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.connection_failed());
        let scm_confirmed_running = fresh.running && !fresh.starting && !fresh.stopping;
        fresh.ipc_online = ipc_online && scm_confirmed_running;
        fresh.ipc_connection_failed =
            !fresh.ipc_online && scm_confirmed_running && ipc_connection_failed;
        *self
            .runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = fresh.clone();

        if !fresh.running {
            return Err(t("desktop.service.failed_to_start").to_owned());
        }
        if fresh.starting {
            return Ok(t("desktop.service.starting").to_owned());
        }
        if !delegated && !is_isolated_runtime() {
            if schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx) {
                return Ok(t("desktop.service.enabled_relaunching").to_owned());
            }
            return Err(t("desktop.service.enabled_relaunch_failed").to_owned());
        }
        Ok(t("desktop.service.enabled_running").to_owned())
    }

}
