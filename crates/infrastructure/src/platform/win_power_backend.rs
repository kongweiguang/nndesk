//! Windows 宿主机平台能力声明与真实 Win32 `SystemControlBackend` 实现子模块。
//!
//! @author kongweiguang

use nndesk_application::ports::system::HostPlatformCapabilities;
#[cfg(windows)]
use nndesk_domain::PrivacyScreenMode;

use crate::{error::InfraError, platform::win_power::SystemControlBackend};

/// 构造 Windows 宿主机真实平台能力声明。
pub fn windows_host_capabilities(
    is_elevated: bool,
    has_virtual_display: bool,
) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: true,
        supports_lock_input: is_elevated,
        supports_host_mute: true,
        supports_virtual_display: has_virtual_display,
        supports_ctrl_alt_del: is_elevated,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: true,
        supports_display_mode_switch: true,
        supports_display_scale_switch: true,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions: Vec::new(),
    }
}

/// 基于真实 Win32 API 的系统电源与安全控制后端。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsSystemControlBackend;

#[cfg(windows)]
impl SystemControlBackend for WindowsSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::lock_workstation()
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::sign_out_session()
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::send_sas_ctrl_alt_del()
    }

    fn restart(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::initiate_power_transition(true)
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        crate::platform::win_power_win32::initiate_power_transition(false)
    }

    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        crate::platform::win_power_win32::set_block_input(locked)
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        self.set_privacy_mode(if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        })
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        crate::platform::win_privacy_curtain::set_windows_privacy_mode(mode)
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        crate::platform::win_power_win32::set_default_render_audio_muted(muted)
    }
}

#[cfg(not(windows))]
impl SystemControlBackend for WindowsSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("lock_screen"))
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("sign_out"))
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("send_ctrl_alt_del"))
    }

    fn restart(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("restart"))
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        Err(unsupported_platform_error("shutdown"))
    }

    fn set_remote_input_locked(&self, _locked: bool) -> Result<(), InfraError> {
        Err(unsupported_platform_error("lock_remote_input"))
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), InfraError> {
        Err(unsupported_platform_error("privacy_screen"))
    }
}

#[cfg(not(windows))]
fn unsupported_platform_error(action: &'static str) -> InfraError {
    InfraError::SystemControl {
        action,
        reason: "当前非 Windows 平台暂不支持该远端电源/安全系统控制操作".to_owned(),
    }
}
