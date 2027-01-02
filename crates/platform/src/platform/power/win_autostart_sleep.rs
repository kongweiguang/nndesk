//! Windows 登录自启动（`HKCU\...\Run`）、线程安全防休眠抑制器与系统权限探针模块。
//!
//! @author kongweiguang

mod command;
#[cfg(windows)]
mod win_reg;

use std::{path::PathBuf, sync::Mutex};

use nndesk_session_core::{
    AppError,
    ports::system::{
        AutoStartMode, AutoStartPort, PermissionStatus, PlatformPermissionPort,
        PlatformPermissionState, SleepInhibitPort,
    },
};

#[cfg(windows)]
use self::command::windows_autostart_needs_reconcile_with_args;
pub use self::command::{
    build_windows_autostart_command, classify_windows_autostart_command,
    parse_windows_autostart_parts, parse_windows_command_line, windows_autostart_command_for_mode,
    windows_autostart_needs_reconcile,
};
use crate::{error::InfraError, platform::normalize_autostart_args_for_mode};

/// Windows 当前用户登录自启动注册表子键（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。
pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Windows 登录自启动注册表值名称。
pub const WINDOWS_AUTOSTART_VALUE_NAME: &str = "NNDesk";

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

    /// 构造自定义值名与启动参数的 Windows 自启适配器。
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

    /// 解析当前适配器使用的可执行文件路径。
    fn resolve_executable_path(&self) -> Result<PathBuf, InfraError> {
        match &self.executable_path_override {
            Some(path) => Ok(path.clone()),
            None => std::env::current_exe()
                .map_err(|err| InfraError::storage_io("获取当前可执行文件路径", err)),
        }
    }

    /// 构造拟写入注册表的启动命令行。
    pub fn resolve_command_line(&self) -> Result<String, InfraError> {
        let exe = self.resolve_executable_path()?;
        build_windows_autostart_command(&exe, &self.args)
    }

    /// 构造指定自启模式对应的注册表启动命令行（保留自定义额外参数并规范化静默标志）。
    pub fn resolve_command_line_for_mode(
        &self,
        mode: AutoStartMode,
    ) -> Result<Option<String>, InfraError> {
        if !mode.is_enabled() {
            return Ok(None);
        }
        let exe = self.resolve_executable_path()?;
        let args = normalize_autostart_args_for_mode(&self.args, mode);
        build_windows_autostart_command(&exe, &args).map(Some)
    }
}

impl AutoStartPort for WindowsAutoStart {
    fn is_enabled(&self) -> Result<bool, AppError> {
        Ok(self.current_mode()?.is_enabled())
    }

    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        #[cfg(windows)]
        {
            if enabled {
                let command_line = self.resolve_command_line().map_err(AppError::from)?;
                win_reg::hkcu_run_set_enabled(&self.value_name, Some(&command_line))
                    .map_err(AppError::from)
            } else {
                win_reg::hkcu_run_set_enabled(&self.value_name, None).map_err(AppError::from)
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

    fn current_mode(&self) -> Result<AutoStartMode, AppError> {
        #[cfg(windows)]
        {
            let Some(raw) =
                win_reg::hkcu_run_read_raw_value(&self.value_name).map_err(AppError::from)?
            else {
                return Ok(AutoStartMode::Disabled);
            };
            if !win_reg::is_valid_autostart_command_line(&raw) {
                return Ok(AutoStartMode::Disabled);
            }
            Ok(classify_windows_autostart_command(&raw))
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

    fn set_mode(&self, mode: AutoStartMode) -> Result<(), AppError> {
        #[cfg(windows)]
        {
            let command_line = self
                .resolve_command_line_for_mode(mode)
                .map_err(AppError::from)?;
            win_reg::hkcu_run_set_enabled(&self.value_name, command_line.as_deref())
                .map_err(AppError::from)
        }
        #[cfg(not(windows))]
        {
            let _ = (mode, &self.value_name);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason: "当前非 Windows 平台，不支持 HKCU Run 注册表开机自启".to_owned(),
            }))
        }
    }

    fn needs_reconcile(&self, desired: AutoStartMode) -> Result<bool, AppError> {
        #[cfg(windows)]
        {
            let raw = win_reg::hkcu_run_read_raw_value(&self.value_name).map_err(AppError::from)?;
            let expected_exe = self.resolve_executable_path().map_err(AppError::from)?;
            Ok(windows_autostart_needs_reconcile_with_args(
                raw.as_deref(),
                &expected_exe,
                &self.args,
                desired,
            ))
        }
        #[cfg(not(windows))]
        {
            let _ = (desired, &self.value_name);
            Err(AppError::from(InfraError::Unsupported {
                feature: "windows_autostart",
                reason: "当前非 Windows 平台，不支持 HKCU Run 注册表开机自启".to_owned(),
            }))
        }
    }
}

/// 专用持锁线程维护 `SetThreadExecutionState`（因其为 per-thread 状态，必须在同一线程释放）。
#[cfg(windows)]
struct ExecutionStateHolder {
    release_tx: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl ExecutionStateHolder {
    fn acquire() -> Result<Self, InfraError> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), InfraError>>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let thread = std::thread::Builder::new()
            .name("nndesk-win-sleep-inhibit".to_owned())
            .spawn(move || {
                let acquired = crate::platform::win_power_win32::set_thread_execution_state(true);
                let is_ok = acquired.is_ok();
                let _ = ready_tx.send(acquired);
                if !is_ok {
                    return;
                }
                let _ = release_rx.recv();
                let _ = crate::platform::win_power_win32::set_thread_execution_state(false);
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

/// Windows 平台权限探针适配器。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsPermissionChecker;

impl WindowsPermissionChecker {
    /// 构造默认 Windows 权限探针。
    pub fn new() -> Self {
        Self
    }
}

impl PlatformPermissionPort for WindowsPermissionChecker {
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(windows)]
        {
            let elevated =
                crate::platform::win_power_win32::is_current_process_elevated().unwrap_or(false);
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

    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        Ok(self.check_permissions())
    }
}
