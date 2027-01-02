//! Windows 电源动作、提权特权、防休眠与默认扬声器静音底层 Win32 FFI 实现。
//!
//! @author kongweiguang

#![cfg(windows)]

mod sas;

use std::ffi::c_void;

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, GetLastError,
            HANDLE, LUID, RPC_E_CHANGED_MODE,
        },
        Security::{
            AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
            TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{PCWSTR, PWSTR},
};

pub(crate) use self::sas::{ensure_software_sas_generation_enabled, send_sas_ctrl_alt_del};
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

/// 启用 `SeShutdownPrivilege` 后执行重启或关机。
pub(crate) fn initiate_power_transition(reboot: bool) -> Result<(), InfraError> {
    let action = if reboot { "restart" } else { "shutdown" };
    enable_shutdown_privilege(action)?;
    unsafe { SetLastError(0) };
    if unsafe {
        InitiateSystemShutdownExW(
            std::ptr::null(),
            std::ptr::null(),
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

thread_local! {
    static CURRENT_THREAD_BLOCK_INPUT_HELD: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// 在当前 OS 线程上调用 Win32 `BlockInput`（仅供物理输入锁专用线程调用）。
///
/// `BlockInput(FALSE)` 返回 0 且 `GetLastError()==0` 时不能盲目当作成功：必须结合本线程
/// 是否确实持有锁定核验；仅当本线程未持有锁定（目标态已为解除）时才视为成功。
pub(crate) fn call_block_input_on_current_thread(locked: bool) -> Result<(), InfraError> {
    unsafe { SetLastError(0) };
    if unsafe { BlockInput(i32::from(locked)) } != 0 {
        CURRENT_THREAD_BLOCK_INPUT_HELD.with(|held| held.set(locked));
        return Ok(());
    }
    let code = unsafe { GetLastError().0 };
    if !locked && code == ERROR_SUCCESS.0 {
        let was_held = CURRENT_THREAD_BLOCK_INPUT_HELD.with(|held| held.get());
        if !was_held {
            CURRENT_THREAD_BLOCK_INPUT_HELD.with(|held| held.set(false));
            return Ok(());
        }
        return Err(InfraError::SystemControl {
            action: "lock_remote_input",
            reason: "Win32 BlockInput(FALSE) 返回失败且 GetLastError=0，线程仍持有锁定，保留恢复责任重试"
                .to_owned(),
        });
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

/// 查询当前进程是否实际具备有效管理员权限（委派给真实 `BUILTIN\Administrators` 成员校验）。
///
/// 避免仅检查 `TokenIsElevated` 时将受限降权/SAFER 令牌误判为管理员。
pub(crate) fn is_current_process_elevated() -> Result<bool, InfraError> {
    crate::platform::win_elevation::is_current_process_real_admin()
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

pub(super) struct ComInitGuard {
    should_uninit: bool,
}
impl ComInitGuard {
    pub(super) fn init_mta() -> Result<Self, InfraError> {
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

pub(super) struct OwnedCoTaskMem(pub(super) PWSTR);
impl Drop for OwnedCoTaskMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.0.cast::<c_void>())) };
        }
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
