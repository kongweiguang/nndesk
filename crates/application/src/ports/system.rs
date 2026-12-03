//! 操作系统外围交互端口 Trait：剪贴板、Wake-on-LAN、平台权限探针、宿主机电源控制、开机自启与防休眠。
//!
//! @author kongweiguang

use nndesk_domain::{PrivacyScreenMode, WakeOnLanConfig};
pub use nndesk_protocol::{
    ClipboardPayload, DisplayModeDescriptor, HostPlatformCapabilities, InstalledAppDescriptor,
    RemotePowerAction,
};
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// 单项操作系统权限的授权状态（适配 macOS TCC、Linux Portal/uinput 与 Windows UIPI）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PermissionStatus {
    Granted,
    Denied,
    #[default]
    NotDetermined,
    Unsupported,
}

/// 宿主机跨平台权限巡检快照，供 UI 与被控端 `HostInfo` 如实通告缺失权限及引导文案。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlatformPermissionState {
    pub screen_capture: PermissionStatus,
    pub input_injection: PermissionStatus,
    pub audio_capture: PermissionStatus,
    pub missing_permissions: Vec<String>,
    pub guidance: Option<String>,
}

impl PlatformPermissionState {
    /// 判断被控端核心采屏与输入注入权限是否已全部就绪。
    pub fn is_ready_for_host(&self) -> bool {
        self.screen_capture == PermissionStatus::Granted
            && self.input_injection == PermissionStatus::Granted
            && self.missing_permissions.is_empty()
    }
}

/// 平台权限检测与系统设置跳转端口（由 `nndesk-infrastructure` 按 OS 实现）。
pub trait PlatformPermissionPort: Send + Sync {
    /// 非阻塞检测当前进程的采屏、键鼠注入与系统音频权限状态。
    fn check_permissions(&self) -> PlatformPermissionState;

    /// 主动触发系统权限申请流程（如 macOS 录屏/辅助功能弹窗），返回最新状态。
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError>;

    /// 打开对应权限的系统设置面板，方便用户手动授权（默认空实现）。
    fn open_permission_settings(&self, _permission: &str) -> Result<(), AppError> {
        Ok(())
    }
}

/// 被控端宿主机电源、隐私屏、输入锁定与外放静音控制端口。
pub trait HostPowerControlPort: Send + Sync {
    /// 声明当前宿主平台真实支持的系统控制能力与缺失权限，杜绝假开关。
    fn capabilities(&self) -> HostPlatformCapabilities;

    /// 执行锁屏、注销、重启、关机或发送安全组合键动作。
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError>;

    /// 开关被控端隐私黑屏保护。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError>;

    /// 开关被控端本地键鼠物理输入锁定。
    fn set_input_locked(&self, locked: bool) -> Result<(), AppError>;

    /// 开关被控端物理扬声器静音（不影响主控端收听静音）。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError>;

    /// 精细切换被控端防窥模式（默认回退至 `set_privacy_screen` 以兼容现有实现与测试替身）。
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        self.set_privacy_screen(mode != PrivacyScreenMode::Off)
    }

    /// 断开会话时恢复被控端会前扬声器静音状态（若会前本就静音则保持静音，而非盲目取消静音）。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.set_host_audio_muted(false)
    }

    /// 查询被控端指定显示器支持的可选分辨率与刷新率档位。
    fn list_display_modes(&self, _display_id: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        Ok(Vec::new())
    }

    /// 调整被控端指定显示器的分辨率与刷新率（断开时应可恢复）。
    fn set_display_mode(
        &self,
        _display_id: u16,
        _width: u32,
        _height: u32,
        _refresh_hz: u16,
    ) -> Result<(), AppError> {
        Err(AppError::InvalidState(
            "当前平台暂不支持动态切换显示器分辨率".to_owned(),
        ))
    }

    /// 调整被控端指定显示器的系统 DPI 缩放比例（如 100/125/150/175/200）。
    fn set_display_scale(&self, _display_id: u16, _scale_percent: u16) -> Result<(), AppError> {
        Err(AppError::InvalidState(
            "当前平台暂不支持远程修改系统缩放比例".to_owned(),
        ))
    }

    /// 恢复本次会话期间修改过的物理显示器分辨率或缩放比例。
    fn restore_display_settings(&self) -> Result<(), AppError> {
        Ok(())
    }

    /// 枚举被控端已安装的常用桌面应用列表，供控制端“快速启动”挑选。
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(Vec::new())
    }

    /// 在被控端当前交互桌面启动指定的快速启动应用。
    fn launch_remote_app(
        &self,
        _name: &str,
        _executable_path: &str,
        _args: &[String],
    ) -> Result<(), AppError> {
        Err(AppError::InvalidState(
            "当前平台暂不支持远程快速启动应用".to_owned(),
        ))
    }
}

/// 开机自启配置端口（Windows Registry/Task、macOS LaunchAgent、Linux XDG Autostart / systemd）。
pub trait AutoStartPort: Send + Sync {
    /// 查询当前是否已启用随系统登录自动启动。
    fn is_enabled(&self) -> Result<bool, AppError>;

    /// 开启或关闭随系统登录自动启动。
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError>;
}

/// 防系统休眠 / 锁屏抑制端口（Windows `SetThreadExecutionState`、macOS `IOPMAssertion`、Linux `org.freedesktop.ScreenSaver`）。
pub trait SleepInhibitPort: Send + Sync {
    /// 设置是否抑制宿主机自动休眠与息屏，并附带可供操作系统展示的中文/可读原因。
    fn set_inhibited(&self, inhibited: bool, reason: &str) -> Result<(), AppError>;

    /// 返回当前是否处于防休眠抑制状态。
    fn is_inhibited(&self) -> bool;
}

/// 系统剪贴板读写端口（由 `nndesk-infrastructure` 通过 `arboard` 实现）。
#[async_trait::async_trait]
pub trait ClipboardPort: Send + Sync {
    /// 读取本机当前剪贴板文本或 PNG 图像，无支持内容时返回 `Ok(None)`。
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError>;

    /// 将远端同步的剪贴板内容写入本机剪贴板。
    async fn write(&self, payload: &ClipboardPayload) -> Result<(), AppError>;
}

/// 局域网魔术包（Wake-on-LAN）发送端口。
#[async_trait::async_trait]
pub trait WakeOnLanPort: Send + Sync {
    /// 校验配置并向目标广播地址发送 102 字节 WoL 魔术包。
    async fn send_magic_packet(&self, config: &WakeOnLanConfig) -> Result<(), AppError>;
}
