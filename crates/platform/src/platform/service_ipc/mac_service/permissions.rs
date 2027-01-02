//! macOS TCC 系统权限（屏幕录制/辅助功能）三态防重弹状态机、系统设置深链接与原生探针适配器。
//!
//! 设计取舍：
//! - `check_permissions()` 仅执行非阻塞预检，绝不私自弹窗；
//! - `request_missing_permissions()` 受三态状态机约束，每项缺失权限单次生命周期最多弹窗一次。
//!
//! @author kongweiguang

use std::sync::Mutex;

use crate::error::InfraError;
use nndesk_session_core::{
    AppError,
    ports::system::{PermissionStatus, PlatformPermissionPort, PlatformPermissionState},
};

#[cfg(target_os = "macos")]
use crate::error::InfraError;

/// macOS 系统设置 - 屏幕录制权限面板深链接。
pub const MAC_SETTINGS_SCREEN_CAPTURE_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";

/// macOS 系统设置 - 辅助功能（键鼠注入）权限面板深链接。
pub const MAC_SETTINGS_ACCESSIBILITY_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// macOS 系统设置 - 系统音频录制（macOS 14.2+ CoreAudio Process Tap）权限面板深链接。
pub const MAC_SETTINGS_AUDIO_CAPTURE_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture";

/// macOS 系统设置 - 麦克风权限面板深链接。
pub const MAC_SETTINGS_AUDIO_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";

/// macOS 系统设置 - 隐私与安全性总览面板深链接。
pub const MAC_SETTINGS_PRIVACY_ROOT_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy";

/// 根据权限标识返回对应的 macOS 系统设置 URL（支持标准键名与常见别名）。
pub fn mac_permission_settings_url(permission: &str) -> &'static str {
    match permission.trim().to_ascii_lowercase().as_str() {
        "screen_capture" | "screen_recording" | "screen" | "screencapture" => {
            MAC_SETTINGS_SCREEN_CAPTURE_URL
        }
        "input_injection" | "accessibility" | "input" | "ax" => MAC_SETTINGS_ACCESSIBILITY_URL,
        "audio_capture" | "system_audio" | "audio" => MAC_SETTINGS_AUDIO_CAPTURE_URL,
        "microphone" | "mic" => MAC_SETTINGS_AUDIO_URL,
        _ => MAC_SETTINGS_PRIVACY_ROOT_URL,
    }
}

/// macOS TCC 权限三态防重弹状态：防止未授权时重复触发系统弹窗。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum TccPromptState {
    /// 尚未检测通过且未曾在本进程生命周期内主动弹窗申请。
    #[default]
    NotPrompted,
    /// 已主动触发过系统弹窗（或权限在运行期间被用户撤销），等待用户到系统设置手动授权，不再重复弹窗。
    PromptedAwaitingUser,
    /// 系统 TCC 已明确放行授权。
    Granted,
}

impl TccPromptState {
    /// 将内部三态映射为应用层统一的 `PermissionStatus`。
    pub fn as_permission_status(self) -> PermissionStatus {
        match self {
            Self::Granted => PermissionStatus::Granted,
            Self::NotPrompted => PermissionStatus::NotDetermined,
            Self::PromptedAwaitingUser => PermissionStatus::Denied,
        }
    }
}

/// macOS TCC（屏幕录制 + 辅助功能）三态防重弹状态机，纯内存实现以便跨平台单测全覆盖。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TccPromptTracker {
    screen_capture: TccPromptState,
    accessibility: TccPromptState,
}

impl TccPromptTracker {
    /// 创建初始为 `NotPrompted` 的 TCC 状态机。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用最新非阻塞探针结果同步状态机：
    /// - 探针返回已授权时推进到 `Granted`；
    /// - 探针返回未授权且此前已授权（运行期被撤销）时切至 `PromptedAwaitingUser`，避免反复弹窗。
    pub fn reconcile(&mut self, screen_granted: bool, accessibility_granted: bool) {
        self.screen_capture = reconcile_single_tcc_state(self.screen_capture, screen_granted);
        self.accessibility = reconcile_single_tcc_state(self.accessibility, accessibility_granted);
    }

    /// 返回当前屏幕录制权限三态。
    pub fn screen_capture_state(&self) -> TccPromptState {
        self.screen_capture
    }

