//! 非桌面目标平台（如 Android / iOS 或裁剪 `desktop` 特性时）的诚实 `Unsupported` 宿主适配实现。
//!
//! 设计原因与安全约束：
//! - 修复原先 `#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]` 悬空分支误调
//!   Windows 专属 `SystemControlAdapter::system()` 或 Linux 自启/防休眠实现导致的编译炸裂与能力伪报；
//! - 所有能力位显式置 `false`、权限状态显式返回 `PermissionStatus::Unsupported`，所有变更操作
//!   返回强类型 `InfraError::Unsupported`（映射为 `AppError::InvalidState`），绝不静默吞错或返回假成功。
//!
//! @author kongweiguang

use nndesk_proto::AudioDeviceBrief;
use nndesk_session_core::{
    AppError,
    ports::{
        audio::AudioEndpointPort,
        system::{
            AutoStartPort, HostPlatformCapabilities, HostPowerControlPort, PermissionStatus,
            PlatformPermissionPort, PlatformPermissionState, RemotePowerAction, SleepInhibitPort,
        },
    },
};

use crate::error::InfraError;

/// 非桌面宿主环境下的诚实不支持（Fail-Closed）系统端口适配器。
#[derive(Clone, Copy, Debug, Default)]
pub struct UnsupportedHostPlatformAdapter;

impl UnsupportedHostPlatformAdapter {
    /// 构造非桌面目标或无 `desktop` 特性时的安全兜底宿主适配器。
    pub const fn new() -> Self {
        Self
    }
}

/// 构造统一格式的平台不支持错误，确保调用方收到明确中文根因说明。
fn unsupported_error(feature: &'static str, detail: &str) -> AppError {
    AppError::from(InfraError::Unsupported {
        feature,
        reason: detail.to_owned(),
    })
}

impl HostPowerControlPort for UnsupportedHostPlatformAdapter {
    /// 如实声明当前目标不支持任何桌面被控端电源、防窥屏、键鼠锁定或终端能力。
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities {
            supports_privacy_screen: false,
            supports_lock_input: false,
            supports_host_mute: false,
            supports_virtual_display: false,
            supports_ctrl_alt_del: false,
            supports_system_audio: false,
            supports_clipboard: false,
            supports_mic_passthrough: false,
            supports_voice_intercom: false,
            supports_display_mode_switch: false,
            supports_display_scale_switch: false,
            supports_quick_launch: false,
            supports_remote_terminal: false,
            missing_permissions: vec!["当前目标平台不支持作为桌面被控端宿主机运行".to_owned()],
        }
    }

    /// 拒绝执行远程电源与安全组合键动作，返回显式不支持错误。
    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Err(unsupported_error(
            "host_power_control",
            "当前目标平台不支持执行宿主机电源或安全组合键控制",
        ))
    }

    /// 拒绝开启被控端防窥黑屏；关闭（`false`）作为安全清理路径同样不允许伪装支持，仅在未启用态显式报错。
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Err(unsupported_error(
            "privacy_screen",
            "当前目标平台不支持桌面被控端隐私防窥屏",
        ))
    }

    /// 拒绝锁定本机物理键鼠输入。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(unsupported_error(
            "lock_remote_input",
            "当前目标平台不支持锁定物理键鼠输入",
        ))
    }

    /// 拒绝修改宿主机物理扬声器系统级静音状态。
    fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
        Err(unsupported_error(
            "host_audio_mute",
            "当前目标平台不支持宿主机物理扬声器静音控制",
        ))
    }

    /// 无状态适配器未曾修改宿主机音频状态，会话清理还原时幂等返回成功。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        Ok(())
    }
}

impl AutoStartPort for UnsupportedHostPlatformAdapter {
    /// 非桌面平台无桌面登录开机自启项，如实返回 `false`。
    fn is_enabled(&self) -> Result<bool, AppError> {
        Ok(false)
    }

    /// 拒绝在非桌面平台写入开机自启配置。
    fn set_enabled(&self, _enabled: bool) -> Result<(), AppError> {
        Err(unsupported_error(
            "auto_start",
            "当前目标平台不支持桌面登录开机自启配置",
        ))
    }
}

impl SleepInhibitPort for UnsupportedHostPlatformAdapter {
    /// 开启防休眠抑制时显式返回不支持错误；释放抑制（`false`）在析构/收尾路径幂等放行。
    fn set_inhibited(&self, inhibited: bool, _reason: &str) -> Result<(), AppError> {
        if inhibited {
            Err(unsupported_error(
                "sleep_inhibit",
                "当前目标平台不支持桌面级防休眠抑制适配器",
            ))
        } else {
            Ok(())
        }
    }

    /// 始终返回未处于防休眠抑制态。
    fn is_inhibited(&self) -> bool {
        false
    }
}

impl PlatformPermissionPort for UnsupportedHostPlatformAdapter {
    /// 如实报告桌面采屏、输入注入与系统环回音频在当前目标平台不受支持。
    fn check_permissions(&self) -> PlatformPermissionState {
        PlatformPermissionState {
            screen_capture: PermissionStatus::Unsupported,
            input_injection: PermissionStatus::Unsupported,
            audio_capture: PermissionStatus::Unsupported,
            missing_permissions: vec!["当前目标平台不支持桌面被控端权限探针".to_owned()],
            guidance: Some("当前操作系统仅作为主控端运行，不支持桌面被控端采屏与注入".to_owned()),
        }
    }

    /// 拒绝触发桌面被控端系统权限弹窗申请。
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        Err(unsupported_error(
            "platform_permissions",
            "当前目标平台不支持申请桌面被控端录屏或辅助功能权限",
        ))
    }

    /// 拒绝打开桌面被控端权限设置面板。
    fn open_permission_settings(&self, _permission: &str) -> Result<(), AppError> {
        Err(unsupported_error(
            "platform_permissions",
            "当前目标平台无对应的桌面被控端权限设置面板",
        ))
    }
}

impl AudioEndpointPort for UnsupportedHostPlatformAdapter {
    /// 非桌面平台不通过桌面端点路由枚举音频设备，返回空列表。
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    /// 非桌面平台不通过桌面端点路由枚举录音设备，返回空列表。
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    /// 拒绝在非桌面平台篡改系统默认麦克风端点。
    fn activate_virtual_mic_as_default(
        &self,
        _preferred_device_id: Option<&str>,
    ) -> Result<Option<AudioDeviceBrief>, AppError> {
        Err(unsupported_error(
            "virtual_mic_routing",
            "当前目标平台不支持虚拟麦克风默认录音端点路由",
        ))
    }

    /// 未曾修改系统默认麦克风端点，幂等返回 `Ok(false)`。
    fn restore_original_default_mic(&self) -> Result<bool, AppError> {
        Ok(false)
    }
}
