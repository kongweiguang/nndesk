//! Windows 电源与安全系统控制适配：锁屏、注销、重启、关机、SendSAS（Ctrl+Alt+Del）、键鼠锁定与隐私熄屏。
//!
//! 安全约束：
//! - 任何底层系统调用失败（如缺少 `SeShutdownPrivilege`、未以提权/系统服务运行导致 `BlockInput` 或 `SendSAS` 拒绝访问）
//!   均如实返回结构化错误，绝不返回假成功；
//! - `InputLockGuard` 与 `SessionSystemControlGuard` 在 `Drop` 时强制自动执行 `BlockInput(FALSE)` 与唤醒显示器，
//!   杜绝远控会话断开或 panic 展开后把被控端宿主机键鼠永久锁死或屏幕永久黑屏；
//! - 通过 `SystemControlBackend` trait 实现依赖注入，自动化测试必须使用零副作用模拟后端，严禁触发真实宿主机关机/重启/锁屏/熄屏。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use nndesk_application::{
    AppError, RemotePowerAction,
    ports::system::{
        AutoStartPort, DisplayModeDescriptor, HostPlatformCapabilities, HostPowerControlPort,
        InstalledAppDescriptor, PermissionStatus, PlatformPermissionPort, PlatformPermissionState,
        SleepInhibitPort,
    },
};
use nndesk_domain::PrivacyScreenMode;

#[cfg(windows)]
use crate::platform::win_privacy_curtain::set_windows_privacy_mode;
use crate::{
    error::InfraError,
    platform::{
        win_apps::{launch_windows_remote_app, list_windows_installed_apps},
        win_display_mode::{
            list_windows_display_modes, restore_windows_display_settings, set_windows_display_mode,
            set_windows_display_scale,
        },
        win_session::quote_windows_command_arg,
    },
};

/// Windows 当前用户登录自启动注册表子键（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。
pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Windows 登录自启动注册表值名称。
pub const WINDOWS_AUTOSTART_VALUE_NAME: &str = "NNDesk";

/// 构造 Windows 宿主机真实平台能力声明：
/// 未提权/非系统服务运行时诚实声明 `supports_lock_input = false` 与 `supports_ctrl_alt_del = false`，
/// 虚拟屏按真实可用 IddCx 驱动探测结果上报，杜绝假开关。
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
        missing_permissions: Vec::new(),
    }
}

/// 评估 Windows 宿主机权限状态：普通交互桌面即可采屏、键鼠注入与系统音频回环，未提权时给出 UAC/SAS 提示文案。
pub fn evaluate_windows_permissions(is_elevated: bool) -> PlatformPermissionState {
    let guidance = if is_elevated {
        None
    } else {
        Some(
            "当前以标准用户运行：支持常规远程协助；如需操作 UAC 提权窗口、发送 Ctrl+Alt+Del 或锁定物理键鼠，请以管理员或系统服务运行。"
                .to_owned(),
        )
    };
    PlatformPermissionState {
        screen_capture: PermissionStatus::Granted,
        input_injection: PermissionStatus::Granted,
        audio_capture: PermissionStatus::Granted,
        missing_permissions: Vec::new(),
        guidance,
    }
}

/// 构造写入 Windows `HKCU\...\Run` 的启动命令行（遵循 `CommandLineToArgvW` 精确引号转义）。
pub fn build_windows_autostart_command(
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("executable_path", "可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "可执行文件路径不能为空",
        ));
    }

    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(quote_windows_command_arg(exe_str, true)?);
    for arg in args {
        parts.push(quote_windows_command_arg(arg, false)?);
    }
    Ok(parts.join(" "))
}

/// 操作系统电源与安全控制底层后端抽象，生产使用 `WindowsSystemControlBackend`，测试注入零副作用桩。
pub trait SystemControlBackend: Send + Sync {
    /// 锁定当前交互式用户桌面（Win32 `LockWorkStation`）。
    fn lock_screen(&self) -> Result<(), InfraError>;

    /// 注销当前用户会话（Win32 `ExitWindowsEx(EWX_LOGOFF)`）。
    fn sign_out(&self) -> Result<(), InfraError>;

    /// 模拟安全注意序列 Ctrl+Alt+Del（动态加载 `sas.dll` 调用 `SendSAS(FALSE)`）。
    fn send_ctrl_alt_del(&self) -> Result<(), InfraError>;

    /// 重启宿主机（申请 `SeShutdownPrivilege` 后调用 `InitiateSystemShutdownExW`）。
    fn restart(&self) -> Result<(), InfraError>;

    /// 关闭宿主机（申请 `SeShutdownPrivilege` 后调用 `InitiateSystemShutdownExW`）。
    fn shutdown(&self) -> Result<(), InfraError>;

    /// 锁定或解除锁定本机物理键鼠输入（Win32 `BlockInput`）。
    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError>;

    /// 开启或关闭隐私防窥黑屏（默认映射至 `BlackoutCurtain` / `Off`）。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError>;

    /// 精细切换被控端防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff`）。
    /// 默认回退至 `set_privacy_screen` 以兼容现有模拟后端，生产 Windows 后端直接覆写以启用 `WDA_EXCLUDEFROMCAPTURE` 幕布。
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        self.set_privacy_screen(mode != PrivacyScreenMode::Off)
    }

    /// 开启或关闭宿主机默认音频输出设备的系统级静音，并返回变更前的原始静音状态。
    /// 未覆写的自定义桩默认返回 `InfraError::Unsupported`（绝不假成功）。
    fn set_host_audio_muted(&self, _muted: bool) -> Result<bool, InfraError> {
        Err(InfraError::Unsupported {
            feature: "host_audio_mute",
            reason: "当前系统控制后端未实现宿主机扬声器静音控制".to_owned(),
        })
    }
}

