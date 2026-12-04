//! macOS 宿主机防休眠（IOKit `IOPMAssertion`）、锁屏（`login.framework` `SACLockScreenImmediate`）、
//! 默认音频输出静音（CoreAudio）与优雅电源控制适配。
//!
//! 设计取舍：
//! - 严禁假开关：`capabilities()` 如实上报 `supports_privacy_screen = false`、`supports_lock_input = false`、
//!   `supports_virtual_display = false`、`supports_ctrl_alt_del = false`；
//! - `MacSleepInhibitor` 在 `Drop` 时强制释放持有的 `IOPMAssertion` 句柄，防止进程异常退出后阻止系统息屏休眠；
//! - `MacPowerControl` 静音控制记住连接前的原始静音态并在 `Drop` 时还原，绝不造成宿主机永久静音。
//!
//! @author kongweiguang

use std::{collections::HashSet, fs, path::PathBuf, sync::Mutex};

use nndesk_application::{
    AppError,
    ports::system::{
        HostPlatformCapabilities, HostPowerControlPort, InstalledAppDescriptor,
        PlatformPermissionPort, RemotePowerAction, SleepInhibitPort,
    },
};

use crate::{
    error::InfraError,
    platform::{
        mac_service::MacPermissionChecker,
        win_apps::{MAX_DISCOVERED_APPS, infer_app_icon_key, validate_launch_path},
    },
};

/// macOS `IOPMAssertionCreateWithName` 禁止显示器空闲休眠断言类型名。
pub const MAC_ASSERTION_TYPE_DISPLAY_SLEEP: &str = "PreventUserIdleDisplaySleep";

/// macOS `IOPMAssertionCreateWithName` 禁止系统空闲休眠断言类型名。
pub const MAC_ASSERTION_TYPE_SYSTEM_SLEEP: &str = "PreventUserIdleSystemSleep";

/// Apple IOKit 对断言描述字符串的最大推荐长度（字节）。
const MAC_ASSERTION_REASON_MAX_LEN: usize = 128;

/// 构造 macOS 宿主机真实平台能力声明（杜绝假开关，缺失权限从 TCC 探针透传）。
pub fn mac_host_capabilities(missing_permissions: Vec<String>) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions,
    }
}

/// 清理并截断传入 IOKit `IOPMAssertionCreateWithName` 的原因文案（移除控制字符、空值兜底、上限 128 字符）。
pub fn sanitize_mac_assertion_reason(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAC_ASSERTION_REASON_MAX_LEN)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "NNDesk remote desktop session active".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// macOS 防息屏/防休眠内部断言状态。
#[derive(Default)]
struct MacSleepState {
    inhibited: bool,
    #[cfg(target_os = "macos")]
    display_assertion_id: Option<u32>,
    #[cfg(target_os = "macos")]
    system_assertion_id: Option<u32>,
}

/// 基于原生 macOS `IOKit` `IOPMAssertionCreateWithName` / `IOPMAssertionRelease` 的防休眠抑制器。
#[derive(Default)]
pub struct MacSleepInhibitor {
    state: Mutex<MacSleepState>,
}

