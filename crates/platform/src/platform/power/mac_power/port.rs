//! `MacPowerControl` 的 `HostPowerControlPort` 应用端口实现。
//!
//! 拆分自 `power/mac_power.rs`，保持端口适配薄层与两阶段防窥核心逻辑分离。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_proto::PrivacyScreenMode;
use nndesk_session_core::{
    AppCatalogEntryV2, AppError, MobileViewportFitOutcome, MobileViewportFitParams,
    ports::system::{
        HostPlatformCapabilities, HostPowerControlPort, InstalledAppDescriptor,
        PlatformPermissionPort, RemotePowerAction,
    },
};

use super::{MacPowerControl, apps, mac_host_capabilities};
#[cfg(target_os = "macos")]
use super::{mute, native};
#[cfg(target_os = "macos")]
use crate::platform::win_apps::validate_launch_path;
use crate::{
    error::InfraError,
    platform::{mac_privacy_curtain::hide_mac_privacy_curtain, privacy_lifecycle::PrivacyResource},
};

impl HostPowerControlPort for MacPowerControl {
    /// 如实返回当前实际生效的隐私模式（零显示器降级为黑幕后不再伪报已关物理屏）。
    fn effective_privacy_mode(&self) -> PrivacyScreenMode {
        self.privacy_screen_mode()
    }

    /// 如实返回拓扑换代/恢复是否处于待确认失效状态。
    fn privacy_recovery_pending(&self) -> bool {
        self.lifecycle()
            .lock()
            .map(|c| c.recovery_pending())
            .unwrap_or(true)
    }