/// 记录本适配器当前是否持有输入锁定、隐私防窥模式或宿主机扬声器静音接管状态，便于幂等恢复安全默认值。
#[derive(Default)]
struct SystemControlState {
    input_locked: bool,
    privacy_mode: PrivacyScreenMode,
    /// 首次开启宿主机静音前读取到的原始物理静音态；用于断开或 `Drop` 时精确还原，绝不造成永久静音。
    original_host_muted: Option<bool>,
    /// 标记当前是否正处于本适配器开启的宿主机静音态，避免重复调用覆盖原始状态或多余触发系统调用。
    host_audio_muted_active: bool,
}

/// 生产级系统电源与安全控制适配器：封装可注入后端、状态追踪与 RAII 安全回滚守卫。
#[derive(Clone)]
pub struct SystemControlAdapter {
    backend: Arc<dyn SystemControlBackend>,
    state: Arc<Mutex<SystemControlState>>,
}

impl Default for SystemControlAdapter {
    fn default() -> Self {
        Self::system()
    }
}

impl SystemControlAdapter {
    /// 构造默认宿主机系统控制适配器（Windows 调用真实 Win32 API，非 Windows 明确返回不支持错误）。
    pub fn system() -> Self {
        Self::with_backend(Arc::new(WindowsSystemControlBackend))
    }

    /// 注入自定义系统控制后端（供零副作用集成测试使用）。
    pub fn with_backend(backend: Arc<dyn SystemControlBackend>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(SystemControlState::default())),
        }
    }

    /// 锁定当前用户桌面。
    pub fn lock_screen(&self) -> Result<(), InfraError> {
        self.backend.lock_screen()
    }

    /// 注销当前用户会话。
    pub fn sign_out(&self) -> Result<(), InfraError> {
        self.backend.sign_out()
    }

    /// 触发系统安全注意序列（Ctrl+Alt+Del）。
    pub fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        self.backend.send_ctrl_alt_del()
    }

    /// 重启宿主机。
    pub fn restart(&self) -> Result<(), InfraError> {
        self.backend.restart()
    }

    /// 关闭宿主机。
    pub fn shutdown(&self) -> Result<(), InfraError> {
        self.backend.shutdown()
    }

    /// 按协议层 `RemotePowerAction` 派发对应的真实系统电源或安全组合键动作。
    pub fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), InfraError> {
        match action {
            RemotePowerAction::LockScreen => self.lock_screen(),
            RemotePowerAction::SignOut => self.sign_out(),
            RemotePowerAction::Restart => self.restart(),
            RemotePowerAction::Shutdown => self.shutdown(),
            RemotePowerAction::SendCtrlAltDel => self.send_ctrl_alt_del(),
        }
    }

    /// 锁定或解除锁定本机物理键鼠输入，并同步更新内部安全追踪状态。
    pub fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        self.backend.set_remote_input_locked(locked)?;
        let mut guard = self.lock_state()?;
        guard.input_locked = locked;
        Ok(())
    }

    /// 精细切换本机隐私防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff`），并同步更新内部安全追踪状态。
    pub fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        self.backend.set_privacy_mode(mode)?;
        let mut guard = self.lock_state()?;
        guard.privacy_mode = mode;
        Ok(())
    }

    /// 开启或关闭本机隐私防窥黑屏：开启时默认委托 `PrivacyScreenMode::BlackoutCurtain`，关闭委托 `Off`。
    pub fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.set_privacy_mode(mode)
    }

    /// 断开会话时按首次接管前记录的 `original_host_muted` 精确恢复宿主机扬声器静音态：
    /// 若会前本就静音（`Some(true)`）则保持/恢复静音，绝不盲目取消静音；未曾接管时幂等返回 `Ok(())`。
    pub fn restore_host_audio_state(&self) -> Result<(), InfraError> {
        let original_host_muted = {
            let guard = self.lock_state()?;
            guard.original_host_muted
        };
        let Some(original_muted) = original_host_muted else {
            return Ok(());
        };
        self.backend.set_host_audio_muted(original_muted)?;
        let mut guard = self.lock_state()?;
        guard.original_host_muted = None;
        guard.host_audio_muted_active = false;
        Ok(())
    }

    /// 可逆地开启或关闭宿主机默认扬声器静音，并返回变更前的静音状态：
    /// - 首次开启静音（`muted = true`）时记住宿主机连接前的原始静音态 `original_host_muted`；
    /// - 重复调用 `set_host_audio_muted(true)` 或在未静音状态下调用 `set_host_audio_muted(false)` 严格幂等且不覆写原态；
    /// - 若会话结束前未手动关闭静音，`restore_safe_defaults()` / `SessionSystemControlGuard::drop` 自动恢复至原始静音态。
    pub fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        {
            let guard = self.lock_state()?;
            if muted && guard.host_audio_muted_active {
                return Ok(true);
            }
            if !muted && !guard.host_audio_muted_active {
                return Ok(false);
            }
        }

        let previous = self.backend.set_host_audio_muted(muted)?;
        let mut guard = self.lock_state()?;
        if muted {
            if guard.original_host_muted.is_none() {
                guard.original_host_muted = Some(previous);
            }
            guard.host_audio_muted_active = true;
        } else {
            guard.host_audio_muted_active = false;
            // 原态本就不静音时，手动关闭静音即已回到连接前状态，清空恢复记录；
            // 原态原本就是静音时保留 `Some(true)`，以便退出会话时仍能恢复用户原有静音态。
            if guard.original_host_muted == Some(false) {
                guard.original_host_muted = None;
            }
        }
        Ok(previous)
    }

    /// 查询当前是否由本适配器处于输入锁定状态。
    pub fn is_remote_input_locked(&self) -> bool {
        self.state
            .lock()
            .map(|guard| guard.input_locked)
            .unwrap_or(false)
    }

    /// 查询当前是否由本适配器处于任意隐私防窥保护状态。
    pub fn is_privacy_screen_enabled(&self) -> bool {
        self.privacy_screen_mode() != PrivacyScreenMode::Off
    }

    /// 查询当前由本适配器激活的精细隐私防窥模式。
    pub fn privacy_screen_mode(&self) -> PrivacyScreenMode {
        self.state
            .lock()
            .map(|guard| guard.privacy_mode)
            .unwrap_or(PrivacyScreenMode::Off)
    }

    /// 查询当前是否由本适配器开启了宿主机物理扬声器静音。
    pub fn is_host_audio_muted(&self) -> bool {
        self.state
            .lock()
            .map(|guard| guard.host_audio_muted_active)
            .unwrap_or(false)
    }

    /// 返回首次静音前记录的宿主机原始静音状态（若尚未接管或已完整还原，则为 `None`）。
    pub fn original_host_audio_muted(&self) -> Option<bool> {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.original_host_muted)
    }

    /// 立即锁定远端键鼠并返回 RAII `InputLockGuard`；离开作用域或 panic 展开时自动解除锁定。
    pub fn acquire_input_lock_guard(&self) -> Result<InputLockGuard, InfraError> {
        self.set_remote_input_locked(true)?;
        Ok(InputLockGuard {
            adapter: self.clone(),
            armed: true,
        })
    }

    /// 构造绑定当前适配器的会话级 RAII 安全守卫，离开作用域时无条件解除输入锁定、关闭隐私黑屏并还原宿主机扬声器原静音态。
    pub fn session_guard(&self) -> SessionSystemControlGuard {
        SessionSystemControlGuard {
            adapter: self.clone(),
        }
    }

    /// 幂等恢复宿主机安全交互默认状态：逐项解除输入锁定、关闭隐私黑屏并恢复连接前宿主机静音态（单项失败不阻断其余恢复）。
    pub fn restore_safe_defaults(&self) -> Result<(), InfraError> {
        let (need_unlock, need_wake, has_saved_audio) = {
            let guard = self.lock_state()?;
            (
                guard.input_locked,
                guard.privacy_mode != PrivacyScreenMode::Off,
                guard.original_host_muted.is_some(),
            )
        };
        if !need_unlock && !need_wake && !has_saved_audio {
            return Ok(());
        }

        let mut failures = Vec::new();
        if need_unlock && let Err(err) = self.set_remote_input_locked(false) {
            failures.push(format!("解除输入锁定失败：{err}"));
        }
        if need_wake && let Err(err) = self.set_privacy_mode(PrivacyScreenMode::Off) {
            failures.push(format!("关闭隐私黑屏失败：{err}"));
        }
        if has_saved_audio && let Err(err) = self.restore_host_audio_state() {
            failures.push(format!("恢复宿主机扬声器静音状态失败：{err}"));
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "restore_safe_defaults",
                reason: failures.join("；"),
            })
        }
    }

    /// 获取内部状态互斥锁。
    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, SystemControlState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::SystemControl {
            action: "state_lock",
            reason: "系统控制状态锁已中毒".to_owned(),
        })
    }
}

