//! macOS 防息屏/防休眠（IOKit `IOPMAssertion`）抑制器。
//!
//! 设计取舍：`MacSleepInhibitor` 在 `Drop` 时强制释放持有的断言句柄，防止进程异常退出后
//! 长期阻止系统息屏休眠；`set_inhibited` 严格幂等，重复调用不泄漏断言 ID。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_session_core::{AppError, ports::system::SleepInhibitPort};

use crate::error::InfraError;
#[cfg(target_os = "macos")]
use crate::platform::mac_power::native as mac_impl;

/// macOS `IOPMAssertionCreateWithName` 禁止显示器空闲休眠断言类型名。
pub const MAC_ASSERTION_TYPE_DISPLAY_SLEEP: &str = "PreventUserIdleDisplaySleep";

/// macOS `IOPMAssertionCreateWithName` 禁止系统空闲休眠断言类型名。
pub const MAC_ASSERTION_TYPE_SYSTEM_SLEEP: &str = "PreventUserIdleSystemSleep";

/// Apple IOKit 对断言描述字符串的最大推荐长度（字节）。
const MAC_ASSERTION_REASON_MAX_LEN: usize = 128;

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
    #[cfg(target_os = "macos")]
    user_activity_assertion_id: Option<u32>,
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
                // 仅 `PreventUserIdleDisplaySleep` 不会点亮已熄屏的显示器；入站连接开启防休眠时同步调用
                // `IOPMAssertionDeclareUserActivity` 立即主动唤醒息屏 macOS 显示器。
                let wake_id = mac_impl::declare_user_activity(&safe_reason).ok();
                let display_id =
                    mac_impl::create_pm_assertion(MAC_ASSERTION_TYPE_DISPLAY_SLEEP, &safe_reason)
                        .map_err(|err| {
                        if let Some(id) = wake_id {
                            let _ = mac_impl::release_pm_assertion(id);
                        }
                        AppError::from(err)
                    })?;
                match mac_impl::create_pm_assertion(MAC_ASSERTION_TYPE_SYSTEM_SLEEP, &safe_reason) {
                    Ok(system_id) => {
                        state.display_assertion_id = Some(display_id);
                        state.system_assertion_id = Some(system_id);
                        state.user_activity_assertion_id = wake_id;
                        state.inhibited = true;
                        Ok(())
                    }
                    Err(err) => {
                        let _ = mac_impl::release_pm_assertion(display_id);
                        if let Some(id) = wake_id {
                            let _ = mac_impl::release_pm_assertion(id);
                        }
                        Err(AppError::from(err))
                    }
                }
            } else {
                let mut errors = Vec::new();
                if let Some(id) = state.user_activity_assertion_id.take() {
                    let _ = mac_impl::release_pm_assertion(id);
                }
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
                if let Some(id) = state.user_activity_assertion_id.take() {
                    let _ = mac_impl::release_pm_assertion(id);
                }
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
