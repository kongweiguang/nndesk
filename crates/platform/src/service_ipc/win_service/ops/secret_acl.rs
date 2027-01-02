//! Windows 敏感凭据暂存文件受保护私有 DACL（所有者 `OW` + `SYSTEM` + `Administrators`）。
//!
//! 设计约束（Finding 4.4）：在写入敏感字节及原子替换前锁定受保护 DACL，避免其他普通本地账户
//! 读取 `vault.toml` / `vault.key`；不请求 `SeTakeOwnershipPrivilege`，普通进程可直接作用于自建文件。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::path::Path;

#[cfg(windows)]
use crate::error::InfraError;

#[cfg(windows)]
struct OwnedSd(windows::Win32::Security::PSECURITY_DESCRIPTOR);

#[cfg(windows)]
impl Drop for OwnedSd {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: 由 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配且仅释放一次。
            let _ = unsafe {
                windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(
                    self.0.0,
                )))
            };
        }
    }
}

/// 为新建的敏感文件应用 `D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)` 受保护 DACL。
#[cfg(windows)]
pub(crate) fn apply_owner_system_admins_file_dacl(path: &Path) -> Result<(), InfraError> {
    use windows::Win32::Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
            SetNamedSecurityInfoW,
        },
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR,
    };
    use windows::core::{BOOL, PCWSTR, PWSTR};

    use super::to_wide_null;

    const SECRET_FILE_SDDL: &str = "D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)";
    let sddl_wide = to_wide_null(SECRET_FILE_SDDL);
    let mut raw_sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl_wide` 以 NUL 结尾，成功后交由 `OwnedSd` 托管释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut raw_sd,
            None,
        )
    }
    .map_err(|err| InfraError::PermissionDenied {
        action: "secret_file_acl",
        reason: format!("解析敏感文件 SDDL 失败：{err}"),
    })?;
    let sd = OwnedSd(raw_sd);
    let mut dacl_present = BOOL::default();
    let mut dacl_defaulted = BOOL::default();
    let mut p_dacl = std::ptr::null_mut();
    // SAFETY: `sd.0` 有效，输出槽位位于栈上。
    unsafe { GetSecurityDescriptorDacl(sd.0, &mut dacl_present, &mut p_dacl, &mut dacl_defaulted) }
        .map_err(|err| InfraError::PermissionDenied {
            action: "secret_file_acl",
            reason: format!("提取敏感文件 DACL 失败：{err}"),
        })?;
    if !dacl_present.as_bool() || p_dacl.is_null() {
        return Err(InfraError::PermissionDenied {
            action: "secret_file_acl",
            reason: format!("敏感文件 SDDL 未生成有效 DACL：{}", path.display()),
        });
    }
    let mut path_wide = to_wide_null(&path.to_string_lossy());
    // SAFETY: `path_wide` 以 NUL 结尾，仅修改自建敏感暂存文件的受保护 DACL。
    let err = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(path_wide.as_mut_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(p_dacl),
            None,
        )
    };
    if err.0 != 0 {
        return Err(InfraError::PermissionDenied {
            action: "secret_file_acl",
            reason: format!(
                "应用敏感文件受保护 DACL 失败（Win32={}）：{}",
                err.0,
                path.display()
            ),
        });
    }
    Ok(())
}
