//! 主控制台硬件编解码协调、服务重连/停用与安全延迟自重启（自 `ui_bridge_service.rs` 拆离）。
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

use super::DesktopUiBridge;
use crate::{
    runtime::WindowCommand, service_host_client::ServiceHostClient,
    session_bridge::is_real_gui_thread,
};

use super::service::{
    HARDWARE_CODEC_COORDINATION_TIMEOUT, await_off_gui, probe_host_service_snapshot_with_ipc,
};

impl DesktopUiBridge {
    pub(super) fn set_hardware_codec_enabled_impl(
        &self,
        enabled: bool,
    ) -> Result<HardwareCodecStatusSnapshot, HardwareCodecSettingError> {
        let current = self.runtime.hardware_codec_status();
        if enabled && current.mode == HardwareCodecMode::PlatformUnsupported {
            return Ok(current);
        }
        self.runtime
            .persist_hardware_codec_preference(enabled)
            .map_err(|err| {
                HardwareCodecSettingError::local(tf(
                    "desktop.service.hw_codec_save_failed",
                    &[("error", &err.to_string())],
                ))
            })?;
        let _local = self.runtime.apply_local_hardware_codec_toggle(enabled);
        let service_result = if let Some(svc) = self.runtime.service_host.clone() {
            // 在 spawn 前记录意图，成功、失败和超时都指向同一个原操作 revision。
            let revision = svc.record_hardware_codec_preference(enabled);
            await_off_gui(
                &self.runtime.runtime_handle,
                HARDWARE_CODEC_COORDINATION_TIMEOUT,
                async move {
                    let snap = svc.converge_hardware_codec_preference_await().await?;
                    if enabled
                        && snap.hardware_codec.as_ref().is_some_and(|dto| {
                            dto.user_enabled
                                && dto.mode
                                    == nndesk_infrastructure::HostHardwareCodecModeDto::SoftwareOnlyNoHardware
                                && !dto.hw_encoder
                        })
                        && let Err(err) = svc.await_hardware_codec_probe_await().await
                    {
                        tracing::warn!(
                            "等待后台系统服务在途硬件编解码探测收敛未完成（保持已收敛偏好）：{err}"
                        );
                    }
                    Ok::<(), String>(())
                },
            )
            .map_err(|err| (revision, err))
        } else {
            Ok(())
        };
        let _ = self
            .runtime
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
        match service_result {
            Ok(()) => Ok(self.runtime.hardware_codec_status()),
            Err((revision, err)) => Err(HardwareCodecSettingError::service(
                revision,
                tf("desktop.service.hw_codec_sync_failed", &[("error", &err)]),
            )),
        }
    }

    /// 顺序执行本机强制隔离重测与后台系统服务强制重测，避免并发 GPU 探测互相干扰。
    pub(super) fn reprobe_hardware_codecs_impl(
        &self,
    ) -> Result<HardwareCodecStatusSnapshot, String> {
        let current = self.runtime.hardware_codec_status();
        if current.mode == HardwareCodecMode::PlatformUnsupported {
            return Ok(current);
        }
        let local_status = self.runtime.reprobe_hardware_codecs(true);
        let service_result = if let Some(svc) = self.runtime.service_host.clone() {
            await_off_gui(
                &self.runtime.runtime_handle,
                HARDWARE_CODEC_COORDINATION_TIMEOUT,
                async move { svc.reprobe_hardware_codecs_await().await.map(|_| ()) },
            )
        } else {
            Ok(())
        };
        let _ = self
            .runtime
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
        match service_result {
            Ok(()) => Ok(self.runtime.hardware_codec_status()),
            Err(err) => {
                let _ = local_status;
                Err(tf(
                    "desktop.service.hw_codec_reprobe_failed",
                    &[("error", &err)],
                ))
            }
        }
    }

    /// 设置页「重试连接」：立即触发一次委派 IPC 权威重连与快照刷新并回写 SCM 状态缓存。
    pub(super) fn retry_host_service_connection_impl(
        &self,
    ) -> Result<HostServiceStatusSnapshot, String> {
        let Some(svc) = self.runtime.service_host.clone() else {
            return Ok(self.host_service_status_impl());
        };
        let result = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(30),
            async move { svc.retry_connect_await().await.map(|_| ()) },
        );
        let delegated = self.runtime.is_service_delegated();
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
        match probe_host_service_snapshot_with_ipc(delegated, ipc_online) {
            Ok(mut fresh) => {
                let scm_confirmed_running = fresh.running && !fresh.starting && !fresh.stopping;
                fresh.ipc_online = fresh.ipc_online && scm_confirmed_running;
                fresh.ipc_connection_failed =
                    !fresh.ipc_online && scm_confirmed_running && ipc_connection_failed;
                *self
                    .runtime
                    .cached_host_service_status
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = fresh.clone();
            }
            Err(err) => {
                warn!("重试连接后回读 SCM 服务状态失败，保留已有状态：{err}");
            }
        }
        let _ = self
            .runtime
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
        result?;
        Ok(self.host_service_status_impl())
    }

    /// 受控 UAC 提权停用并卸载 Windows 后台系统服务（未安装时跳过 UAC），回读 SCM 确认已停止后自动重启桌面端切回普通单进程模式。
    pub(super) fn disable_host_service_impl(&self) -> Result<String, String> {
        let delegated = self.runtime.is_service_delegated();
        let ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let current = probe_host_service_snapshot_with_ipc(delegated, ipc_online)?;
        if current.installed {
            launch_elevated_host_driver_setup(DriverSetupAction::UninstallHostService).map_err(
                |err| {
                    tf(
                        "desktop.service.disable_failed",
                        &[("error", &err.to_string())],
                    )
                },
            )?;
        }
        let ipc_online = self
            .runtime
            .service_host
            .as_ref()
            .is_some_and(|svc| svc.is_online());
        let fresh = probe_host_service_snapshot_with_ipc(delegated, ipc_online).map_err(|err| {
            tf(
                "desktop.service.query_after_disable_failed",
                &[("error", &err)],
            )
        })?;
        *self
            .runtime
            .cached_host_service_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = fresh.clone();

        if fresh.running || fresh.stopping {
            return Err(t("desktop.service.still_stopping").to_owned());
        }
        if let Some(ref svc) = self.runtime.service_host {
            svc.transition_connected_online(false);
            let _ = self
                .runtime
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        if self.runtime.is_service_delegated() && !is_isolated_runtime() {
            if schedule_self_relaunch_and_quit(&self.runtime.window_cmd_tx) {
                return Ok(t("desktop.service.disabled_relaunching").to_owned());
            }
            return Err(t("desktop.service.disabled_relaunch_failed").to_owned());
        }
        Ok(t("desktop.service.disabled").to_owned())
    }
}


