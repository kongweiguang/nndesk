//! Windows 系统服务数据目录重解析点防护、临时特权接管与受保护 SDDL DACL 应用子模块。
//!
//! 设计约束：
//! - 使用语言无关内置 SID（`SYSTEM` 与 `Administrators`），跨不同系统语言一致锁定 `%ProgramData%\nnDesk\host`；
//! - 严格分两步写入 Owner 与受保护 DACL，并在接管 Owner 后立即释放 `SeTakeOwnershipPrivilege`。
//!
//! @author kongweiguang

use std::path::Path;

use crate::error::InfraError;

#[cfg(windows)]
use super::extract_win32_error_code;

/// 持有 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的安全描述符并确保释放。
#[cfg(windows)]
struct OwnedSecurityDescriptor(windows::Win32::Security::PSECURITY_DESCRIPTOR);

#[cfg(windows)]
impl Drop for OwnedSecurityDescriptor {
    /// 离开作用域时成对释放本地堆安全描述符，避免任何早退路径内存泄漏。
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: 句柄由 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配且仅释放一次。
            let _ = unsafe {
                windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(
                    self.0.0,
                )))
            };
        }
    }
}

/// 临时启用 `SeTakeOwnershipPrivilege` 并在离开作用域时按 `PreviousState` 精准复原的 RAII 守卫。
///
/// 设计约束：
/// - 仅在两步 `SetNamedSecurityInfoW` 的第 1 步（接管 Owner）期间存活，调用后立即 `drop`，
///   确保长驻 `NNDeskHostService` 进程不持有启用态高危特权；
/// - 若令牌未分配该特权或调整失败，调用方仅记录告警并继续尝试（目录已属 `BA` 时仍可成功）。
#[cfg(windows)]
struct SeTakeOwnershipPrivilegeGuard {
    token: windows::Win32::Foundation::HANDLE,
    previous: windows::Win32::Security::TOKEN_PRIVILEGES,
    restore_needed: bool,
}

#[cfg(windows)]
impl SeTakeOwnershipPrivilegeGuard {
    /// 尝试为当前进程令牌启用 `SeTakeOwnershipPrivilege`，保存启用前状态供 `Drop` 复原。
    fn try_enable() -> Result<Self, InfraError> {
        use std::mem::size_of;
        use windows::Win32::{
            Foundation::{
                CloseHandle, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, GetLastError, HANDLE, LUID,
                SetLastError,
            },
            Security::{
                AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
                TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        };
        use windows::core::PCWSTR;

        use super::to_wide_null;

        let mut token = HANDLE::default();
        // SAFETY: 打开当前进程令牌并由 `Self` 或提前返回分支显式关闭。
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        }
        .map_err(|err| InfraError::PermissionDenied {
            action: "take_ownership_privilege",
            reason: format!("打开进程令牌失败：{err}"),
        })?;

        let priv_name = to_wide_null("SeTakeOwnershipPrivilege");
        let mut luid = LUID::default();
        // SAFETY: `priv_name` 为以 NUL 结尾的 UTF-16 特权名。
        if let Err(err) =
            unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(priv_name.as_ptr()), &mut luid) }
        {
            // SAFETY: 失败分支立即关闭令牌句柄，避免泄漏。
            let _ = unsafe { CloseHandle(token) };
            return Err(InfraError::SystemControl {
                action: "take_ownership_privilege",
                reason: format!("查询 SeTakeOwnershipPrivilege LUID 失败：{err}"),
            });
        }

        let mut desired = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            ..Default::default()
        };
        desired.Privileges[0].Luid = luid;
        desired.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;

        let mut previous = TOKEN_PRIVILEGES::default();
        let mut return_len = 0u32;
        // SAFETY: 先清零线程错误码，以便准确识别 `ERROR_NOT_ALL_ASSIGNED`。
        unsafe { SetLastError(ERROR_SUCCESS) };
        let adjust_res = unsafe {
            AdjustTokenPrivileges(
                token,
                false,
                Some(&desired),
                size_of::<TOKEN_PRIVILEGES>() as u32,
                Some(&mut previous),
                Some(&mut return_len),
            )
        };
        if let Err(err) = adjust_res {
            let _ = unsafe { CloseHandle(token) };
            return Err(InfraError::PermissionDenied {
                action: "take_ownership_privilege",
                reason: format!("启用 SeTakeOwnershipPrivilege 失败：{err}"),
            });
        }
        if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
            let _ = unsafe { CloseHandle(token) };
            return Err(InfraError::PermissionDenied {
                action: "take_ownership_privilege",
                reason: "当前令牌未分配 SeTakeOwnershipPrivilege".to_owned(),
            });
        }

        Ok(Self {
            token,
            previous,
            restore_needed: previous.PrivilegeCount > 0,
        })
    }
}