    /// 返回当前辅助功能权限三态。
    pub fn accessibility_state(&self) -> TccPromptState {
        self.accessibility
    }

    /// 判断当前是否允许触发一次屏幕录制系统授权弹窗（仅 `NotPrompted` 允许）。
    pub fn should_prompt_screen_capture(&self) -> bool {
        self.screen_capture == TccPromptState::NotPrompted
    }

    /// 判断当前是否允许触发一次辅助功能系统授权弹窗（仅 `NotPrompted` 允许）。
    pub fn should_prompt_accessibility(&self) -> bool {
        self.accessibility == TccPromptState::NotPrompted
    }

    /// 标记屏幕录制已执行过系统授权申请；若尚未被系统立即放行则进入 `PromptedAwaitingUser`。
    pub fn mark_screen_capture_prompted(&mut self, granted_immediately: bool) {
        self.screen_capture = if granted_immediately {
            TccPromptState::Granted
        } else {
            TccPromptState::PromptedAwaitingUser
        };
    }

    /// 标记辅助功能已执行过系统授权申请；若尚未被系统立即放行则进入 `PromptedAwaitingUser`。
    pub fn mark_accessibility_prompted(&mut self, granted_immediately: bool) {
        self.accessibility = if granted_immediately {
            TccPromptState::Granted
        } else {
            TccPromptState::PromptedAwaitingUser
        };
    }

    /// 将当前三态快照转换为应用层 `PlatformPermissionState`（附带缺失项列表与中文引导文案）。
    pub fn to_permission_state(&self) -> PlatformPermissionState {
        let screen_status = self.screen_capture.as_permission_status();
        let input_status = self.accessibility.as_permission_status();
        // macOS ScreenCaptureKit 系统音频复用屏幕录制授权，不再额外阻断被控端就绪态。
        let audio_status = screen_status;

        let mut missing_permissions = Vec::new();
        let mut hints = Vec::new();
        if screen_status != PermissionStatus::Granted {
            missing_permissions.push("screen_capture".to_owned());
            hints.push("屏幕录制（隐私与安全性 -> 屏幕录制）");
        }
        if input_status != PermissionStatus::Granted {
            missing_permissions.push("input_injection".to_owned());
            hints.push("辅助功能（隐私与安全性 -> 辅助功能）");
        }

        let guidance = if hints.is_empty() {
            None
        } else {
            Some(format!(
                "请在 macOS「系统设置」中为 NNDesk 开启{}权限，勾选后若未立即生效请重新启动应用。若覆盖或应用内更新后仍显示已勾选却无法生效，请先在列表中移除旧的 nnDesk 条目，重新添加当前版本并重启应用。",
                hints.join("、")
            ))
        };

        PlatformPermissionState {
            screen_capture: screen_status,
            input_injection: input_status,
            audio_capture: audio_status,
            missing_permissions,
            guidance,
        }
    }
}

/// 单项 TCC 状态同步规则：授权即转 `Granted`；未授权时保留 `NotPrompted` 或将已被撤销的 `Granted` 降为 `PromptedAwaitingUser`。
fn reconcile_single_tcc_state(current: TccPromptState, granted: bool) -> TccPromptState {
    if granted {
        TccPromptState::Granted
    } else {
        match current {
            TccPromptState::NotPrompted => TccPromptState::NotPrompted,
            TccPromptState::PromptedAwaitingUser | TccPromptState::Granted => {
                TccPromptState::PromptedAwaitingUser
            }
        }
    }
}

/// macOS TCC 权限探针适配器：结合原生 CoreGraphics/ApplicationServices API 与三态防重弹状态机。
#[derive(Default)]
pub struct MacPermissionChecker {
    tracker: Mutex<TccPromptTracker>,
}

