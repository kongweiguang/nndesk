//! Windows 登录自启动（`HKCU\...\Run`）、线程安全防休眠抑制器与系统权限探针模块。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use nndesk_application::{
    AppError,
    ports::system::{
        AutoStartPort, PermissionStatus, PlatformPermissionPort, PlatformPermissionState,
        SleepInhibitPort,
    },
};

use crate::{error::InfraError, platform::win_session::quote_windows_command_arg};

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
    fn is_enabled(&self) -> Result<bool, AppError> {
        #[cfg(windows)]
        {
            win_reg::hkcu_run_is_enabled(&self.value_name).map_err(AppError::from)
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

#[cfg(windows)]
mod win_reg {
    use std::{mem::size_of, ptr};

    use super::WINDOWS_RUN_SUBKEY;
    use crate::{error::InfraError, platform::win_power_win32::to_wide_null};

    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001_u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_FILE_NOT_FOUND_CODE: u32 = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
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

    struct OwnedHkey(Hkey);
    impl Drop for OwnedHkey {
        fn drop(&mut self) {
            if self.0 != 0 {
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    /// 检查 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下是否存在指定的开机自启值。
    pub(super) fn hkcu_run_is_enabled(value_name: &str) -> Result<bool, InfraError> {
        let subkey_w = to_wide_null(WINDOWS_RUN_SUBKEY);
        let value_w = to_wide_null(value_name);
        let mut hkey: Hkey = 0;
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
                reason: format!("打开 HKCU\\{WINDOWS_RUN_SUBKEY} 失败（错误码 {open_rc}）"),
            });
        }
        let _key_guard = OwnedHkey(hkey);
        let mut value_type = 0u32;
        let mut data_len = 0u32;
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
                reason: format!("查询注册表值 {value_name} 失败（错误码 {query_rc}）"),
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
                reason: format!("打开 HKCU\\{WINDOWS_RUN_SUBKEY} 失败（错误码 {open_rc}）"),
            });
        }
        let _key_guard = OwnedHkey(hkey);
        if let Some(cmd) = command_line {
            let cmd_w = to_wide_null(cmd);
            let byte_len = u32::try_from(cmd_w.len() * size_of::<u16>()).map_err(|_| {
                InfraError::invalid_input("command_line", "开机自启命令行长度超出上限")
            })?;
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
                    reason: format!("写入注册表值 {value_name} 失败（错误码 {set_rc}）"),
                });
            }
        } else {
            let del_rc = unsafe { RegDeleteValueW(hkey, value_w.as_ptr()) };
            if del_rc != 0 && del_rc != ERROR_FILE_NOT_FOUND_CODE as i32 {
                return Err(InfraError::SystemControl {
                    action: "windows_autostart",
                    reason: format!("删除注册表值 {value_name} 失败（错误码 {del_rc}）"),
                });
            }
        }
        Ok(())
    }
}