#[cfg(windows)]
impl Drop for SeTakeOwnershipPrivilegeGuard {
    /// 将 `SeTakeOwnershipPrivilege` 恢复至启用前状态并释放令牌句柄。
    fn drop(&mut self) {
        if self.restore_needed && !self.token.is_invalid() {
            // SAFETY: `self.previous` 来自同一次 `AdjustTokenPrivileges` 返回的有效快照。
            let _ = unsafe {
                windows::Win32::Security::AdjustTokenPrivileges(
                    self.token,
                    false,
                    Some(&self.previous),
                    0,
                    None,
                    None,
                )
            };
        }
        if !self.token.is_invalid() {
            // SAFETY: 句柄由 `OpenProcessToken` 返回且仅关闭一次。
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.token) };
        }
    }
}

/// 将目录安全配置失败时的 Win32 错误码映射为面向排查的中文诊断文案。
#[cfg(windows)]
fn format_dir_security_win32_error(
    stage: &str,
    dir: &Path,
    status: windows::Win32::Foundation::WIN32_ERROR,
) -> String {
    use windows::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_INVALID_OWNER, ERROR_NOT_SUPPORTED,
        ERROR_PRIVILEGE_NOT_HELD,
    };

    match status {
        ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED => format!(
            "{stage}目录 {} 失败（Win32={}）：目标路径可能位于非 NTFS 卷或不支持目录 ACL 的文件系统",
            dir.display(),
            status.0
        ),
        ERROR_ACCESS_DENIED => format!(
            "{stage}目录 {} 失败（Win32={}，拒绝访问）：可能存在目录权限/所有权异常或被安全软件拦截",
            dir.display(),
            status.0
        ),
        ERROR_INVALID_OWNER => format!(
            "{stage}目录 {} 失败（Win32={}，所有者无效）：目标所有者 SID 不能分配为当前目录所有者",
            dir.display(),
            status.0
        ),
        ERROR_PRIVILEGE_NOT_HELD => format!(
            "{stage}目录 {} 失败（Win32={}，缺少特权）：当前进程缺少接管目录所有者所需的 SeTakeOwnershipPrivilege",
            dir.display(),
            status.0
        ),
        _ => format!("{stage}目录 {} 失败（Win32={}）", dir.display(), status.0),
    }
}

/// 校验已存在的目录路径并非重解析点（符号链接/联接点）；尚不存在时放行。
#[cfg(windows)]
fn ensure_existing_dir_not_reparse(
    candidate: &Path,
    label: &str,
    action: &'static str,
) -> Result<(), InfraError> {
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
    };
    use windows::core::PCWSTR;

    use super::to_wide_null;

    let wide = to_wide_null(&candidate.to_string_lossy());
    // SAFETY: `wide` 为以 NUL 结尾的 UTF-16 路径。
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(InfraError::SystemControl {
            action,
            reason: format!(
                "检测到{label} {} 为重解析点（符号链接或联接），已拒绝修改安全描述符",
                candidate.display()
            ),
        });
    }
    Ok(())
}

