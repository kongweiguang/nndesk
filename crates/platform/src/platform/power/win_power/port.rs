//! `SystemControlAdapter` 的 `HostPowerControlPort` 应用端口实现。
//!
//! 拆分自 `power/win_power.rs`，保持端口适配薄层与核心状态机分离。
//!
//! @author kongweiguang

use nndesk_proto::PrivacyScreenMode;
use nndesk_session_core::{
    AppCatalogEntryV2, AppError, MobileViewportFitOutcome, MobileViewportFitParams,
    RemotePowerAction,
    ports::system::{
        DisplayModeDescriptor, HostPlatformCapabilities, HostPowerControlPort,
        InstalledAppDescriptor,
    },
};

use super::SystemControlAdapter;
#[cfg(windows)]
use crate::platform::win_power_backend::windows_host_capabilities;
use crate::{
    error::InfraError,
    platform::{
        win_apps::{
            launch_windows_remote_app, list_windows_installed_apps, list_windows_installed_apps_v2,
        },
        win_display_mode::{
            list_windows_display_modes, restore_windows_display_settings, set_windows_display_mode,
            set_windows_display_scale,
        },
    },
};

impl HostPowerControlPort for SystemControlAdapter {
    fn capabilities(&self) -> HostPlatformCapabilities {
        #[cfg(windows)]
        {
            let elevated =
                crate::platform::win_power_win32::is_current_process_elevated().unwrap_or(false);
            let has_vdd = crate::platform::win_power_win32::has_virtual_display_driver();
            windows_host_capabilities(elevated, has_vdd)
        }
        #[cfg(not(windows))]
        {
            HostPlatformCapabilities {
                supports_privacy_screen: false,
                supports_lock_input: false,
                supports_host_mute: false,
                supports_virtual_display: false,
                supports_ctrl_alt_del: false,
                supports_system_audio: false,
                supports_clipboard: true,
                supports_mic_passthrough: false,
                supports_voice_intercom: false,
                supports_display_mode_switch: false,
                supports_display_scale_switch: false,
                supports_quick_launch: false,
                supports_remote_terminal: false,
                missing_permissions: Vec::new(),
            }
        }
    }

    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        SystemControlAdapter::execute_power_action(self, action).map_err(AppError::from)
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_screen(self, enabled).map_err(AppError::from)
    }

    fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_screen_with_ticket(self, enabled, ticket)
            .map_err(AppError::from)
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_mode(self, mode).map_err(AppError::from)
    }

    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_mode_with_ticket(self, mode, ticket)
            .map_err(AppError::from)
    }

    fn set_input_locked(&self, locked: bool) -> Result<(), AppError> {
        SystemControlAdapter::set_remote_input_locked(self, locked).map_err(AppError::from)
    }

    fn effective_privacy_mode(&self) -> PrivacyScreenMode {
        self.privacy_screen_mode()
    }

    fn privacy_recovery_pending(&self) -> bool {
        SystemControlAdapter::privacy_recovery_pending(self)
    }

    fn input_lock_recovery_pending(&self) -> bool {
        SystemControlAdapter::input_lock_recovery_pending(self)
    }

    fn input_lock_recovery_pending_for_owner(&self, owner: &str) -> bool {
        SystemControlAdapter::input_lock_recovery_pending_for_owner(self, owner)
    }

    fn input_lock_held(&self) -> bool {
        self.is_remote_input_locked()
    }

    fn input_lock_held_for_owner(&self, owner: &str) -> bool {
        #[cfg(windows)]
        if self.use_physical_input_ledger {
            return crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .has_active_lock_for_owner(owner);
        }
        let _ = owner;
        self.is_remote_input_locked()
    }

    fn reconcile_security_resources(&self) -> Result<(), AppError> {
        let mut errors = Vec::new();
        #[cfg(windows)]
        {
            if let Err(err) =
                crate::platform::win_privacy_curtain::reconcile_windows_privacy_resources_for_exit()
            {
                errors.push(err.to_string());
            }
            match crate::platform::physical_input_lock::force_unlock_all() {
                Ok(()) => {
                    if let Ok(mut guard) = self.lock_state() {
                        guard.input_locked = false;
                        guard.privacy_mode = PrivacyScreenMode::Off;
                    }
                }
                Err(err) => errors.push(err.to_string()),
            }
        }
        #[cfg(not(windows))]
        {
            let state_privacy = self
                .state
                .lock()
                .map(|g| g.privacy_mode != PrivacyScreenMode::Off)
                .unwrap_or(true);
            if (state_privacy || SystemControlAdapter::privacy_recovery_pending(self))
                && let Err(err) = self
                    .backend
                    .set_privacy_mode(PrivacyScreenMode::Off)
                    .and_then(|()| {
                        self.lock_state()?.privacy_mode = PrivacyScreenMode::Off;
                        Ok(())
                    })
            {
                errors.push(err.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(AppError::from(InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("兜底恢复隐私屏/物理输入锁失败：{}", errors.join("；")),
            }))
        }
    }

    fn set_input_locked_for_owner(&self, locked: bool, owner: &str) -> Result<(), AppError> {
        SystemControlAdapter::set_remote_input_locked_for_owner(self, locked, owner)
            .map_err(AppError::from)
    }

    fn set_input_locked_for_owner_with_ticket(
        &self,
        locked: bool,
        owner: &str,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        SystemControlAdapter::set_remote_input_locked_for_owner_with_ticket(
            self, locked, owner, ticket,
        )
        .map_err(AppError::from)
    }

    fn force_release_input_lock(&self) -> Result<(), AppError> {
        SystemControlAdapter::force_release_remote_input(self).map_err(AppError::from)
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        SystemControlAdapter::set_host_audio_muted(self, muted)
            .map(|_| ())
            .map_err(AppError::from)
    }

    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        SystemControlAdapter::restore_host_audio_state(self).map_err(AppError::from)
    }

    fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        SystemControlAdapter::discard_saved_audio_state(self).map_err(AppError::from)
    }

    fn list_display_modes(&self, display_id: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        list_windows_display_modes(display_id).map_err(AppError::from)
    }

    fn set_display_mode(
        &self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), AppError> {
        set_windows_display_mode(display_id, width, height, refresh_hz).map_err(AppError::from)
    }

    fn set_display_scale(&self, display_id: u16, scale_percent: u16) -> Result<(), AppError> {
        set_windows_display_scale(display_id, scale_percent).map_err(AppError::from)
    }

    fn restore_display_settings(&self) -> Result<(), AppError> {
        restore_windows_display_settings().map_err(AppError::from)
    }

    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        list_windows_installed_apps().map_err(AppError::from)
    }

    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        launch_windows_remote_app(name, executable_path, args).map_err(AppError::from)
    }

    /// 将阻塞式 Shell 查询留给按需入口，扫描目录时不分配 GDI 资源。
    #[cfg(windows)]
    fn extract_app_icon_png(&self, executable_path: &str) -> Result<Option<Vec<u8>>, AppError> {
        crate::platform::win_apps::icons::extract_app_icon_png(executable_path)
    }

    /// 单应用目录和实际启动共享快捷方式解析，避免保存不能附着的入口。
    #[cfg(windows)]
    fn list_standalone_apps(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        Ok(self
            .list_apps_catalog_v2()?
            .into_iter()
            .filter(|entry| {
                crate::platform::win_apps::standalone_target_path(&entry.executable_path).is_some()
            })
            .collect())
    }

    fn list_apps_catalog_v2(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        let entries = list_windows_installed_apps_v2().map_err(AppError::from)?;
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

    fn apply_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        self.viewport_fit.apply(params)
    }
}