/// 判断当前进程是否通过 `NNDESK_CONFIG_ROOT` 运行在显式隔离目录模式（如双开测试或验收沙盒），
/// 隔离模式下禁止自动切入机器级 SCM 系统服务或拉起自重启。
pub(crate) fn is_isolated_runtime() -> bool {
    std::env::var_os(CONFIG_ROOT_ENV_VAR).is_some_and(|v| !v.is_empty())
}

/// 在 Windows 生产环境通过绝对路径 PowerShell 延迟拉起新实例并请求当前实例优雅退出：
/// - 彻底规避 `cmd.exe /C` 对含空格路径（如 `C:\Program Files\nnDesk\nnDesk.exe`）的引号转义失效及元字符注入风险；
/// - 当当前实例处于 `RestrictedElevatedToken` 或 `RealAdmin` 时，优先经 Explorer 桌面外壳代理启动重启脚本，
///   确保重启后的 `nnDesk.exe` 恢复干净普通用户令牌（修复假提权锁死并避免 UIPI 破坏拖放），无桌面外壳时回退直启。
pub(crate) fn schedule_self_relaunch_and_quit(
    window_cmd_tx: &crossbeam_channel::Sender<WindowCommand>,
) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        use nndesk_infrastructure::platform::win_elevation::{
            WindowsProcessElevationState, build_windows_relaunch_ps_encoded_command,
            current_process_elevation_state, launch_via_explorer_shell,
            resolve_windows_powershell_exe,
        };
        use tracing::{info, warn};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const SW_HIDE: i32 = 0;

        let Ok(exe_path) = std::env::current_exe() else {
            return false;
        };
        let ps_exe = resolve_windows_powershell_exe();
        let current_pid = std::process::id();

        let should_escape_via_explorer = matches!(
            current_process_elevation_state(),
            Ok(WindowsProcessElevationState::RestrictedElevatedToken
                | WindowsProcessElevationState::RealAdmin)
        );
        if should_escape_via_explorer {
            let encoded = build_windows_relaunch_ps_encoded_command(&exe_path, current_pid);
            let ps_args =
                format!("-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand {encoded}");
            match launch_via_explorer_shell(&ps_exe, &ps_args, exe_path.parent(), "open", SW_HIDE) {
                Ok(()) => {
                    if window_cmd_tx.send(WindowCommand::QuitApplication).is_ok() {
                        info!(
                            exe = %exe_path.display(),
                            "已通过 Explorer 桌面外壳安排自重启以恢复干净普通用户令牌"
                        );
                        return true;
                    }
                    warn!("桌面端窗口命令通道已关闭，无法触发自动退出重启，请手动重启 nnDesk");
                    return false;
                }
                Err(err) => {
                    warn!("经 Explorer 桌面外壳安排自重启失败，回退直启：{err}");
                }
            }
        }

        let current_pid_str = current_pid.to_string();
        // 显式等待旧 PID 退出后再以可执行文件所在目录为工作目录拉起新实例，彻底消除 1.2s 盲睡导致的单实例竞态双杀。
        match Command::new(&ps_exe)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                "Wait-Process -Id ([int]$env:NNDESK_OLD_PID) -Timeout 12 -ErrorAction SilentlyContinue; $wd = Split-Path -Parent $env:NNDESK_RELAUNCH_EXE; Start-Process -FilePath $env:NNDESK_RELAUNCH_EXE -WorkingDirectory $wd",
            ])
            .env("NNDESK_OLD_PID", &current_pid_str)
            .env("NNDESK_RELAUNCH_EXE", &exe_path)
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => {
                if window_cmd_tx.send(WindowCommand::QuitApplication).is_ok() {
                    info!(exe = %exe_path.display(), "已安排桌面端延迟自重启以完成服务托管模式切换");
                    true
                } else {
                    warn!("桌面端窗口命令通道已关闭，无法触发自动退出重启，请手动重启 nnDesk");
                    false
                }
            }
            Err(err) => {
                warn!("安排桌面端自动重启失败，请手动重启 nnDesk：{err}");
                false
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window_cmd_tx;
        false
    }
}