/// 创建目录并以原生 Win32 安全 API 两步接管 Owner + 受保护 SDDL DACL，避免派生 `icacls.exe` 触发延迟或安全软件拦截。
///
/// 安全约束：
/// - `create_dir_all` 前先校验已存在的父目录与目标目录均非重解析点，创建后再次复核目标目录，
///   防止借由符号链接或目录联接篡改系统目录权限；
/// - 若 SDDL 包含显式 Owner（如 `O:BA`），严格分两步执行：先在 `SeTakeOwnershipPrivilegeGuard`
///   作用域内单独写入 `OWNER_SECURITY_INFORMATION` 并立即释放特权，再单独写入
///   `DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION`；严禁合并为单次调用以免
///   所有权尚未归属 `BA` 时被拒访。
#[cfg(windows)]
pub(crate) fn apply_sddl_dacl_to_directory_win(
    dir: &Path,
    sddl: &str,
    action: &'static str,
) -> Result<(), InfraError> {
    use windows::Win32::{
        Foundation::{ERROR_SUCCESS, GetLastError},
        Security::{
            ACL,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                SE_FILE_OBJECT, SetNamedSecurityInfoW,
            },
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
        },
    };
    use windows::core::{BOOL, PCWSTR, PWSTR};

    use super::to_wide_null;

    // 创建前先拦截已存在的重解析点父目录/目标目录。
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_existing_dir_not_reparse(parent, "父目录", action)?;
    }
    ensure_existing_dir_not_reparse(dir, "目录", action)?;

    std::fs::create_dir_all(dir).map_err(|err| InfraError::storage_io("创建目标目录", err))?;

    let mut dir_wide = to_wide_null(&dir.to_string_lossy());
    // SAFETY: `dir_wide` 为以 NUL 结尾的 UTF-16 路径。
    let attrs = unsafe { GetFileAttributesW(PCWSTR(dir_wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        let code = unsafe { GetLastError() }.0;
        return Err(InfraError::SystemControl {
            action,
            reason: format!("读取目录 {} 属性失败（Win32={code}）", dir.display()),
        });
    }
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(InfraError::SystemControl {
            action,
            reason: format!(
                "检测到目录 {} 为重解析点（符号链接或联接），已拒绝修改 ACL",
                dir.display()
            ),
        });
    }

    let sddl_wide = to_wide_null(sddl);
    let mut raw_sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl_wide` 以 NUL 结尾，返回的安全描述符立即交给 RAII 守卫释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut raw_sd,
            None,
        )
    }
    .map_err(|err| {
        let last = unsafe { GetLastError() }.0;
        let code = extract_win32_error_code(&err, last);
        InfraError::SystemControl {
            action,
            reason: format!(
                "解析目录 {} 的安全描述符 SDDL 失败（Win32={code}）：{err}",
                dir.display()
            ),
        }
    })?;
    let sd_guard = OwnedSecurityDescriptor(raw_sd);

    let mut p_owner = PSID::default();
    let mut owner_defaulted = BOOL::default();
    // SAFETY: `sd_guard.0` 为有效自相对安全描述符，`p_owner` 指针寿命受 `sd_guard` 覆盖。
    unsafe { GetSecurityDescriptorOwner(sd_guard.0, &mut p_owner, &mut owner_defaulted) }.map_err(
        |err| {
            let last = unsafe { GetLastError() }.0;
            let code = extract_win32_error_code(&err, last);
            InfraError::SystemControl {
                action,
                reason: format!(
                    "提取目录 {} 的所有者 SID 失败（Win32={code}）：{err}",
                    dir.display()
                ),
            }
        },
    )?;

    let mut dacl_present = BOOL::default();
    let mut p_dacl: *mut ACL = std::ptr::null_mut();
    let mut dacl_defaulted = BOOL::default();
    // SAFETY: `sd_guard.0` 为有效自相对安全描述符，`p_dacl` 指针寿命受 `sd_guard` 覆盖。
    unsafe {
        GetSecurityDescriptorDacl(
            sd_guard.0,
            &mut dacl_present,
            &mut p_dacl,
            &mut dacl_defaulted,
        )
    }
    .map_err(|err| {
        let last = unsafe { GetLastError() }.0;
        let code = extract_win32_error_code(&err, last);
        InfraError::SystemControl {
            action,
            reason: format!(
                "提取目录 {} 的 DACL 失败（Win32={code}）：{err}",
                dir.display()
            ),
        }
    })?;
    if !dacl_present.as_bool() || p_dacl.is_null() {
        return Err(InfraError::SystemControl {
            action,
            reason: format!("目录 {} 的 SDDL 安全描述符不包含有效 DACL", dir.display()),
        });
    }

    // 第 1 步：若 SDDL 含显式 Owner，仅在短暂特权守卫内单独写入 `OWNER_SECURITY_INFORMATION`。
    if !p_owner.0.is_null() {
        let priv_guard = match SeTakeOwnershipPrivilegeGuard::try_enable() {
            Ok(guard) => Some(guard),
            Err(err) => {
                tracing::warn!(
                    path = %dir.display(),
                    %err,
                    "启用 SeTakeOwnershipPrivilege 失败，仍尝试直接接管目录所有者"
                );
                None
            }
        };
        // SAFETY: `dir_wide` 为可变 NUL 结尾路径缓冲，`p_owner` 在 `sd_guard` 存活期间有效。
        let owner_status = unsafe {
            SetNamedSecurityInfoW(
                PWSTR(dir_wide.as_mut_ptr()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(p_owner),
                None,
                None,
                None,
            )
        };
        // 立即释放特权守卫，确保后续逻辑及长驻服务不保留启用态 `SeTakeOwnershipPrivilege`。
        drop(priv_guard);
        if owner_status != ERROR_SUCCESS {
            return Err(InfraError::SystemControl {
                action,
                reason: format_dir_security_win32_error("接管所有者", dir, owner_status),
            });
        }
    }

    // 第 2 步：单独写入受保护 DACL，严禁与 Owner 合并为单次调用。
    // SAFETY: `dir_wide` 为可变 NUL 结尾路径缓冲，`p_dacl` 在 `sd_guard` 存活期间有效。
    let status = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(dir_wide.as_mut_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(p_dacl),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(InfraError::SystemControl {
            action,
            reason: format_dir_security_win32_error("配置 ACL", dir, status),
        });
    }
    Ok(())
}

/// 创建机器级系统服务数据目录并施加仅限 `SYSTEM` + `Administrators` 访问的 NTFS ACL（防止标准用户读取服务 Vault）。
///
/// 当目标符合标准 `nnDesk\host` 双层布局时，先以 `ELEVATED_DIAG_DIR_SDDL` 接管父目录 `nnDesk`
/// 所有权与受限读权限，避免目录被预创建或锁死时无法创建/写入 `host` 子目录。
#[cfg(windows)]
pub fn ensure_service_data_dir_acl(dir: &Path) -> Result<(), InfraError> {
    use crate::platform::win_driver_setup::{
        ELEVATED_DIAG_DIR_SDDL, SERVICE_DATA_DIR_SDDL, should_harden_service_parent_dir,
    };

    if should_harden_service_parent_dir(dir)
        && let Some(parent) = dir.parent()
    {
        apply_sddl_dacl_to_directory_win(parent, ELEVATED_DIAG_DIR_SDDL, "elevated_diag_dir_acl")?;
    }
    apply_sddl_dacl_to_directory_win(dir, SERVICE_DATA_DIR_SDDL, "service_dir_acl")
}

/// 非 Windows 平台按常规目录创建处理。
#[cfg(not(windows))]
pub fn ensure_service_data_dir_acl(dir: &Path) -> Result<(), InfraError> {
    std::fs::create_dir_all(dir).map_err(|err| InfraError::storage_io("创建系统服务数据目录", err))
}