/// 键鼠输入锁定 RAII 守卫：离开作用域或发生 panic 展开时强制自动调用 `set_remote_input_locked(false)`。
pub struct InputLockGuard {
    adapter: SystemControlAdapter,
    armed: bool,
}

impl InputLockGuard {
    /// 主动解除输入锁定并返回底层结果；无论成功与否均避免重复释放。
    pub fn release(mut self) -> Result<(), InfraError> {
        self.armed = false;
        self.adapter.set_remote_input_locked(false)
    }
}

impl Drop for InputLockGuard {
    /// 守卫释放时自动解除键鼠锁定，防止异常退出锁死宿主机输入设备。
    fn drop(&mut self) {
        if self.armed {
            let _ = self.adapter.set_remote_input_locked(false);
        }
    }
}

/// 会话级系统控制 RAII 守卫：在会话结束、异常断开或 panic 时强制解除输入锁定与隐私黑屏。
pub struct SessionSystemControlGuard {
    adapter: SystemControlAdapter,
}

impl Drop for SessionSystemControlGuard {
    /// 离开作用域时强制尝试恢复安全交互默认值（幂等）。
    fn drop(&mut self) {
        let _ = self.adapter.restore_safe_defaults();
    }
}

impl HostPowerControlPort for SystemControlAdapter {
    /// 诚实上报 Windows 宿主机能力（实时检测提权态与可用虚拟屏驱动，杜绝假开关）。
    fn capabilities(&self) -> HostPlatformCapabilities {
        #[cfg(windows)]
        {
            let elevated = win_impl::is_current_process_elevated().unwrap_or(false);
            let has_vdd = win_impl::has_virtual_display_driver();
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
                supports_display_mode_switch: false,
                supports_display_scale_switch: false,
                supports_quick_launch: false,
                missing_permissions: Vec::new(),
            }
        }
    }

    /// 派发电源与安全动作，并将基础设施错误转换为应用层强类型 `AppError`。
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        SystemControlAdapter::execute_power_action(self, action).map_err(AppError::from)
    }

    /// 开关被控端隐私防窥黑屏（默认委托 `BlackoutCurtain` / `Off`）。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_screen(self, enabled).map_err(AppError::from)
    }

    /// 精细切换被控端防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff`）。
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        SystemControlAdapter::set_privacy_mode(self, mode).map_err(AppError::from)
    }

    /// 开关被控端物理键鼠锁定。
    fn set_input_locked(&self, locked: bool) -> Result<(), AppError> {
        SystemControlAdapter::set_remote_input_locked(self, locked).map_err(AppError::from)
    }

    /// 开关被控端物理扬声器静音（记录原态并在 `restore_host_audio_state` 或 `SessionSystemControlGuard` 释放时还原）。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        SystemControlAdapter::set_host_audio_muted(self, muted)
            .map(|_| ())
            .map_err(AppError::from)
    }

    /// 断开会话时精确恢复连接前的宿主机扬声器静音状态（若会前原本静音则保持静音，不盲目取消静音）。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        SystemControlAdapter::restore_host_audio_state(self).map_err(AppError::from)
    }

    /// 查询指定 Windows 活跃显示器支持的可选分辨率与刷新率档位列表。
    fn list_display_modes(&self, display_id: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        list_windows_display_modes(display_id).map_err(AppError::from)
    }

    /// 调整指定 Windows 活跃显示器的分辨率与刷新率，并在首次改动前记录原配置以备断开还原。
    fn set_display_mode(
        &self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), AppError> {
        set_windows_display_mode(display_id, width, height, refresh_hz).map_err(AppError::from)
    }

    /// 调整指定 Windows 活跃显示器的系统 DPI 缩放比例。
    fn set_display_scale(&self, display_id: u16, scale_percent: u16) -> Result<(), AppError> {
        set_windows_display_scale(display_id, scale_percent).map_err(AppError::from)
    }

    /// 恢复本次会话期间修改过的物理显示器分辨率与系统 DPI 缩放。
    fn restore_display_settings(&self) -> Result<(), AppError> {
        restore_windows_display_settings().map_err(AppError::from)
    }

    /// 枚举 Windows 宿主机常用已安装桌面应用列表（开始菜单快捷方式 + 系统内置应用）。
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        list_windows_installed_apps().map_err(AppError::from)
    }

    /// 在 Windows 宿主机当前交互桌面非阻塞启动指定快速启动应用。
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        launch_windows_remote_app(name, executable_path, args).map_err(AppError::from)
    }
}

/// Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 开机自启适配器。
#[derive(Clone, Debug)]
pub struct WindowsAutoStart {
    value_name: String,
    executable_path_override: Option<PathBuf>,
    args: Vec<String>,
}

impl Default for WindowsAutoStart {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsAutoStart {
    /// 构造默认 Windows 登录自启适配器（注册表值名 `NNDesk`，指向当前可执行文件）。
    pub fn new() -> Self {
        Self {
            value_name: WINDOWS_AUTOSTART_VALUE_NAME.to_owned(),
            executable_path_override: None,
            args: Vec::new(),
        }
    }

    /// 构造自定义值名与启动参数的 Windows 自启适配器（仅在需要自定义入口或隔离配置时使用）。
    pub fn with_config(
        value_name: impl Into<String>,
        executable_path: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            value_name: value_name.into(),
            executable_path_override: Some(executable_path.into()),
            args,
        }
    }

    /// 构造拟写入注册表的启动命令行。
    pub fn resolve_command_line(&self) -> Result<String, InfraError> {
        let exe = match &self.executable_path_override {
            Some(path) => path.clone(),
            None => std::env::current_exe()
                .map_err(|err| InfraError::storage_io("获取当前可执行文件路径", err))?,
        };
        build_windows_autostart_command(&exe, &self.args)
    }
}

impl AutoStartPort for WindowsAutoStart {
    /// 查询 `HKCU\...\Run` 下是否已登记本应用自启动条目。
    fn is_enabled(&self) -> Result<bool, AppError> {
        #[cfg(windows)]
        {
            win_impl::hkcu_run_is_enabled(&self.value_name).map_err(AppError::from)
        }
        #[cfg(not(windows))]
        {
            let _ = &self.value_name;
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason: "当前非 Windows 平台，不支持 HKCU Run 注册表开机自启".to_owned(),
            }))
        }
    }

    /// 开启时写入 `HKCU\...\Run` 字符串值；关闭时幂等删除该注册表值。
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        #[cfg(windows)]
        {
            if enabled {
                let command_line = self.resolve_command_line().map_err(AppError::from)?;
                win_impl::hkcu_run_set_enabled(&self.value_name, Some(&command_line))
                    .map_err(AppError::from)
            } else {
                win_impl::hkcu_run_set_enabled(&self.value_name, None).map_err(AppError::from)
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (enabled, &self.value_name);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason: "当前非 Windows 平台，不支持 HKCU Run 注册表开机自启".to_owned(),
            }))
        }
    }
}

/// Windows 防休眠底层状态机句柄：
/// 因 Win32 `SetThreadExecutionState` 是**线程局部（per-thread）**状态，这里在开启抑制时拉起专用轻量持锁线程，
/// 确保释放与 `Drop` 严格在同一线程调用 `SetThreadExecutionState(ES_CONTINUOUS)`，避免跨 Tokio 线程释放失效。
#[cfg(windows)]
struct ExecutionStateHolder {
    release_tx: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl ExecutionStateHolder {
    /// 启动专用持锁线程并立即应用 `ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED`。
    fn acquire() -> Result<Self, InfraError> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), InfraError>>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let thread = std::thread::Builder::new()
            .name("nndesk-win-sleep-inhibit".to_owned())
            .spawn(move || {
                let acquired = win_impl::set_thread_execution_state(true);
                let is_ok = acquired.is_ok();
                let _ = ready_tx.send(acquired);
                if !is_ok {
                    return;
                }
                let _ = release_rx.recv();
                let _ = win_impl::set_thread_execution_state(false);
            })
            .map_err(|err| InfraError::SystemControl {
                action: "windows_sleep_inhibit",
                reason: format!("启动 Windows 防休眠持锁线程失败：{err}"),
            })?;

        ready_rx.recv().map_err(|_| InfraError::SystemControl {
            action: "windows_sleep_inhibit",
            reason: "Windows 防休眠持锁线程初始化前异常退出".to_owned(),
        })??;

        Ok(Self {
            release_tx: Some(release_tx),
            thread: Some(thread),
        })
    }

    /// 唤醒同一持锁线程清除 `SetThreadExecutionState` 并等待线程退出。
    fn release(&mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 基于 Win32 `SetThreadExecutionState` 的 Windows 防息屏/防休眠抑制器。
#[derive(Default)]
pub struct WindowsSleepInhibitor {
    #[cfg(windows)]
    holder: Mutex<Option<ExecutionStateHolder>>,
    #[cfg(not(windows))]
    inhibited: Mutex<bool>,
}

impl WindowsSleepInhibitor {
    /// 构造默认 Windows 防休眠抑制器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl SleepInhibitPort for WindowsSleepInhibitor {
    /// 开启或关闭 Windows 防休眠/防息屏抑制（幂等且线程安全，允许在任意异步工作线程调用）。
    fn set_inhibited(&self, inhibited: bool, _reason: &str) -> Result<(), AppError> {
        #[cfg(windows)]
        {
            let mut guard = self.holder.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "windows_sleep_inhibit",
                    reason: "Windows 防休眠状态锁已中毒".to_owned(),
                })
            })?;
            if inhibited {
                if guard.is_some() {
                    return Ok(());
                }
                *guard = Some(ExecutionStateHolder::acquire().map_err(AppError::from)?);
            } else if let Some(mut holder) = guard.take() {
                holder.release();
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (&self.inhibited, inhibited);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_sleep_inhibit",
                reason: "当前非 Windows 平台，不支持 SetThreadExecutionState 防休眠".to_owned(),
            }))
        }
    }

    /// 返回当前是否正处于防休眠抑制状态。
    fn is_inhibited(&self) -> bool {
        #[cfg(windows)]
        {
            self.holder
                .lock()
                .map(|guard| guard.is_some())
                .unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            self.inhibited.lock().map(|guard| *guard).unwrap_or(false)
        }
    }
}

