//! macOS 电源原生桥接：IOKit `IOPMAssertion`、`login.framework` 锁屏与 AppleEvents 注销/重启/关机。
//!
//! 设计取舍：仅在 `target_os = "macos"` 编译；所有 `unsafe` 均限定为 RAII 包装的 CoreFoundation/IOKit
//! 调用，错误统一映射为 `InfraError::SystemControl`，由上层子模块决定是否转换为 `AppError`。
//!
//! @author kongweiguang

use std::{
    ffi::{CString, c_void},
    process::Command,
    ptr,
};

use crate::error::InfraError;

type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;
type CFStringEncoding = u32;

const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
/// `kIOPMUserActiveLocal`（IOKit `IOPMLib.h`）：声明本地用户活动以立即点亮已休眠的 macOS 显示器。
const K_IOPM_USER_ACTIVE_LOCAL: u32 = 0;

const LOGIN_FRAMEWORK_CANDIDATES: [&str; 2] = [
    "/System/Library/PrivateFrameworks/login.framework/Versions/Current/login",
    "/System/Library/PrivateFrameworks/login.framework/login",
];

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: CFStringEncoding,
        is_external_representation: u8,
    ) -> CFStringRef;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: CFStringRef,
        assertion_level: u32,
        assertion_name: CFStringRef,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionDeclareUserActivity(
        assertion_name: CFStringRef,
        user_type: u32,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

/// `CFStringRef` RAII 包装，保证离开作用域必然调用 `CFRelease`。
struct OwnedCfString(CFStringRef);

impl OwnedCfString {
    /// 以 UTF-8 字节创建 CFString；长度溢出或系统返回空指针时返回结构化错误。
    fn from_str(text: &str) -> Result<Self, InfraError> {
        let num_bytes = isize::try_from(text.len()).map_err(|_| InfraError::SystemControl {
            action: "mac_cfstring",
            reason: "字符串长度超出 CFIndex 范围".to_owned(),
        })?;
        // SAFETY: `text.as_ptr()` 为有效 UTF-8 字节切片，返回非空对象由 `Drop` 配对释放。
        let ptr_ref = unsafe {
            CFStringCreateWithBytes(
                ptr::null(),
                text.as_ptr(),
                num_bytes,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        if ptr_ref.is_null() {
            return Err(InfraError::SystemControl {
                action: "mac_cfstring",
                reason: "创建 CoreFoundation CFString 失败".to_owned(),
            });
        }
        Ok(Self(ptr_ref))
    }
}

impl Drop for OwnedCfString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 由 `CFStringCreateWithBytes` 拥有且仅释放一次。
            unsafe { CFRelease(self.0) };
        }
    }
}

/// `dlopen` 动态库句柄 RAII 守卫，确保退出作用域必然关闭句柄。
struct OwnedDlHandle(*mut c_void);

impl Drop for OwnedDlHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 由 `libc::dlopen` 成功返回且仅关闭一次。
            unsafe {
                libc::dlclose(self.0);
            }
        }
    }
}

/// 声明一次本地用户活动以主动唤醒已熄屏/休眠的 macOS 显示器，返回由调用方负责释放的断言 ID。
pub(super) fn declare_user_activity(reason: &str) -> Result<u32, InfraError> {
    let cf_reason = OwnedCfString::from_str(reason)?;
    let mut assertion_id: u32 = 0;
    // SAFETY: `cf_reason` 在调用期间有效，`assertion_id` 为有效可写栈变量。
    let status = unsafe {
        IOPMAssertionDeclareUserActivity(cf_reason.0, K_IOPM_USER_ACTIVE_LOCAL, &mut assertion_id)
    };
    if status == 0 {
        Ok(assertion_id)
    } else {
        Err(InfraError::SystemControl {
            action: "mac_display_wake",
            reason: format!("IOKit IOPMAssertionDeclareUserActivity 失败（IOReturn={status}）"),
        })
    }
}

/// 创建指定类型的 IOKit 电源断言并返回断言 ID。
pub(super) fn create_pm_assertion(assertion_type: &str, reason: &str) -> Result<u32, InfraError> {
    let cf_type = OwnedCfString::from_str(assertion_type)?;
    let cf_reason = OwnedCfString::from_str(reason)?;
    let mut assertion_id: u32 = 0;
    // SAFETY: 两个 `CFStringRef` 在调用期间有效，`assertion_id` 为有效可写栈变量。
    let status = unsafe {
        IOPMAssertionCreateWithName(
            cf_type.0,
            K_IOPM_ASSERTION_LEVEL_ON,
            cf_reason.0,
            &mut assertion_id,
        )
    };
    if status == 0 {
        Ok(assertion_id)
    } else {
        Err(InfraError::SystemControl {
            action: "mac_sleep_inhibit",
            reason: format!(
                "IOKit IOPMAssertionCreateWithName({assertion_type}) 失败（IOReturn={status}）"
            ),
        })
    }
}