impl MacPermissionChecker {
    /// 构造默认 macOS 权限检测器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl PlatformPermissionPort for MacPermissionChecker {
    /// 非阻塞检测当前进程在 macOS TCC 下的屏幕录制与辅助功能授权状态。
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(target_os = "macos")]
        {
            let screen_ok = mac_tcc::preflight_screen_capture();
            let ax_ok = mac_tcc::is_accessibility_trusted();
            if let Ok(mut tracker) = self.tracker.lock() {
                tracker.reconcile(screen_ok, ax_ok);
                tracker.to_permission_state()
            } else {
                let mut fallback = TccPromptTracker::new();
                fallback.reconcile(screen_ok, ax_ok);
                fallback.to_permission_state()
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = &self.tracker;
            PlatformPermissionState {
                screen_capture: PermissionStatus::Unsupported,
                input_injection: PermissionStatus::Unsupported,
                audio_capture: PermissionStatus::Unsupported,
                missing_permissions: Vec::new(),
                guidance: Some("当前非 macOS 平台，macOS TCC 权限探针不适用".to_owned()),
            }
        }
    }

    /// 依据三态状态机按需申请缺失权限：每项权限最多触发一次系统弹窗，避免重复弹窗骚扰。
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut tracker = self.tracker.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "mac_permission_request",
                    reason: "macOS TCC 权限状态锁已中毒".to_owned(),
                })
            })?;
            tracker.reconcile(
                mac_tcc::preflight_screen_capture(),
                mac_tcc::is_accessibility_trusted(),
            );
            if tracker.should_prompt_screen_capture() {
                let granted = mac_tcc::request_screen_capture();
                tracker.mark_screen_capture_prompted(granted);
            }
            if tracker.should_prompt_accessibility() {
                let granted = mac_tcc::request_accessibility_with_prompt();
                tracker.mark_accessibility_prompted(granted);
            }
            Ok(tracker.to_permission_state())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_tcc_permissions",
                reason: "当前非 macOS 平台，无法触发 macOS TCC 权限申请".to_owned(),
            }))
        }
    }

    /// 打开对应权限的 macOS「系统设置」隐私子面板。
    fn open_permission_settings(&self, permission: &str) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let url = mac_permission_settings_url(permission);
            let status = std::process::Command::new("open")
                .arg(url)
                .status()
                .map_err(|err| {
                    AppError::from(InfraError::SystemControl {
                        action: "open_permission_settings",
                        reason: format!("启动 macOS 系统设置（{url}）失败：{err}"),
                    })
                })?;
            if status.success() {
                Ok(())
            } else {
                Err(AppError::from(InfraError::SystemControl {
                    action: "open_permission_settings",
                    reason: format!("打开 macOS 系统设置（{url}）返回非零退出码：{status}"),
                }))
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = mac_permission_settings_url(permission);
            Err(AppError::from(InfraError::Unsupported {
                feature: "open_permission_settings",
                reason: "当前非 macOS 平台，无法打开 macOS 系统设置".to_owned(),
            }))
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_tcc {
    use std::{ffi::c_void, ptr};

    type CFAllocatorRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CFTypeRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: CFStringRef;
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFBooleanRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFRelease(cf: CFTypeRef);
    }

    /// 非阻塞检查 macOS 屏幕录制权限，不会触发系统弹窗。
    pub(super) fn preflight_screen_capture() -> bool {
        // SAFETY: `CGPreflightScreenCaptureAccess` 为无参数 CoreGraphics 只读探针函数。
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    /// 触发一次 macOS 屏幕录制系统授权请求。
    pub(super) fn request_screen_capture() -> bool {
        // SAFETY: `CGRequestScreenCaptureAccess` 为无参数 CoreGraphics 标准 API。
        unsafe { CGRequestScreenCaptureAccess() }
    }

    /// 非阻塞检查 macOS 辅助功能（键鼠注入）权限，不会触发系统弹窗。
    pub(super) fn is_accessibility_trusted() -> bool {
        // SAFETY: `AXIsProcessTrusted` 为无参数 ApplicationServices 只读探针函数。
        unsafe { AXIsProcessTrusted() }
    }

    /// 通过 `AXIsProcessTrustedWithOptions({ kAXTrustedCheckOptionPrompt: kCFBooleanTrue })` 触发一次辅助功能授权引导。
    pub(super) fn request_accessibility_with_prompt() -> bool {
        // SAFETY: 构造单键值对 CFDictionary 并在函数返回前配对调用 `CFRelease`。
        unsafe {
            let keys = [kAXTrustedCheckOptionPrompt];
            let values = [kCFBooleanTrue];
            let options = CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            );
            if options.is_null() {
                return AXIsProcessTrusted();
            }
            let trusted = AXIsProcessTrustedWithOptions(options);
            CFRelease(options);
            trusted
        }
    }
}