impl MacSleepInhibitor {
    /// 构造默认 macOS 防休眠抑制器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl SleepInhibitPort for MacSleepInhibitor {
    /// 开启或关闭 macOS 防息屏与防休眠电源断言（严格幂等，重复调用不泄漏断言 ID）。
    fn set_inhibited(&self, inhibited: bool, reason: &str) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut state = self.state.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "mac_sleep_inhibit",
                    reason: "macOS 防休眠状态锁已中毒".to_owned(),
                })
            })?;
            if inhibited == state.inhibited {
                return Ok(());
            }
            if inhibited {
                let safe_reason = sanitize_mac_assertion_reason(reason);
                let display_id =
                    mac_impl::create_pm_assertion(MAC_ASSERTION_TYPE_DISPLAY_SLEEP, &safe_reason)
                        .map_err(AppError::from)?;
                match mac_impl::create_pm_assertion(MAC_ASSERTION_TYPE_SYSTEM_SLEEP, &safe_reason) {
                    Ok(system_id) => {
                        state.display_assertion_id = Some(display_id);
                        state.system_assertion_id = Some(system_id);
                        state.inhibited = true;
                        Ok(())
                    }
                    Err(err) => {
                        let _ = mac_impl::release_pm_assertion(display_id);
                        Err(AppError::from(err))
                    }
                }
            } else {
                let mut errors = Vec::new();
                if let Some(id) = state.display_assertion_id.take()
                    && let Err(err) = mac_impl::release_pm_assertion(id)
                {
                    errors.push(err.to_string());
                }
                if let Some(id) = state.system_assertion_id.take()
                    && let Err(err) = mac_impl::release_pm_assertion(id)
                {
                    errors.push(err.to_string());
                }
                state.inhibited = false;
                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(AppError::from(InfraError::SystemControl {
                        action: "mac_sleep_inhibit",
                        reason: errors.join("；"),
                    }))
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (
                &self.state,
                inhibited,
                sanitize_mac_assertion_reason(reason),
            );
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_sleep_inhibit",
                reason: "当前非 macOS 平台，不支持 IOKit IOPMAssertion 防休眠".to_owned(),
            }))
        }
    }

    /// 返回当前是否持有活跃的 macOS 防休眠断言。
    fn is_inhibited(&self) -> bool {
        self.state
            .lock()
            .map(|guard| guard.inhibited)
            .unwrap_or(false)
    }
}

impl Drop for MacSleepInhibitor {
    /// 销毁时自动释放所有持有的 `IOPMAssertion` 句柄，避免阻止 macOS 正常息屏休眠。
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Ok(mut state) = self.state.lock() {
                if let Some(id) = state.display_assertion_id.take() {
                    let _ = mac_impl::release_pm_assertion(id);
                }
                if let Some(id) = state.system_assertion_id.take() {
                    let _ = mac_impl::release_pm_assertion(id);
                }
                state.inhibited = false;
            }
        }
    }
}

/// 追踪 macOS 宿主机扬声器静音接管前的原始状态，供 `Drop` 时自动还原。
#[cfg(target_os = "macos")]
#[derive(Default)]
struct MacMuteState {
    original_muted: Option<bool>,
    active: bool,
}

/// macOS 宿主机电源与外放静音控制适配器。
#[derive(Default)]
pub struct MacPowerControl {
    permission_checker: MacPermissionChecker,
    #[cfg(target_os = "macos")]
    mute_state: Mutex<MacMuteState>,
}

impl MacPowerControl {
    /// 构造默认 macOS 电源与系统控制适配器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl HostPowerControlPort for MacPowerControl {
    /// 诚实上报 macOS 宿主机支持能力与实时缺失的 TCC 权限列表。
    fn capabilities(&self) -> HostPlatformCapabilities {
        let permissions = self.permission_checker.check_permissions();
        mac_host_capabilities(permissions.missing_permissions)
    }

