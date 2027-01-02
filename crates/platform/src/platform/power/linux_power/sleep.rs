//! Linux 解耦双层防休眠状态机、端口适配器与非 Linux 占位后端。
//!
//! 拆分自 `power/linux_power.rs`，确保 System bus (`login1`) 与 Session bus
//! (`ScreenSaver` / `gnome.SessionManager` / `PowerManagement`) 独立申请与释放，互不拖累。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_session_core::{AppError, ports::system::SleepInhibitPort};

#[cfg(target_os = "linux")]
use super::dbus_inhibit::ZbusDualLayerInhibitBackend;
use crate::error::InfraError;

/// 清理传入 D-Bus `Inhibit` 的可读原因字符串，空字符串时提供清晰默认值。
pub fn sanitize_linux_inhibit_reason(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .filter(|ch| !ch.is_control())
        .take(128)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "NNDesk remote desktop session active".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Session bus 桌面防息屏提供者枚举（按优先级探测回退）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SessionInhibitProvider {
    /// `org.freedesktop.ScreenSaver`（KDE / XFCE / 标准桌面环境）。
    FreeDesktopScreenSaver,
    /// `org.gnome.SessionManager`（GNOME / Ubuntu Desktop）。
    GnomeSessionManager,
    /// `org.freedesktop.PowerManagement.Inhibit`（MATE / 传统电源管理服务）。
    FreeDesktopPowerManagement,
}

/// 解耦双层防休眠当前激活状态快照，供监控与自动化测试独立核验两层互不拖累。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DualLayerInhibitStatus {
    pub system_bus_active: bool,
    pub session_bus_active: bool,
    pub session_provider: Option<SessionInhibitProvider>,
}

impl DualLayerInhibitStatus {
    /// 只要 System bus 或 Session bus 任一层生效，即判定当前处于防休眠保护状态。
    pub fn is_any_active(&self) -> bool {
        self.system_bus_active || self.session_bus_active
    }
}

/// Linux 解耦双层防休眠底层后端抽象：生产使用真实 `zbus` D-Bus 实现，测试注入确定性双层模拟桩。
pub trait LinuxSleepInhibitBackend: Send + Sync {
    /// 在 System bus 上通过 `org.freedesktop.login1.Manager.Inhibit("idle:sleep")` 申请锁文件描述符。
    fn acquire_system_inhibit(&self, reason: &str) -> Result<(), InfraError>;

    /// 关闭已持有的 System bus `login1` 抑制锁文件描述符。
    fn release_system_inhibit(&self) -> Result<(), InfraError>;

    /// 在 Session bus 上按优先级申请 `ScreenSaver` / `gnome.SessionManager` / `PowerManagement` 抑制 cookie。
    fn acquire_session_inhibit(&self, reason: &str) -> Result<SessionInhibitProvider, InfraError>;

    /// 释放已持有的 Session bus 抑制 cookie 并优雅关闭会话总线连接。
    fn release_session_inhibit(&self) -> Result<(), InfraError>;
}

/// Linux 解耦双层防休眠适配器（`SleepInhibitPort` 实现）：
/// System bus 与 Session bus 各自独立申请与释放，任何一层不可用均不拖累另一层。
pub struct LinuxSleepInhibitor {
    backend: Arc<dyn LinuxSleepInhibitBackend>,
    status: Mutex<DualLayerInhibitStatus>,
}

impl Default for LinuxSleepInhibitor {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxSleepInhibitor {
    /// 构造默认 Linux 双层防休眠适配器（Linux 使用真实 `zbus` 后端，非 Linux 返回不支持错误）。
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        let backend: Arc<dyn LinuxSleepInhibitBackend> =
            Arc::new(ZbusDualLayerInhibitBackend::new());
        #[cfg(not(target_os = "linux"))]
        let backend: Arc<dyn LinuxSleepInhibitBackend> = Arc::new(UnsupportedLinuxSleepBackend);
        Self::with_backend(backend)
    }

    /// 注入自定义双层后端（供跨平台离线单元测试验证解耦降级与 Drop 清理行为）。
    pub fn with_backend(backend: Arc<dyn LinuxSleepInhibitBackend>) -> Self {
        Self {
            backend,
            status: Mutex::new(DualLayerInhibitStatus::default()),
        }
    }