impl Drop for WindowsSleepInhibitor {
    /// 销毁时无条件清除持锁线程的 `SetThreadExecutionState` 标志，防止宿主机无法自动息屏。
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            if let Ok(mut guard) = self.holder.lock()
                && let Some(mut holder) = guard.take()
            {
                holder.release();
            }
        }
    }
}

/// Windows 平台权限探针适配器：检测当前交互式桌面权限与提权状态（UIPI/UAC 提示）。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsPermissionChecker;

impl WindowsPermissionChecker {
    /// 构造默认 Windows 权限探针。
    pub fn new() -> Self {
        Self
    }
}

impl PlatformPermissionPort for WindowsPermissionChecker {
    /// 非阻塞检测 Windows 当前权限状态。
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(windows)]
        {
            let elevated = win_impl::is_current_process_elevated().unwrap_or(false);
            evaluate_windows_permissions(elevated)
        }
        #[cfg(not(windows))]
        {
            PlatformPermissionState {
                screen_capture: PermissionStatus::Unsupported,
                input_injection: PermissionStatus::Unsupported,
                audio_capture: PermissionStatus::Unsupported,
                missing_permissions: Vec::new(),
                guidance: Some("当前非 Windows 平台，Windows 权限探针不适用".to_owned()),
            }
        }
    }

    /// Windows 常规远程协助无需系统隐私弹窗，返回实时检测快照。
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        Ok(self.check_permissions())
    }
}

/// 基于真实 Win32 API 的系统电源与安全控制后端；非 Windows 平台显式返回不支持错误。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsSystemControlBackend;

#[cfg(windows)]
impl SystemControlBackend for WindowsSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        win_impl::lock_workstation()
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        win_impl::sign_out_session()
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        win_impl::send_sas_ctrl_alt_del()
    }

    fn restart(&self) -> Result<(), InfraError> {
        win_impl::initiate_power_transition(true)
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        win_impl::initiate_power_transition(false)
    }

    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        win_impl::set_block_input(locked)
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.set_privacy_mode(mode)
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        set_windows_privacy_mode(mode)
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        win_impl::set_default_render_audio_muted(muted)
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

    fn set_host_audio_muted(&self, _muted: bool) -> Result<bool, InfraError> {
        Err(InfraError::Unsupported {
            feature: "host_audio_mute",
            reason: "当前非 Windows 平台暂不支持宿主机物理扬声器静音控制".to_owned(),
        })
    }
}

#[cfg(not(windows))]
fn unsupported_platform_error(action: &'static str) -> InfraError {
    InfraError::SystemControl {
        action,
        reason: "当前非 Windows 平台暂不支持该远端电源/安全系统控制操作".to_owned(),
    }
}

