//! Windows `SoftwareSASGeneration` 注册表策略维护与 `sas.dll!SendSAS` 调用实现。
//!
//! 拆分自 `power/win_power_win32.rs`，隔离注册表与动态加载 FFI 样板。
//!
//! @author kongweiguang

use std::{ffi::c_void, ptr};

use windows::Win32::Foundation::GetLastError;

use super::{is_current_process_elevated, to_wide_null};
use crate::{
    error::InfraError,
    platform::win_power_backend::{
        SOFTWARE_SAS_GENERATION_VALUE, WINDOWS_POLICIES_SYSTEM_SUBKEY,
        plan_software_sas_generation_update,
    },
};

type Hkey = isize;
const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002_u32 as i32 as isize;
const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const KEY_WOW64_64KEY: u32 = 0x0100;
const REG_DWORD: u32 = 4;
const ERROR_FILE_NOT_FOUND_CODE: i32 = 2;
const ERROR_MORE_DATA_CODE: i32 = 234;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(
        h_key: Hkey,
        lp_sub_key: *const u16,
        ul_options: u32,
        sam_desired: u32,
        phk_result: *mut Hkey,
    ) -> i32;
    fn RegCreateKeyExW(
        h_key: Hkey,
        lp_sub_key: *const u16,
        reserved: u32,
        lp_class: *const u16,
        dw_options: u32,
        sam_desired: u32,
        lp_security_attributes: *const c_void,
        phk_result: *mut Hkey,
        lpdw_disposition: *mut u32,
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
    fn RegCloseKey(h_key: Hkey) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    fn SetLastError(dw_err_code: u32);
}

struct OwnedHkey(Hkey);
impl Drop for OwnedHkey {
    fn drop(&mut self) {
        if self.0 != 0 {
            let _ = unsafe { RegCloseKey(self.0) };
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

/// 读取 `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration` 当前 DWORD 值。
/// 固定四字节缓冲区只接受完整 DWORD；缺失、错误类型或超长数据视为未配置以触发覆盖修复，
/// 真实访问错误仍向上传递，避免把损坏的 REG_SZ 误报为权限不足。
fn read_software_sas_generation() -> Result<Option<u32>, i32> {
    let subkey_w = to_wide_null(WINDOWS_POLICIES_SYSTEM_SUBKEY);
    let value_w = to_wide_null(SOFTWARE_SAS_GENERATION_VALUE);
    let mut hkey: Hkey = 0;
    let open_rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            KEY_QUERY_VALUE | KEY_WOW64_64KEY,
            &mut hkey,
        )
    };
    if open_rc == ERROR_FILE_NOT_FOUND_CODE {
        return Ok(None);
    }
    if open_rc != 0 {
        return Err(open_rc);
    }
    let _guard = OwnedHkey(hkey);
    let mut reg_type = 0u32;
    let mut raw = [0u8; 4];
    let mut cb_data = raw.len() as u32;
    let query_rc = unsafe {
        RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            ptr::null_mut(),
            &mut reg_type,
            raw.as_mut_ptr(),
            &mut cb_data,
        )
    };
    if query_rc == ERROR_FILE_NOT_FOUND_CODE || query_rc == ERROR_MORE_DATA_CODE {
        return Ok(None);
    }
    if query_rc != 0 {
        return Err(query_rc);
    }
    if reg_type != REG_DWORD || cb_data != 4 {
        return Ok(None);
    }
    Ok(Some(u32::from_le_bytes(raw)))
}

/// 幂等确保 `HKLM\...\Policies\System\SoftwareSASGeneration` 已置位服务权限（位 0），
/// 防止 Windows Server 静默丢弃 `sas.dll!SendSAS(FALSE)` 导致锁屏无法弹出密码框。
pub(crate) fn ensure_software_sas_generation_enabled() -> Result<(), InfraError> {
    let current = match read_software_sas_generation() {
        Ok(val) => val,
        Err(rc) => {
            return Err(InfraError::PermissionDenied {
                action: "send_ctrl_alt_del",
                reason: format!(
                    "读取 Windows 软件安全注意序列策略 HKLM\\{WINDOWS_POLICIES_SYSTEM_SUBKEY}\\{SOFTWARE_SAS_GENERATION_VALUE} 失败（Win32 错误码 {rc}）"
                ),
            });
        }
    };
    let Some(desired) = plan_software_sas_generation_update(current) else {
        return Ok(());
    };

    let subkey_w = to_wide_null(WINDOWS_POLICIES_SYSTEM_SUBKEY);
    let value_w = to_wide_null(SOFTWARE_SAS_GENERATION_VALUE);
    let mut hkey: Hkey = 0;
    let mut disposition = 0u32;
    let create_rc = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            ptr::null(),
            0,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            ptr::null(),
            &mut hkey,
            &mut disposition,
        )
    };
    if create_rc != 0 {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: format!(
                "Windows 未启用 SoftwareSASGeneration 策略（当前值 {current:?}），自动写入 HKLM\\{WINDOWS_POLICIES_SYSTEM_SUBKEY}\\{SOFTWARE_SAS_GENERATION_VALUE}={desired} 失败（Win32 错误码 {create_rc}）；请在被控端组策略启用「软件安全注意序列」或以管理员设置该注册表项为 1/3"
            ),
        });
    }
    let _guard = OwnedHkey(hkey);
    let bytes = desired.to_le_bytes();
    let set_rc = unsafe {
        RegSetValueExW(
            hkey,
            value_w.as_ptr(),
            0,
            REG_DWORD,
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    if set_rc != 0 {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: format!(
                "Windows 未启用 SoftwareSASGeneration 策略（当前值 {current:?}），写入 HKLM\\{WINDOWS_POLICIES_SYSTEM_SUBKEY}\\{SOFTWARE_SAS_GENERATION_VALUE}={desired} 失败（Win32 错误码 {set_rc}）；请在被控端组策略启用「软件安全注意序列」或以管理员设置该注册表项为 1/3"
            ),
        });
    }
    Ok(())
}

/// 校验提权上下文与 `SoftwareSASGeneration` 策略后，动态加载 `sas.dll` 并调用 `SendSAS(FALSE)`。
pub(crate) fn send_sas_ctrl_alt_del() -> Result<(), InfraError> {
    if !is_current_process_elevated()? {
        return Err(InfraError::PermissionDenied {
            action: "send_ctrl_alt_del",
            reason: "发送 Ctrl+Alt+Del（SendSAS）需要以系统服务或管理员权限运行".to_owned(),
        });
    }
    ensure_software_sas_generation_enabled()?;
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