    /// 返回当前 System bus 与 Session bus 两层防休眠的独立激活快照。
    pub fn layer_status(&self) -> DualLayerInhibitStatus {
        self.status
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl SleepInhibitPort for LinuxSleepInhibitor {
    /// 独立启用或释放 System bus 与 Session bus 两层防休眠；启用时任一层成功即成功，双层均失败才报错。
    fn set_inhibited(&self, inhibited: bool, reason: &str) -> Result<(), AppError> {
        let mut status = self.status.lock().map_err(|_| {
            AppError::from(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "Linux 防休眠状态锁已中毒".to_owned(),
            })
        })?;

        if inhibited {
            let safe_reason = sanitize_linux_inhibit_reason(reason);
            let mut failures = Vec::new();

            if !status.system_bus_active {
                match self.backend.acquire_system_inhibit(&safe_reason) {
                    Ok(()) => status.system_bus_active = true,
                    Err(err) => failures.push(format!("System bus(login1) 失败：{err}")),
                }
            }

            if !status.session_bus_active {
                match self.backend.acquire_session_inhibit(&safe_reason) {
                    Ok(provider) => {
                        status.session_bus_active = true;
                        status.session_provider = Some(provider);
                    }
                    Err(err) => failures.push(format!("Session bus 失败：{err}")),
                }
            }

            if status.is_any_active() {
                if !failures.is_empty() {
                    tracing::warn!(
                        system_bus_active = status.system_bus_active,
                        session_bus_active = status.session_bus_active,
                        detail = %failures.join("；"),
                        "Linux 双层防休眠已部分生效，单层不可用未影响另一层运行"
                    );
                }
                return Ok(());
            }

            return Err(AppError::from(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: format!(
                    "Linux System/Session 双层防休眠均不可用：{}",
                    failures.join("；")
                ),
            }));
        }

        // 释放阶段：两层严格独立释放，单层失败绝不阻断另一层释放。
        let mut failures = Vec::new();
        if status.system_bus_active {
            match self.backend.release_system_inhibit() {
                Ok(()) => status.system_bus_active = false,
                Err(err) => failures.push(format!("释放 System bus(login1) 失败：{err}")),
            }
        }
        if status.session_bus_active {
            match self.backend.release_session_inhibit() {
                Ok(()) => {
                    status.session_bus_active = false;
                    status.session_provider = None;
                }
                Err(err) => failures.push(format!("释放 Session bus 失败：{err}")),
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::from(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: failures.join("；"),
            }))
        }
    }

    /// 返回当前是否至少有一层防休眠处于激活状态。
    fn is_inhibited(&self) -> bool {
        self.status
            .lock()
            .map(|guard| guard.is_any_active())
            .unwrap_or(false)
    }
}

impl Drop for LinuxSleepInhibitor {
    /// 销毁时自动释放全部活跃的 System/Session 防休眠锁，避免文件描述符或 D-Bus cookie 泄漏。
    fn drop(&mut self) {
        let _ = self.set_inhibited(false, "drop");
    }
}

/// 非 Linux 平台默认防休眠占位后端，显式返回不支持错误。
#[cfg(not(target_os = "linux"))]
struct UnsupportedLinuxSleepBackend;

#[cfg(not(target_os = "linux"))]
impl LinuxSleepInhibitBackend for UnsupportedLinuxSleepBackend {
    fn acquire_system_inhibit(&self, _reason: &str) -> Result<(), InfraError> {
        Err(InfraError::Unsupported {
            feature: "linux_sleep_inhibit",
            reason: "当前非 Linux 平台，不支持 login1 System bus 防休眠".to_owned(),
        })
    }

    fn release_system_inhibit(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn acquire_session_inhibit(&self, _reason: &str) -> Result<SessionInhibitProvider, InfraError> {
        Err(InfraError::Unsupported {
            feature: "linux_sleep_inhibit",
            reason: "当前非 Linux 平台，不支持 D-Bus Session bus 防息屏".to_owned(),
        })
    }

    fn release_session_inhibit(&self) -> Result<(), InfraError> {
        Ok(())
    }
}
