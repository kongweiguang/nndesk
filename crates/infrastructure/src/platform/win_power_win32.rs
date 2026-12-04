//! Windows 电源动作、提权特权、防休眠与默认扬声器静音底层 Win32 FFI 实现。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{ffi::c_void, mem::size_of, ptr};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, GetLastError,
            HANDLE, LUID, RPC_E_CHANGED_MODE,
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
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{PCWSTR, PWSTR},
};

use crate::error::InfraError;

const EWX_LOGOFF: u32 = 0x0000_0000;
const SHTDN_REASON_MAJOR_OTHER: u32 = 0x0000_0000;
const SHTDN_REASON_FLAG_PLANNED: u32 = 0x8000_0000;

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
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    fn SetLastError(dw_err_code: u32);
    fn SetThreadExecutionState(es_flags: u32) -> u32;
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct OwnedLibrary(*mut c_void);
impl Drop for OwnedLibrary {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }
}

/// 调用 Win32 `LockWorkStation()` 锁定当前交互式桌面。
pub(crate) fn lock_workstation() -> Result<(), InfraError> {
    // SAFETY: 无参 Win32 调用，立即检查返回值与 OS 错误码。
    unsafe { SetLastError(0) };
    if unsafe { LockWorkStation() } != 0 {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    Err(InfraError::SystemControl {
        action: "lock_screen",
        reason: format!("Win32 LockWorkStation 执行失败（OS 错误码 {code}）"),
    })
}

/// 调用 Win32 `ExitWindowsEx(EWX_LOGOFF)` 注销当前交互式用户会话。
pub(crate) fn sign_out_session() -> Result<(), InfraError> {
    unsafe { SetLastError(0) };
    if unsafe {
        ExitWindowsEx(
            EWX_LOGOFF,
            SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
        )
    } != 0
    {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    Err(InfraError::SystemControl {
        action: "sign_out",
        reason: format!("Win32 ExitWindowsEx(EWX_LOGOFF) 执行失败（OS 错误码 {code}）"),
    })
}

/// 校验提权上下文后动态加载 `sas.dll` 并调用 `SendSAS(FALSE)`。
pub(crate) fn send_sas_ctrl_alt_del() -> Result<(), InfraError> {
    if !is_current_process_elevated()? {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: "发送 Ctrl+Alt+Del（SendSAS）需要以系统服务或管理员权限运行".to_owned(),
        });
    }
    let dll_wide = to_wide_null("sas.dll");
    unsafe { SetLastError(0) };
    let module = unsafe { LoadLibraryW(dll_wide.as_ptr()) };
    if module.is_null() {
        let code = unsafe { GetLastError().0 };
        return Err(InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!("动态加载 sas.dll 失败（OS 错误码 {code}）"),
        });
    }
    let _lib_guard = OwnedLibrary(module);
    let symbol = unsafe { GetProcAddress(module, c"SendSAS".as_ptr().cast::<u8>()) };
    if symbol.is_null() {
        let code = unsafe { GetLastError().0 };
        return Err(InfraError::SystemControl {
            action: "send_ctrl_alt_del",
            reason: format!("未在 sas.dll 中找到 SendSAS 导出函数（OS 错误码 {code}）"),
        });
    }
    // SAFETY: `SendSAS` 签名为 `VOID WINAPI SendSAS(BOOL AsUser)`。
    let send_sas: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(symbol) };
    unsafe { send_sas(0) };
    Ok(())
}

/// 启用 `SeShutdownPrivilege` 后执行重启或关机。
pub(crate) fn initiate_power_transition(reboot: bool) -> Result<(), InfraError> {
    let action = if reboot { "restart" } else { "shutdown" };
    enable_shutdown_privilege(action)?;
    unsafe { SetLastError(0) };
    if unsafe {
        InitiateSystemShutdownExW(
            ptr::null(),
            ptr::null(),
            0,
            1,
            i32::from(reboot),
            SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
        )
    } != 0
    {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    if code == ERROR_ACCESS_DENIED.0 {
        return Err(InfraError::PermissionDenied {
            action,
            reason: "当前账户缺少关机/重启权限（ERROR_ACCESS_DENIED）".to_owned(),
        });
    }
    Err(InfraError::SystemControl {
        action,
        reason: format!("Win32 InitiateSystemShutdownExW 执行失败（OS 错误码 {code}）"),
    })
}

/// 调用 Win32 `BlockInput` 锁定或解锁宿主机物理键鼠。
pub(crate) fn set_block_input(locked: bool) -> Result<(), InfraError> {
    unsafe { SetLastError(0) };
    if unsafe { BlockInput(i32::from(locked)) } != 0 {
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    if !locked && code == ERROR_SUCCESS.0 {
        return Ok(());
    }
    if code == ERROR_ACCESS_DENIED.0 {
        return Err(InfraError::PermissionDenied {
            action: "lock_remote_input",
            reason: "锁定/解锁远端物理键鼠（BlockInput）需要管理员或系统服务权限".to_owned(),
        });
    }
    Err(InfraError::SystemControl {
        action: "lock_remote_input",
        reason: format!("Win32 BlockInput({locked}) 执行失败（OS 错误码 {code}）"),
    })
}

/// 查询当前进程令牌是否已提权。
pub(crate) fn is_current_process_elevated() -> Result<bool, InfraError> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(|err| {
        InfraError::SystemControl {
            action: "token_elevation",
            reason: format!("打开进程令牌失败：{err}"),
        }
    })?;
    let _token_guard = OwnedHandle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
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
        action: "token_elevation",
        reason: format!("查询进程提权状态失败：{err}"),
    })?;
    Ok(elevation.TokenIsElevated != 0)
}

