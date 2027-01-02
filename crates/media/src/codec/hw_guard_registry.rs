//! Windows 注册表显示适配器驱动版本指纹只读扫描（零显卡驱动 DLL 加载，拆离自 `hw_guard.rs`）。
//!
//! @author kongweiguang

#![cfg(windows)]

use windows::{
    Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
        RegQueryValueExW,
    },
    core::{PCWSTR, PWSTR},
};

const CLASS_SUBKEY: &str =
    "SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}";

fn to_wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn read_reg_sz(hkey: HKEY, name: &str) -> Option<String> {
    let wide_name = to_wide_null(name);
    let mut reg_type = REG_SZ;
    let mut byte_len = 0u32;
    let first = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wide_name.as_ptr()),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut byte_len),
        )
    };
    if first.is_err() || !(2..=4096).contains(&byte_len) {
        return None;
    }
    let mut buf = vec![0u8; byte_len as usize];
    let second = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wide_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };
    if second.is_err() {
        return None;
    }
    let u16_count = (byte_len as usize) / 2;
    let mut wide = Vec::with_capacity(u16_count);
    let (pairs, _) = buf[..u16_count * 2].as_chunks::<2>();
    for &chunk in pairs {
        wide.push(u16::from_le_bytes(chunk));
    }
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    let val = String::from_utf16_lossy(&wide[..end]).trim().to_owned();
    (!val.is_empty()).then_some(val)
}

/// 只读扫描 Windows 注册表显示适配器类键构造稳定 GPU 驱动版本指纹。
pub(super) fn read_windows_display_driver_fingerprint_from_registry() -> String {
    let wide_class = to_wide_null(CLASS_SUBKEY);
    let mut root_key = HKEY::default();
    // SAFETY: 仅以 `KEY_READ` 只读打开 HKLM 标准显示驱动类键并在末尾 `RegCloseKey`。
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide_class.as_ptr()),
            Some(0),
            KEY_READ,
            &mut root_key,
        )
    };
    if opened.is_err() {
        return "windows:display-registry-unavailable".to_owned();
    }

    let mut entries = Vec::new();
    let mut index = 0u32;
    loop {
        let mut name_buf = [0u16; 64];
        let mut name_len = name_buf.len() as u32;
        // SAFETY: 枚举子键名并仅处理 4 位数字实例键。
        let res = unsafe {
            RegEnumKeyExW(
                root_key,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if res.is_err() {
            break;
        }
        index += 1;
        let sub_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        if sub_name.len() != 4 || !sub_name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let wide_sub = to_wide_null(&sub_name);
        let mut child_key = HKEY::default();
        // SAFETY: 以只读权限打开显示驱动实例子键并立即关闭。
        if unsafe {
            RegOpenKeyExW(
                root_key,
                PCWSTR(wide_sub.as_ptr()),
                Some(0),
                KEY_READ,
                &mut child_key,
            )
        }
        .is_ok()
        {
            let desc = unsafe { read_reg_sz(child_key, "DriverDesc") }.unwrap_or_default();
            let ver = unsafe { read_reg_sz(child_key, "DriverVersion") }.unwrap_or_default();
            let date = unsafe { read_reg_sz(child_key, "DriverDate") }.unwrap_or_default();
            unsafe {
                let _ = RegCloseKey(child_key);
            }
            if !desc.is_empty() || !ver.is_empty() {
                entries.push(format!("{desc}@{ver}({date})"));
            }
        }
    }
    unsafe {
        let _ = RegCloseKey(root_key);
    }

    if entries.is_empty() {
        return "windows:display-registry-empty".to_owned();
    }
    entries.sort();
    entries.dedup();
    format!("windows:{}", entries.join("|"))
}
