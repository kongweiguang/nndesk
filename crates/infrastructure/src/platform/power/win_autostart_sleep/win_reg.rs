//! Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 注册表读写 FFI 实现。
//!
//! 拆分自 `power/win_autostart_sleep.rs`，集中管理 Win32 `Reg*` 句柄 RAII 与启动项合法性核验。
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, ptr};

use super::{WINDOWS_RUN_SUBKEY, command::parse_windows_autostart_parts};
use crate::{error::InfraError, platform::win_power_win32::to_wide_null};

type Hkey = isize;
const HKEY_CURRENT_USER: Hkey = 0x8000_0001_u32 as i32 as isize;
const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const ERROR_FILE_NOT_FOUND_CODE: u32 = 2;
const ERROR_MORE_DATA_CODE: u32 = 234;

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

/// 校验自启命令行解析出的可执行路径是否指向 nnDesk / 当前宿主程序或本机真实存在的可执行文件。
pub(super) fn is_valid_autostart_command_line(cmd_line: &str) -> bool {
    let Some((exe_path, _)) = parse_windows_autostart_parts(cmd_line) else {
        return false;
    };
    let path = std::path::Path::new(&exe_path);
    let current_exe = std::env::current_exe().ok();
    let current_name = current_exe
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str());
    let current_stem = current_exe
        .as_ref()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str());

    let matches_target = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("nnDesk.exe")
                || current_name.is_some_and(|cur| name.eq_ignore_ascii_case(cur))
        })
        || path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|stem| {
                stem.eq_ignore_ascii_case("nnDesk")
                    || current_stem.is_some_and(|cur| stem.eq_ignore_ascii_case(cur))
            });
    matches_target || path.is_file()
}

/// 读取 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下指定值的原始字符串内容：
/// - 键或值不存在返回 `Ok(None)`；
/// - 值存在但类型非字符串或长度异常返回 `Ok(Some(""))`，便于识别为失效并触发对账修复/清理。
pub(super) fn hkcu_run_read_raw_value(value_name: &str) -> Result<Option<String>, InfraError> {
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
        return Ok(None);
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
    if query_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
        return Ok(None);
    }
    if query_rc != 0 {
        return Err(InfraError::SystemControl {
            action: "windows_autostart",
            reason: format!("查询注册表值 {value_name} 失败（错误码 {query_rc}）"),
        });
    }
    if !matches!(value_type, REG_SZ | REG_EXPAND_SZ) || data_len < size_of::<u16>() as u32 {
        return Ok(Some(String::new()));
    }

    let mut buf: Vec<u16> = Vec::new();
    let mut read_rc = ERROR_MORE_DATA_CODE as i32;
    for _ in 0..2 {
        let word_len = (data_len as usize).div_ceil(size_of::<u16>()).max(1);
        buf.resize(word_len, 0);
        let mut cap_bytes = u32::try_from(buf.len() * size_of::<u16>()).map_err(|_| {
            InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!("注册表值 {value_name} 长度超出上限"),
            }
        })?;
        // SAFETY: `hkey` 有效且 `buf` 已按字节容量对齐分配。
        read_rc = unsafe {
            RegQueryValueExW(
                hkey,
                value_w.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut cap_bytes,
            )
        };
        data_len = cap_bytes;
        if read_rc != ERROR_MORE_DATA_CODE as i32 {
            break;
        }
    }
    if read_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
        return Ok(None);
    }
    if read_rc != 0 {
        return Err(InfraError::SystemControl {
            action: "windows_autostart",
            reason: format!("读取注册表值 {value_name} 内容失败（错误码 {read_rc}）"),
        });
    }
    if !matches!(value_type, REG_SZ | REG_EXPAND_SZ) {
        return Ok(Some(String::new()));
    }

    let word_count = (data_len as usize / size_of::<u16>()).min(buf.len());
    let raw_units = &buf[..word_count];
    let nul_pos = raw_units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(raw_units.len());
    Ok(Some(String::from_utf16_lossy(&raw_units[..nul_pos])))
}

/// 在 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 写入或幂等删除开机自启条目。
///
/// 设计原因：全新 Windows 用户账号可能尚未生成 `Run` 子键，开启自启写入路径改用 `RegCreateKeyExW`
/// 自动创建并打开子键；关闭自启删除路径仍沿用 `RegOpenKeyExW`，避免无谓创建空 `Run` 子键。
pub(super) fn hkcu_run_set_enabled(
    value_name: &str,
    command_line: Option<&str>,
) -> Result<(), InfraError> {
    let subkey_w = to_wide_null(WINDOWS_RUN_SUBKEY);
    let value_w = to_wide_null(value_name);
    let mut hkey: Hkey = 0;
    if let Some(cmd) = command_line {
        let mut disposition = 0u32;
        // SAFETY: `subkey_w` 以 NUL 结尾，`hkey` 与 `disposition` 为栈上有效可写指针，返回句柄立即交由 `OwnedHkey` 释放。
        let create_rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                ptr::null(),
                0,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                &mut disposition,
            )
        };
        if create_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!(
                    "创建或打开 HKCU\\{WINDOWS_RUN_SUBKEY} 失败（错误码 {create_rc}）"
                ),
            });
        }
        let _key_guard = OwnedHkey(hkey);
        let cmd_w = to_wide_null(cmd);
        let byte_len = u32::try_from(cmd_w.len() * size_of::<u16>()).map_err(|_| {
            InfraError::invalid_input("command_line", "开机自启命令行长度超出上限")
        })?;
        // SAFETY: `hkey` 为有效注册表键句柄，`value_w` 与 `cmd_w` 均以 NUL 结尾且 `byte_len` 已校验不溢出 `u32`。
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
        // SAFETY: `subkey_w` 以 NUL 结尾，`hkey` 为栈上有效可写指针；删除分支仅在键已存在时打开。
        let open_rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if open_rc == ERROR_FILE_NOT_FOUND_CODE as i32 {
            return Ok(());
        }
        if open_rc != 0 {
            return Err(InfraError::SystemControl {
                action: "windows_autostart",
                reason: format!("打开 HKCU\\{WINDOWS_RUN_SUBKEY} 失败（错误码 {open_rc}）"),
            });
        }
        let _key_guard = OwnedHkey(hkey);
        // SAFETY: `hkey` 有效且具备 `KEY_SET_VALUE`，`value_w` 以 NUL 结尾。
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