fn enable_shutdown_privilege(action: &'static str) -> Result<(), InfraError> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .map_err(|err| InfraError::PermissionDenied {
        action,
        reason: format!("打开进程令牌失败：{err}"),
    })?;
    let _token_guard = OwnedHandle(token);
    let priv_name = to_wide_null("SeShutdownPrivilege");
    let mut luid = LUID::default();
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
    unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) }.map_err(|err| {
        InfraError::PermissionDenied {
            action,
            reason: format!("启用 SeShutdownPrivilege 失败：{err}"),
        }
    })?;
    if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
        return Err(InfraError::PermissionDenied {
            action,
            reason: "当前令牌未分配 SeShutdownPrivilege，请以管理员或系统服务运行".to_owned(),
        });
    }
    Ok(())
}

struct ComInitGuard {
    should_uninit: bool,
}
impl ComInitGuard {
    fn init_mta() -> Result<Self, InfraError> {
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
                reason: format!("初始化 COM 失败：{hr:?}"),
            })
        }
    }
}
impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct OwnedCoTaskMem(PWSTR);
impl Drop for OwnedCoTaskMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.0.cast::<c_void>())) };
        }
    }
}

fn mute_render_role(
    enumerator: &IMMDeviceEnumerator,
    role: ERole,
    muted: bool,
    skip_device_id: Option<&str>,
) -> Result<Option<(String, bool)>, InfraError> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) }.map_err(|err| {
        InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("获取默认音频输出设备失败：{err}"),
        }
    })?;
    let id_ptr = unsafe { device.GetId() }.map_err(|err| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("读取默认音频输出设备 ID 失败：{err}"),
    })?;
    let id_guard = OwnedCoTaskMem(id_ptr);
    let device_id = unsafe { id_guard.0.to_string() }.unwrap_or_default();
    if skip_device_id.is_some_and(|existing| !device_id.is_empty() && existing == device_id) {
        return Ok(None);
    }
    let volume: IAudioEndpointVolume =
        unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("激活 IAudioEndpointVolume 失败：{err}"),
        })?;
    let previous = unsafe { volume.GetMute() }
        .map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("读取扬声器静音状态失败：{err}"),
        })?
        .as_bool();
    unsafe { volume.SetMute(muted, ptr::null()) }.map_err(|err| InfraError::SystemControl {
        action: "host_audio_mute",
        reason: format!("设置扬声器静音失败：{err}"),
    })?;
    Ok(Some((device_id, previous)))
}

/// 同时检查并设置 `eConsole` 与 `eMultimedia` 默认渲染端点的静音开关。
pub(crate) fn set_default_render_audio_muted(muted: bool) -> Result<bool, InfraError> {
    let _com_guard = ComInitGuard::init_mta()?;
    {
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .map_err(|err| InfraError::SystemControl {
            action: "host_audio_mute",
            reason: format!("创建 IMMDeviceEnumerator 失败：{err}"),
        })?;
        let (console_id, console_prev) = match mute_render_role(&enumerator, eConsole, muted, None)
        {
            Ok(Some((id, prev))) => (Some(id), Some(prev)),
            Ok(None) => (None, None),
            Err(console_err) => {
                return match mute_render_role(&enumerator, eMultimedia, muted, None) {
                    Ok(Some((_, prev))) => Ok(prev),
                    _ => Err(console_err),
                };
            }
        };
        let _ = mute_render_role(&enumerator, eMultimedia, muted, console_id.as_deref());
        Ok(console_prev.unwrap_or(false))
    }
}

/// 只读探测当前宿主机是否存在可用或可握手的 IddCx 虚拟显示器驱动。
pub(crate) fn has_virtual_display_driver() -> bool {
    crate::platform::virtual_display_win::has_usable_windows_virtual_display()
}

/// 在当前线程调用 Win32 `SetThreadExecutionState`。
pub(crate) fn set_thread_execution_state(inhibit: bool) -> Result<(), InfraError> {
    let flags = if inhibit {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    if unsafe { SetThreadExecutionState(flags) } == 0 {
        return Err(InfraError::SystemControl {
            action: "windows_sleep_inhibit",
            reason: format!("Win32 SetThreadExecutionState(0x{flags:08X}) 执行失败"),
        });
    }
    Ok(())
}

pub(crate) fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