    /// 执行锁屏、注销、重启或关机；对 macOS 不存在的 `SendCtrlAltDel` 明确返回不支持错误。
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        if matches!(action, RemotePowerAction::SendCtrlAltDel) {
            return Err(AppError::from(InfraError::Unsupported {
                feature: "send_ctrl_alt_del",
                reason: "macOS 不支持 Windows Ctrl+Alt+Del 安全注意序列".to_owned(),
            }));
        }
        #[cfg(target_os = "macos")]
        {
            match action {
                RemotePowerAction::LockScreen => mac_impl::lock_screen(),
                RemotePowerAction::SignOut => mac_impl::sign_out(),
                RemotePowerAction::Restart => mac_impl::restart(),
                RemotePowerAction::Shutdown => mac_impl::shutdown(),
                RemotePowerAction::SendCtrlAltDel => unreachable!(),
            }
            .map_err(AppError::from)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_power_action",
                reason: format!("当前非 macOS 平台，无法执行 macOS 电源动作 {action:?}"),
            }))
        }
    }

    /// macOS 无公开可靠的被控隐私黑屏 API，诚实拒绝而非假成功。
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "macOS 暂不支持被控端隐私黑屏保护".to_owned(),
        }))
    }

    /// macOS 无 Win32 `BlockInput` 等价安全物理输入锁定接口，诚实拒绝而非假成功。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "lock_remote_input",
            reason: "macOS 暂不支持系统级物理键鼠输入锁定".to_owned(),
        }))
    }

    /// 通过 CoreAudio 开关默认输出设备静音，并记录首次静音前的原始状态以便 `Drop` 自动恢复。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut state = self.mute_state.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "macOS 静音状态锁已中毒".to_owned(),
                })
            })?;
            if muted && state.active {
                return Ok(());
            }
            if !muted && !state.active {
                return Ok(());
            }
            let previous = mac_impl::set_default_output_muted(muted).map_err(AppError::from)?;
            if muted {
                if state.original_muted.is_none() {
                    state.original_muted = Some(previous);
                }
                state.active = true;
            } else {
                state.active = false;
                if state.original_muted == Some(false) {
                    state.original_muted = None;
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = muted;
            Err(AppError::from(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "当前非 macOS 平台，无法调用 CoreAudio 默认输出静音".to_owned(),
            }))
        }
    }

    /// 断开会话时恢复连接前的 macOS 默认音频输出静音态（未接管时幂等成功）。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let original = {
                let state = self.mute_state.lock().map_err(|_| {
                    AppError::from(InfraError::SystemControl {
                        action: "host_audio_mute",
                        reason: "macOS 静音状态锁已中毒".to_owned(),
                    })
                })?;
                state.original_muted
            };
            let Some(original_muted) = original else {
                return Ok(());
            };
            mac_impl::set_default_output_muted(original_muted).map_err(AppError::from)?;
            let mut state = self.mute_state.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "macOS 静音状态锁已中毒".to_owned(),
                })
            })?;
            state.original_muted = None;
            state.active = false;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(())
        }
    }

    /// 枚举 `/Applications` 与 `~/Applications` 下已安装的 `.app` 应用列表。
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = dirs::home_dir() {
            roots.push(home.join("Applications"));
        }
        let mut seen = HashSet::new();
        let mut apps = Vec::new();
        for root in roots {
            let Ok(entries) = fs::read_dir(root) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let is_app = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
                if !is_app {
                    continue;
                }
                let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Some(path_str) = path.to_str() else {
                    continue;
                };
                if seen.insert(name.to_ascii_lowercase()) {
                    apps.push(InstalledAppDescriptor {
                        name: name.to_owned(),
                        executable_path: path_str.to_owned(),
                        icon_key: infer_app_icon_key(name, path_str),
                    });
                }
            }
        }
        apps.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
        apps.truncate(MAX_DISCOVERED_APPS);
        Ok(apps)
    }

    /// 通过 macOS `open` 非阻塞启动目标 `.app` 或可执行程序。
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        let trimmed = validate_launch_path(executable_path).map_err(AppError::from)?;
        #[cfg(target_os = "macos")]
        {
            let mut cmd = std::process::Command::new("open");
            cmd.arg(trimmed);
            if !args.is_empty() {
                cmd.arg("--args").args(args);
            }
            cmd.spawn().map(|_| ()).map_err(|err| {
                AppError::from(InfraError::SystemControl {
                    action: "launch_remote_app",
                    reason: format!("macOS 启动应用 {name}（{trimmed}）失败：{err}"),
                })
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (name, trimmed, args);
            Err(AppError::from(InfraError::Unsupported {
                feature: "quick_launch",
                reason: "当前非 macOS 平台，无法调用 macOS open 启动应用".to_owned(),
            }))
        }
    }
}