#[cfg(windows)]
mod win_impl {
    use std::{ffi::c_void, mem::size_of, ptr};

    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, ERROR_ACCESS_DENIED, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS,
                GetLastError, HANDLE, LUID, RPC_E_CHANGED_MODE,
            },
            Media::Audio::{
                ERole, Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator, MMDeviceEnumerator,
                eConsole, eMultimedia, eRender,
            },
            Security::{
                AdjustTokenPrivileges, GetTokenInformation, LookupPrivilegeValueW,
                SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES,
                TOKEN_QUERY, TokenElevation,
            },
            System::{
                Com::{
                    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                    CoTaskMemFree, CoUninitialize,
                },
                Threading::{GetCurrentProcess, OpenProcessToken},
            },
        },
        core::{PCWSTR, PWSTR},
    };

    use super::WINDOWS_RUN_SUBKEY;
    use crate::error::InfraError;

    const EWX_LOGOFF: u32 = 0x0000_0000;
    const SHTDN_REASON_MAJOR_OTHER: u32 = 0x0000_0000;
    const SHTDN_REASON_FLAG_PLANNED: u32 = 0x8000_0000;

    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001_u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_FILE_NOT_FOUND_CODE: u32 = 2;

    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    const ES_CONTINUOUS: u32 = 0x8000_0000;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn LockWorkStation() -> i32;
        fn ExitWindowsEx(u_flags: u32, dw_reason: u32) -> i32;
        fn BlockInput(f_block_it: i32) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn InitiateSystemShutdownExW(
            machine_name: *const u16,
            message: *const u16,
            timeout: u32,
            force_apps_closed: i32,
            reboot_after_shutdown: i32,
            reason: u32,
        ) -> i32;
        fn RegOpenKeyExW(
            h_key: Hkey,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut Hkey,
        ) -> i32;
        fn RegQueryValueExW(
            h_key: Hkey,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            h_key: Hkey,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(h_key: Hkey, lp_value_name: *const u16) -> i32;
        fn RegCloseKey(h_key: Hkey) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
        fn SetLastError(dw_err_code: u32);
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    /// 注册表键句柄 RAII 包装，确保 `RegOpenKeyExW` 打开的句柄必然关闭。
    struct OwnedHkey(Hkey);

    impl Drop for OwnedHkey {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: `self.0` 由 `RegOpenKeyExW` 成功返回且仅关闭一次。
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    /// 进程句柄 RAII 包装，确保 `OpenProcessToken` 获取的令牌必然关闭。
    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` 由 `OpenProcessToken` 成功返回且仅在此处释放一次。
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// 动态库句柄 RAII 包装，确保 `LoadLibraryW` 加载的 `sas.dll` 必然卸载。
    struct OwnedLibrary(*mut c_void);

    impl Drop for OwnedLibrary {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由 `LoadLibraryW` 成功返回且仅在此处释放一次。
                let _ = unsafe { FreeLibrary(self.0) };
            }
        }
    }

    /// 调用 Win32 `LockWorkStation()` 锁定当前交互式桌面。
    pub(super) fn lock_workstation() -> Result<(), InfraError> {
        // SAFETY: `LockWorkStation` 无入参，调用后立即检查布尔返回值与 OS 错误码。
        unsafe { SetLastError(0) };
        let ok = unsafe { LockWorkStation() };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError().0 };
        Err(InfraError::SystemControl {
            action: "lock_screen",
            reason: format!(
                "Win32 LockWorkStation 执行失败（OS 错误码 {code}；Session 0 非交互会话无法直接锁屏）"
            ),
        })
    }

    /// 调用 Win32 `ExitWindowsEx(EWX_LOGOFF)` 注销当前交互式用户会话。
    pub(super) fn sign_out_session() -> Result<(), InfraError> {
        unsafe { SetLastError(0) };
        // SAFETY: 注销当前会话参数为标准常量组合。
        let ok = unsafe {
            ExitWindowsEx(
                EWX_LOGOFF,
                SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError().0 };
        Err(InfraError::SystemControl {
            action: "sign_out",
            reason: format!("Win32 ExitWindowsEx(EWX_LOGOFF) 执行失败（OS 错误码 {code}）"),
        })
    }

    /// 校验提权上下文后动态加载 `sas.dll` 并调用 `SendSAS(FALSE)` 触发安全注意序列。
    pub(super) fn send_sas_ctrl_alt_del() -> Result<(), InfraError> {
        if !is_current_process_elevated()? {
            return Err(InfraError::PermissionDenied {
                action: "send_ctrl_alt_del",
                reason: "发送 Ctrl+Alt+Del（SendSAS）需要以 Windows 系统服务（LocalSystem）或管理员提权上下文运行；请安装并启动 NNDesk 系统服务后重试".to_owned(),
            });
        }

        let dll_wide = to_wide_null("sas.dll");
        unsafe { SetLastError(0) };
        // SAFETY: `dll_wide` 为以 NUL 结尾的 UTF-16 字符串。
        let module = unsafe { LoadLibraryW(dll_wide.as_ptr()) };
        if module.is_null() {
            let code = unsafe { GetLastError().0 };
            return Err(InfraError::SystemControl {
                action: "send_ctrl_alt_del",
                reason: format!("动态加载 sas.dll 失败（OS 错误码 {code}）"),
            });
        }
        let _lib_guard = OwnedLibrary(module);

        let proc_name = b"SendSAS\0";
        unsafe { SetLastError(0) };
        // SAFETY: `module` 有效且 `proc_name` 以 NUL 结尾。
        let symbol = unsafe { GetProcAddress(module, proc_name.as_ptr()) };
        if symbol.is_null() {
            let code = unsafe { GetLastError().0 };
            return Err(InfraError::SystemControl {
                action: "send_ctrl_alt_del",
                reason: format!("未在 sas.dll 中找到 SendSAS 导出函数（OS 错误码 {code}）"),
            });
        }

        // SAFETY: `sas.dll` 导出的 `SendSAS` 签名为 `VOID WINAPI SendSAS(BOOL AsUser)`，且已确认指针非空。
        let send_sas: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(symbol) };
        unsafe { send_sas(0) };
        Ok(())
    }

    /// 先申请 `SeShutdownPrivilege` 再调用 `InitiateSystemShutdownExW` 执行重启或关机（兼容 Session 0 与交互会话）。
    pub(super) fn initiate_power_transition(reboot: bool) -> Result<(), InfraError> {
        let action = if reboot { "restart" } else { "shutdown" };
        enable_shutdown_privilege(action)?;

        unsafe { SetLastError(0) };
        // SAFETY: 传入空指针表示本机、无倒计时弹窗，使用标准规划关机原因码。
        let ok = unsafe {
            InitiateSystemShutdownExW(
                ptr::null(),
                ptr::null(),
                0,
                1,
                i32::from(reboot),
                SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError().0 };
        if code == ERROR_ACCESS_DENIED.0 {
            return Err(InfraError::PermissionDenied {
                action,
                reason: "当前账户缺少关机/重启系统权限（ERROR_ACCESS_DENIED），请使用系统服务或管理员权限运行".to_owned(),
            });
        }
        Err(InfraError::SystemControl {
            action,
            reason: format!("Win32 InitiateSystemShutdownExW 执行失败（OS 错误码 {code}）"),
        })
    }

    /// 调用 Win32 `BlockInput` 锁定或解锁宿主机物理键鼠，权限不足时返回清晰中文错误。
    pub(super) fn set_block_input(locked: bool) -> Result<(), InfraError> {
        unsafe { SetLastError(0) };
        // SAFETY: `BlockInput` 仅接收布尔整型参数。
        let ok = unsafe { BlockInput(i32::from(locked)) };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError().0 };
        // 解锁时若此前本就未锁定，Windows 返回 FALSE 且错误码为 ERROR_SUCCESS，此时按幂等成功处理。
        if !locked && code == ERROR_SUCCESS.0 {
            return Ok(());
        }
        if code == ERROR_ACCESS_DENIED.0 {
            return Err(InfraError::PermissionDenied {
                action: "lock_remote_input",
                reason: "锁定/解锁远端物理键鼠（BlockInput）需要管理员提权或系统服务权限（ERROR_ACCESS_DENIED）".to_owned(),
            });
        }
        Err(InfraError::SystemControl {
            action: "lock_remote_input",
            reason: format!("Win32 BlockInput({locked}) 执行失败（OS 错误码 {code}）"),
        })
    }

    /// 查询当前进程令牌是否已提权（管理员或 LocalSystem 均为 elevated）。
    pub(super) fn is_current_process_elevated() -> Result<bool, InfraError> {
        let mut token = HANDLE::default();
        // SAFETY: `GetCurrentProcess()` 返回伪句柄，`token` 由 `OwnedHandle` 托管关闭。
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(
            |err| InfraError::SystemControl {
                action: "send_ctrl_alt_del",
                reason: format!("打开当前进程令牌以检查提权状态失败：{err}"),
            },
        )?;
        let _token_guard = OwnedHandle(token);

        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        // SAFETY: 缓冲区大小与 `TOKEN_ELEVATION` 完全匹配。
        unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
        }
        .map_err(|err| InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!("查询进程提权状态失败：{err}"),
        })?;

        Ok(elevation.TokenIsElevated != 0)
    }

    /// 为当前进程令牌启用 `SeShutdownPrivilege`，并严格检查 `ERROR_NOT_ALL_ASSIGNED` 防止假成功。
    fn enable_shutdown_privilege(action: &'static str) -> Result<(), InfraError> {
        let mut token = HANDLE::default();
        // SAFETY: 打开当前进程令牌申请调整特权。
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        }
        .map_err(|err| InfraError::PermissionDenied {
            action,
            reason: format!("打开进程令牌启用关机特权失败：{err}"),
        })?;
        let _token_guard = OwnedHandle(token);

        let priv_name = to_wide_null("SeShutdownPrivilege");
        let mut luid = LUID::default();
        // SAFETY: `priv_name` 以 NUL 结尾，`luid` 可写。
        unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(priv_name.as_ptr()), &mut luid) }
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("查询 SeShutdownPrivilege LUID 失败：{err}"),
            })?;

        let mut tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            ..Default::default()
        };
        tp.Privileges[0].Luid = luid;
        tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;

        unsafe { SetLastError(0) };
        // SAFETY: `tp` 包含单个有效特权项，调整结果需结合 `GetLastError()` 核验 `ERROR_NOT_ALL_ASSIGNED`。
        unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) }.map_err(
            |err| InfraError::PermissionDenied {
                action,
                reason: format!("启用 SeShutdownPrivilege 特权失败：{err}"),
            },
        )?;

        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_NOT_ALL_ASSIGNED {
            return Err(InfraError::PermissionDenied {
                action,
                reason: "当前进程令牌未分配 SeShutdownPrivilege，无法执行重启或关机；请以管理员或系统服务运行".to_owned(),
            });
        }
        Ok(())
    }

    /// 线程局部 MTA COM 初始化守卫：仅当本次调用成功初始化 COM 时在离开作用域后配对释放，
    /// 若调用线程已处于 STA（`RPC_E_CHANGED_MODE`）则复用既有套间且绝不误调用 `CoUninitialize`。
    struct ComInitGuard {
        should_uninit: bool,
    }

    impl ComInitGuard {
        fn init_mta() -> Result<Self, InfraError> {
            // SAFETY: 按线程初始化 MTA COM 套间，仅在 `hr.is_ok()` 时登记配对释放。
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_ok() {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!("初始化线程 COM（COINIT_MULTITHREADED）失败：HRESULT={hr:?}"),
                })
            }
        }
    }

    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: 仅在与成功的 `CoInitializeEx` 配对释放时调用，所有 COM 接口已先于本守卫释放。
                unsafe { CoUninitialize() };
            }
        }
    }

    /// COM 任务内存指针 RAII 包装，确保 `IMMDevice::GetId()` 返回的宽字符串内存必定释放。
    struct OwnedCoTaskMem(PWSTR);

    impl Drop for OwnedCoTaskMem {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由 COM `CoTaskMemAlloc` 分配且仅在此释放一次。
                unsafe { CoTaskMemFree(Some(self.0.0.cast::<c_void>())) };
            }
        }
    }

    /// 对指定 WASAPI 音频角色（`eConsole` / `eMultimedia`）读取设备 ID、原静音态并应用目标静音。
    fn mute_render_role(
        enumerator: &IMMDeviceEnumerator,
        role: ERole,
        muted: bool,
        skip_device_id: Option<&str>,
    ) -> Result<Option<(String, bool)>, InfraError> {
        // SAFETY: 查询指定角色的默认音频渲染（扬声器）端点。
        let device =
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) }.map_err(|err| {
                InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!(
                        "获取默认音频播放设备失败（宿主机可能未连接音频输出设备）：{err}"
                    ),
                }
            })?;
        // SAFETY: `GetId()` 返回 COM 任务内存分配的宽字符串，交由 `OwnedCoTaskMem` 释放。
        let id_ptr = unsafe { device.GetId() }.map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("读取默认音频输出设备 ID 失败：{err}"),
        })?;
        let id_guard = OwnedCoTaskMem(id_ptr);
        let device_id = unsafe { id_guard.0.to_string() }.unwrap_or_default();
        if skip_device_id.is_some_and(|existing| !device_id.is_empty() && existing == device_id) {
            return Ok(None);
        }

        // SAFETY: 激活默认输出设备的 `IAudioEndpointVolume` 接口。
        let volume: IAudioEndpointVolume =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| {
                InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!("激活 IAudioEndpointVolume 端点音量控制失败：{err}"),
                }
            })?;
        // SAFETY: 读取变更前的原始物理静音态，供上层适配器记住以便断开自动还原。
        let previous = unsafe { volume.GetMute() }
            .map_err(|err| InfraError::SystemControl {
                action: "host_audio_mute",
                reason: format!("读取宿主机当前扬声器静音状态失败：{err}"),
            })?
            .as_bool();
        // SAFETY: 仅修改静音开关，不改动宿主机音量滑块大小。
        unsafe { volume.SetMute(muted, ptr::null()) }.map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("设置宿主机扬声器静音（muted={muted}）失败：{err}"),
        })?;
        Ok(Some((device_id, previous)))
    }

    /// 通过 WASAPI `IMMDeviceEnumerator` 同时检查 `eConsole` 与 `eMultimedia` 默认渲染端点，
    /// 按设备 ID 去重后应用静音开关，返回变更前的原始静音状态（两角色均失败才报错）。
    pub(super) fn set_default_render_audio_muted(muted: bool) -> Result<bool, InfraError> {
        let _com_guard = ComInitGuard::init_mta()?;
        // 将所有 COM 对象限定在内层作用域，确保其 Release 严格早于 `_com_guard` 的 `CoUninitialize()`。
        {
            // SAFETY: COM 已在本线程就绪，`MMDeviceEnumerator` 为 Windows 标准系统 CLSID。
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(
                    |err| InfraError::SystemControl {
                        action: "host_audio_mute",
                        reason: format!("创建 WASAPI IMMDeviceEnumerator 失败：{err}"),
                    },
                )?;

            let console_res = mute_render_role(&enumerator, eConsole, muted, None);
            let (console_id, console_prev) = match console_res {
                Ok(Some((id, prev))) => (Some(id), Some(prev)),
                Ok(None) => (None, None),
                Err(console_err) => {
                    // 若控制台角色端点不可用，回退检查 `eMultimedia` 端点。
                    return match mute_render_role(&enumerator, eMultimedia, muted, None) {
                        Ok(Some((_, prev))) => Ok(prev),
                        Ok(None) => Err(console_err),
                        Err(_) => Err(console_err),
                    };
                }
            };

            // 若 `eMultimedia` 指向与 `eConsole` 不同的物理设备，也同步切换其静音开关，避免媒体声音漏出。
            let multimedia_res =
                mute_render_role(&enumerator, eMultimedia, muted, console_id.as_deref());
            if let Err(err) = multimedia_res {
                tracing::debug!(
                    detail = %err,
                    "同步切换 eMultimedia 音频端点静音未生效（eConsole 已成功应用）"
                );
            }

            Ok(console_prev.unwrap_or(false))
        }
    }

    /// 只读探测当前 Windows 宿主机是否至少存在一个真正可用（已插屏或上报有效模式）的虚拟显示器驱动。
    pub(super) fn has_virtual_display_driver() -> bool {
        crate::platform::virtual_display_win::has_usable_windows_virtual_display()
    }

    /// 检查 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下是否存在指定的开机自启值。
    pub(super) fn hkcu_run_is_enabled(value_name: &str) -> Result<bool, InfraError> {
        let subkey_w = to_wide_null(WINDOWS_RUN_SUBKEY);
        let value_w = to_wide_null(value_name);
        let mut hkey: Hkey = 0;
        // SAFETY: `subkey_w` 以 NUL 结尾，`hkey` 立即交由 `OwnedHkey` 释放。
        let open_rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if open_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
            return Ok(false);
        }
        if open_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!("打开 HKCU\\{WINDOWS_RUN_SUBKEY} 失败（Win32 错误码 {open_rc}）"),
            });
        }
        let _key_guard = OwnedHkey(hkey);

        let mut value_type: u32 = 0;
        let mut data_len: u32 = 0;
        // SAFETY: 传入空数据指针仅查询值是否存在及长度。
        let query_rc = unsafe {
            RegQueryValueExW(
                hkey,
                value_w.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                ptr::null_mut(),
                &mut data_len,
            )
        };
        if query_rc == 0 {
            Ok(data_len > 0)
        } else if query_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
            Ok(false)
        } else {
            Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!(
                    "查询开机自启注册表值 {value_name} 失败（Win32 错误码 {query_rc}）"
                ),
            })
        }
    }

    /// 在 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 写入或幂等删除开机自启条目。
    pub(super) fn hkcu_run_set_enabled(
        value_name: &str,
        command_line: Option<&str>,
    ) -> Result<(), InfraError> {
        let subkey_w = to_wide_null(WINDOWS_RUN_SUBKEY);
        let value_w = to_wide_null(value_name);
        let mut hkey: Hkey = 0;
        // SAFETY: 打开当前用户 `Run` 子键以写入或删除单个字符串值。
        let open_rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if open_rc == ERROR_FILE_NOT_FOUND_CODE as i32 && command_line.is_none() {
            return Ok(());
        }
        if open_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!("打开 HKCU\\{WINDOWS_RUN_SUBKEY} 失败（Win32 错误码 {open_rc}）"),
            });
        }
        let _key_guard = OwnedHkey(hkey);

        if let Some(cmd) = command_line {
            let cmd_w = to_wide_null(cmd);
            let byte_len = u32::try_from(cmd_w.len() * size_of::<u16>()).map_err(|_| {
                InfraError::invalid_input("command_line", "开机自启命令行长度超出 Win32 u32 上限")
            })?;
            // SAFETY: `cmd_w` 为以 NUL 结尾的 UTF-16 缓冲区，`byte_len` 为其准确字节数。
            let set_rc = unsafe {
                RegSetValueExW(
                    hkey,
                    value_w.as_ptr(),
                    0,
                    REG_SZ,
                    cmd_w.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if set_rc != 0 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!(
                        "写入开机自启注册表值 {value_name} 失败（Win32 错误码 {set_rc}）"
                    ),
                });
            }
        } else {
            // SAFETY: 删除目标注册表值，不存在时按幂等成功处理。
            let del_rc = unsafe { RegDeleteValueW(hkey, value_w.as_ptr()) };
            if del_rc != 0 && del_rc != ERROR_FILE_NOT_FOUND_CODE as i32 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!(
                        "删除开机自启注册表值 {value_name} 失败（Win32 错误码 {del_rc}）"
                    ),
                });
            }
        }
        Ok(())
    }

    /// 在当前线程调用 Win32 `SetThreadExecutionState` 开启或解除系统/显示器防休眠状态。
    pub(super) fn set_thread_execution_state(inhibit: bool) -> Result<(), InfraError> {
        let flags = if inhibit {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: `SetThreadExecutionState` 仅修改调用线程的电源执行标志，返回 0 表示失败。
        let previous = unsafe { SetThreadExecutionState(flags) };
        if previous == 0 {
            return Err(InfraError::SystemControl {
                action: "windows_sleep_inhibit",
                reason: format!("Win32 SetThreadExecutionState(0x{flags:08X}) 执行失败"),
            });
        }
        Ok(())
    }

    /// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符切片。
    fn to_wide_null(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }
}