    /// 按真实资源账本兜底关闭仍残留的 macOS 防窥幕、Gamma 与光标（忽略会话布尔标记）。
    fn reconcile_security_resources(&self) -> Result<(), AppError> {
        self.resync_coordinator.cancel();
        let needs_cleanup = self.privacy_screen_mode() != PrivacyScreenMode::Off
            || self
                .lifecycle()
                .lock()
                .map(|c| c.needs_cleanup_on_exit() || c.recovery_pending())
                .unwrap_or(true);
        if !needs_cleanup {
            return Ok(());
        }
        let Ok(_serial) = self.layout_lock.lock() else {
            return Err(AppError::from(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥布局事务锁已中毒".to_owned(),
            }));
        };
        let now = std::time::Instant::now();
        if let Ok(mut guard) = self.active_privacy_mode.lock() {
            *guard = PrivacyScreenMode::Off;
        }
        let _ = self.lifecycle().lock().map(|mut c| {
            c.begin_all_recovery();
            let _ = c.force_target_off("宿主退出兜底恢复 macOS 防窥资源", now);
        });
        let hide_res = hide_mac_privacy_curtain();
        if hide_res.is_ok() {
            self.actual_gamma_dark.store(false, Ordering::Release);
            self.actual_cursor_hidden.store(false, Ordering::Release);
            if let Ok(mut lc) = self.lifecycle().lock() {
                for resource in [
                    PrivacyResource::CurtainWindows,
                    PrivacyResource::CursorHidden,
                    PrivacyResource::PhysicalDisplayTakeover,
                    PrivacyResource::CcdWatchdog,
                ] {
                    lc.confirm_resource_recovered(resource);
                }
                let _ = lc.note_recovery_attempt(Ok(()), now);
            }
            if let Ok(mut f) = self.privacy_failure.lock() {
                *f = None;
            }
        } else if let Ok(mut f) = self.privacy_failure.lock() {
            *f = Some("macOS 退出兜底恢复防窥幕布失败".to_owned());
        }
        hide_res.map_err(AppError::from)
    }

    /// 诚实上报 macOS 宿主机支持能力与实时缺失的 TCC 权限列表。
    fn capabilities(&self) -> HostPlatformCapabilities {
        let permissions = self.permission_checker.check_permissions();
        #[cfg(target_os = "macos")]
        {
            let mut caps = mac_host_capabilities(permissions.missing_permissions);
            caps.supports_system_audio = mute::supports_process_tap_runtime();
            caps.supports_virtual_display =
                crate::platform::mac_virtual_display::is_mac_virtual_display_supported();
            caps.supports_privacy_screen = self.privacy_exclusion_sync.is_some()
                && crate::platform::mac_privacy_curtain::is_mac_privacy_curtain_supported();
            let mute_probe = mute::probe_default_output_mute_support();
            caps.supports_host_mute = mute_probe.mode.supports_host_mute();
            tracing::info!(
                device_uid = %mute_probe.device_uid,
                device_name = %mute_probe.device_name,
                channel_count = mute_probe.channel_count,
                support_mode = ?mute_probe.mode,
                detail = ?mute_probe.detail,
                "macOS CoreAudio 默认输出静音能力探测"
            );
            caps
        }
        #[cfg(not(target_os = "macos"))]
        {
            mac_host_capabilities(permissions.missing_permissions)
        }
    }

    /// 执行锁屏、注销、重启或关机；对 macOS 不存在的 `SendCtrlAltDel` 明确返回不支持错误。
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        if matches!(action, RemotePowerAction::SendCtrlAltDel) {
            return Err(AppError::from(InfraError::Unsupported {
                feature: "send_ctrl_alt_del",
                reason: "macOS 不支持 Windows Ctrl+Alt+Del 安全注意序列".to_owned(),
            }));
        }
        #[cfg(target_os = "macos")]
        {
            match action {
                RemotePowerAction::LockScreen => native::lock_screen(),
                RemotePowerAction::SignOut => native::sign_out(),
                RemotePowerAction::Restart => native::restart(),
                RemotePowerAction::Shutdown => native::shutdown(),
                RemotePowerAction::SendCtrlAltDel => unreachable!(),
            }
            .map_err(AppError::from)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_power_action",
                reason: format!("当前非 macOS 平台，无法执行 macOS 电源动作 {action:?}"),
            }))
        }
    }

    /// 开关 macOS 被控端隐私防窥保护幕（默认映射到 `BlackoutCurtain` / `Off`）。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.apply_two_phase_privacy_mode(mode)
            .map_err(AppError::from)
    }

    fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.apply_two_phase_privacy_mode_with_ticket(mode, ticket)
            .map_err(AppError::from)
    }

    /// 精细切换 macOS 被控端防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff` 全黑 Gamma 真熄屏）。
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        self.apply_two_phase_privacy_mode(mode)
            .map_err(AppError::from)
    }

    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        self.apply_two_phase_privacy_mode_with_ticket(mode, ticket)
            .map_err(AppError::from)
    }

    /// macOS 无 Win32 `BlockInput` 等价安全物理输入锁定接口，诚实拒绝而非假成功。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "lock_remote_input",
            reason: "macOS 暂不支持系统级物理键鼠输入锁定".to_owned(),
        }))
    }

    /// 通过 CoreAudio 开关默认输出设备静音，并记录首次静音前的原始状态以便自动恢复。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.mute.set_muted(muted)
    }

    /// 断开会话时恢复连接前的 macOS 默认音频输出静音态。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.mute.restore()
    }

    /// 用户选择断开后不恢复远端声音设置时放弃已捕获的 CoreAudio 基线，防止 `Drop` 反向取消静音。
    fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        self.mute.discard_saved_audio_state()
    }

    /// 枚举 `/Applications` 与 `~/Applications` 下已安装的 `.app` 应用列表。
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(apps::list_mac_installed_apps())
    }

    /// 通过 macOS `open` 非阻塞启动目标 `.app` 或可执行程序。
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let trimmed = validate_launch_path(executable_path).map_err(AppError::from)?;
            let mut cmd = std::process::Command::new("open");
            cmd.arg(trimmed);
            if !args.is_empty() {
                cmd.arg("--args").args(args);
            }
            cmd.spawn().map(|_| ()).map_err(|err| {
                AppError::from(InfraError::SystemControl {
                    action: "launch_remote_app",
                    reason: format!("macOS 启动应用 {name}（{trimmed}）失败：{err}"),
                })
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (
                name,
                crate::platform::win_apps::validate_launch_path(executable_path)
                    .map_err(AppError::from)?,
                args,
            );
            Err(AppError::from(InfraError::Unsupported {
                feature: "quick_launch",
                reason: "当前非 macOS 平台，无法调用 macOS open 启动应用".to_owned(),
            }))
        }
    }

    /// 枚举 macOS 增强应用目录 V2。
    fn list_apps_catalog_v2(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        let entries = apps::list_mac_installed_apps_v2().map_err(AppError::from)?;
        Ok(entries
            .into_iter()
            .map(|entry| AppCatalogEntryV2 {
                name: entry.name,
                english_name: entry.english_name,
                executable_path: entry.executable_path,
                icon_key: entry.icon_key,
                is_running: entry.is_running,
                window_titles: entry.window_titles,
            })
            .collect())
    }

    /// 执行 macOS 活动窗口就地自适应或全量还原。
    fn apply_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        self.viewport_fit.apply(params)
    }
}