impl Drop for MacPowerControl {
    /// 销毁时自动将默认音频输出恢复至连接前的原始静音态，防止宿主机永久静音。
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Ok(mut state) = self.mute_state.lock()
                && let Some(original) = state.original_muted.take()
            {
                let _ = mac_impl::set_default_output_muted(original);
                state.active = false;
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_impl {
    use std::{
        ffi::{CString, c_void},
        mem::size_of,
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

    const K_AUDIO_OBJECT_SYSTEM_OBJECT: u32 = 1;
    const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: u32 = u32::from_be_bytes(*b"dOut");
    const K_AUDIO_DEVICE_PROPERTY_MUTE: u32 = u32::from_be_bytes(*b"mute");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

    const LOGIN_FRAMEWORK_CANDIDATES: [&str; 2] = [
        "/System/Library/PrivateFrameworks/login.framework/Versions/Current/login",
        "/System/Library/PrivateFrameworks/login.framework/login",
    ];

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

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
        fn IOPMAssertionRelease(assertion_id: u32) -> i32;
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectHasProperty(object_id: u32, address: *const AudioObjectPropertyAddress)
        -> u8;
        fn AudioObjectIsPropertySettable(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            out_is_settable: *mut u8,
        ) -> i32;
        fn AudioObjectGetPropertyData(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_data_size: u32,
            qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> i32;
        fn AudioObjectSetPropertyData(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_data_size: u32,
            qualifier_data: *const c_void,
            in_data_size: u32,
            in_data: *const c_void,
        ) -> i32;
    }

    /// `CFStringRef` RAII 包装，保证离开作用域必然调用 `CFRelease`。
    struct OwnedCfString(CFStringRef);

    impl OwnedCfString {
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

    /// 创建指定类型的 IOKit 电源断言并返回断言 ID。
    pub(super) fn create_pm_assertion(
        assertion_type: &str,
        reason: &str,
    ) -> Result<u32, InfraError> {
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
                reason: format!(
                    "IOKit IOPMAssertionRelease({assertion_id}) 失败（IOReturn={status}）"
                ),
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

    /// 通过 CoreAudio 查询并设置默认输出设备的静音开关，返回变更前的原始静音状态。
    pub(super) fn set_default_output_muted(muted: bool) -> Result<bool, InfraError> {
        let device_id = default_output_device_id()?;
        let elements = [K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN, 1, 2];
        let mut applied_any = false;
        let mut previous_muted = false;
        let mut captured_previous = false;

        for element in elements {
            let addr = AudioObjectPropertyAddress {
                selector: K_AUDIO_DEVICE_PROPERTY_MUTE,
                scope: K_AUDIO_DEVICE_PROPERTY_SCOPE_OUTPUT,
                element,
            };
            // SAFETY: `device_id` 为有效音频设备 ID，`addr` 指向合法属性结构。
            if unsafe { AudioObjectHasProperty(device_id, &addr) } == 0 {
                continue;
            }
            let mut settable: u8 = 0;
            // SAFETY: 检查目标静音属性是否可写。
            let settable_rc =
                unsafe { AudioObjectIsPropertySettable(device_id, &addr, &mut settable) };
            if settable_rc != 0 || settable == 0 {
                continue;
            }

            if !captured_previous {
                let mut current: u32 = 0;
                let mut size = size_of::<u32>() as u32;
                // SAFETY: 读取当前 4 字节整型静音标志。
                let get_rc = unsafe {
                    AudioObjectGetPropertyData(
                        device_id,
                        &addr,
                        0,
                        ptr::null(),
                        &mut size,
                        (&mut current as *mut u32).cast::<c_void>(),
                    )
                };
                if get_rc == 0 {
                    previous_muted = current != 0;
                    captured_previous = true;
                }
            }

            let target: u32 = u32::from(muted);
            // SAFETY: 写入 4 字节整型静音标志（0=取消静音，1=静音）。
            let set_rc = unsafe {
                AudioObjectSetPropertyData(
                    device_id,
                    &addr,
                    0,
                    ptr::null(),
                    size_of::<u32>() as u32,
                    (&target as *const u32).cast::<c_void>(),
                )
            };
            if set_rc != 0 {
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: format!(
                        "CoreAudio 设置默认输出静音（element={element}, muted={muted}）失败（OSStatus={set_rc}）"
                    ),
                });
            }
            applied_any = true;
            // 若主通道（element 0）设置成功，直接完成，无需再逐声道重复写入。
            if element == K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN {
                break;
            }
        }

        if applied_any {
            Ok(previous_muted)
        } else {
            Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "当前 macOS 默认音频输出设备未暴露可写的 CoreAudio 静音属性".to_owned(),
            })
        }
    }

    /// 读取 macOS 系统默认音频输出设备 `AudioDeviceID`。
    fn default_output_device_id() -> Result<u32, InfraError> {
        let addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut device_id: u32 = 0;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: 向系统根音频对象查询默认输出设备 ID。
        let rc = unsafe {
            AudioObjectGetPropertyData(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut device_id as *mut u32).cast::<c_void>(),
            )
        };
        if rc != 0 || device_id == 0 {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: format!(
                    "获取 macOS 默认音频输出设备失败（OSStatus={rc}, device_id={device_id}）"
                ),
            });
        }
        Ok(device_id)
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
}