/// 释放指定 ID 的 IOKit 电源断言。
pub(super) fn release_pm_assertion(assertion_id: u32) -> Result<(), InfraError> {
    // SAFETY: `assertion_id` 为此前 `IOPMAssertionCreateWithName` 返回的有效断言句柄。
    let status = unsafe { IOPMAssertionRelease(assertion_id) };
    if status == 0 {
        Ok(())
    } else {
        Err(InfraError::SystemControl {
            action: "mac_sleep_inhibit",
            reason: format!("IOKit IOPMAssertionRelease({assertion_id}) 失败（IOReturn={status}）"),
        })
    }
}

/// 优先通过 `dlopen(login.framework)` 调用 `SACLockScreenImmediate` 实现真锁屏；失败时降级至 `pmset displaysleepnow`。
pub(super) fn lock_screen() -> Result<(), InfraError> {
    if try_sac_lock_screen_immediate().is_ok() {
        return Ok(());
    }
    run_command_checked("lock_screen", "pmset", &["displaysleepnow"]).or_else(|_| {
        run_command_checked(
            "lock_screen",
            "osascript",
            &[
                "-e",
                r#"tell application "System Events" to keystroke "q" using {control down, command down}"#,
            ],
        )
    })
}

/// 动态加载 `login.framework` 并调用 `SACLockScreenImmediate()` 立即锁定当前登录会话。
fn try_sac_lock_screen_immediate() -> Result<(), InfraError> {
    let symbol_name =
        CString::new("SACLockScreenImmediate").map_err(|_| InfraError::SystemControl {
            action: "lock_screen",
            reason: "构造 SACLockScreenImmediate 符号名失败".to_owned(),
        })?;
    for candidate in LOGIN_FRAMEWORK_CANDIDATES {
        let Ok(c_path) = CString::new(candidate) else {
            continue;
        };
        // SAFETY: `c_path` 以 NUL 结尾，使用 `RTLD_LAZY` 加载系统框架。
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_LAZY) };
        if handle.is_null() {
            continue;
        }
        let _guard = OwnedDlHandle(handle);
        // SAFETY: `handle` 有效，`symbol_name` 以 NUL 结尾。
        let symbol = unsafe { libc::dlsym(handle, symbol_name.as_ptr()) };
        if symbol.is_null() {
            continue;
        }
        // SAFETY: Apple `login.framework` 中 `SACLockScreenImmediate` 签名为 `void SACLockScreenImmediate(void)`。
        let lock_fn =
            unsafe { std::mem::transmute::<*const c_void, unsafe extern "C" fn()>(symbol) };
        // SAFETY: 同上，`_guard` 在调用期间保持库句柄存活。
        unsafe { lock_fn() };
        return Ok(());
    }
    Err(InfraError::SystemControl {
        action: "lock_screen",
        reason: "未能加载 login.framework::SACLockScreenImmediate".to_owned(),
    })
}

/// 通过 AppleEvents 优雅注销当前 macOS GUI 会话。
pub(super) fn sign_out() -> Result<(), InfraError> {
    run_command_checked(
        "sign_out",
        "osascript",
        &["-e", r#"tell application "System Events" to log out"#],
    )
}

/// 优先通过 AppleEvents 优雅重启，必要时回落至 `shutdown -r now`。
pub(super) fn restart() -> Result<(), InfraError> {
    run_command_checked(
        "restart",
        "osascript",
        &["-e", r#"tell application "System Events" to restart"#],
    )
    .or_else(|_| run_command_checked("restart", "/sbin/shutdown", &["-r", "now"]))
}

/// 优先通过 AppleEvents 优雅关机，必要时回落至 `shutdown -h now`。
pub(super) fn shutdown() -> Result<(), InfraError> {
    run_command_checked(
        "shutdown",
        "osascript",
        &["-e", r#"tell application "System Events" to shut down"#],
    )
    .or_else(|_| run_command_checked("shutdown", "/sbin/shutdown", &["-h", "now"]))
}

/// 执行外部系统命令并检查退出码，失败时附带 stderr 摘要。
fn run_command_checked(
    action: &'static str,
    program: &str,
    args: &[&str],
) -> Result<(), InfraError> {
    let output =
        Command::new(program)
            .args(args)
            .output()
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("执行 {program} 失败：{err}"),
            })?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(InfraError::SystemControl {
            action,
            reason: format!(
                "执行 {program} 返回非零退出码（{}）：{}",
                output.status,
                stderr.trim()
            ),
        })
    }
}
