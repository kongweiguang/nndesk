//! Windows 零闪烁防窥保护幕、30 次/秒防抢层限频、`MonitorPowerOff` 真断信号熄屏与物理 `Ctrl+Alt+P` 紧急退出模块。
//!
//! 职责拆离：
//! - 纯逻辑热键/限频/恢复状态判定拆离至 `policy.rs`；
//! - `PrivacyTakeover` 虚拟屏接管与释放事务拆离至 `takeover.rs`。
//!
//! @author kongweiguang

mod policy;
mod takeover;

pub use policy::{
    EmergencyPrivacyExitOutcome, LLKHF_INJECTED_FLAG, MAX_TOPMOST_RAISES_PER_SECOND,
    PRIVACY_CURTAIN_NOTICE_TEXT, PRIVACY_EMERGENCY_EXIT_HINT_TEXT, PhysicalDisplayRecovery,
    PhysicalEmergencyHotkeyTracker, TopmostRaiseLimiter, VK_CONTROL_CODE, VK_LCONTROL_CODE,
    VK_LMENU_CODE, VK_MENU_CODE, VK_P_CODE, VK_RCONTROL_CODE, VK_RMENU_CODE,
    advance_physical_display_release_state, can_disarm_ccd_watchdog,
    classify_physical_display_recovery, execute_emergency_privacy_exit_sequence,
    release_takeover_with,
};
pub(crate) use takeover::{acquire_privacy_takeover_on_port, release_privacy_takeover_on_port};

use std::sync::{Arc, Mutex, OnceLock};
#[cfg(windows)]
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use nndesk_proto::PrivacyScreenMode;

use crate::{
    error::InfraError,
    paths::DataDirLayout,
    platform::virtual_display::{SystemVirtualDisplayPort, virtual_display_state_path},
};

/// 物理紧急退出发生时的回调类型。
pub type EmergencyPrivacyExitCallback = Arc<dyn Fn() + Send + Sync + 'static>;

static EMERGENCY_CALLBACK: OnceLock<Mutex<Option<EmergencyPrivacyExitCallback>>> = OnceLock::new();
static PRIVACY_VDD_PORT: OnceLock<Mutex<Option<Arc<SystemVirtualDisplayPort>>>> = OnceLock::new();
#[cfg(windows)]
static PRIVACY_TAKEOVER_ACTIVE: AtomicBool = AtomicBool::new(false);
/// 独立于用户态接管句柄的持久标记：接管已释放但尚未经实时拓扑确认物理屏在线。
#[cfg(windows)]
static PHYSICAL_DISPLAY_RELEASE_PENDING: AtomicBool = AtomicBool::new(false);

/// 返回真熄屏虚拟屏接管当前是否仍登记为活跃（含部分失败待恢复）。
#[cfg(windows)]
pub(crate) fn is_privacy_takeover_active() -> bool {
    PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire)
}

/// 注册或替换物理 `Ctrl+Alt+P` 紧急退出后的上层同步回调。
pub fn register_privacy_emergency_exit_callback(cb: Option<EmergencyPrivacyExitCallback>) {
    if let Ok(mut guard) = EMERGENCY_CALLBACK.get_or_init(|| Mutex::new(None)).lock() {
        *guard = cb;
    }
}

/// 绑定共享的 `SystemVirtualDisplayPort` 实例供 `MonitorPowerOff` 真熄屏协同管理槽位所有权。
pub fn bind_privacy_virtual_display_port(port: Option<Arc<SystemVirtualDisplayPort>>) {
    if let Ok(mut guard) = PRIVACY_VDD_PORT.get_or_init(|| Mutex::new(None)).lock() {
        *guard = port;
    }
}

/// 获取或按默认数据目录懒初始化供防窥真熄屏共享的 `SystemVirtualDisplayPort`。
pub(crate) fn resolve_privacy_virtual_display_port() -> Arc<SystemVirtualDisplayPort> {
    let slot = PRIVACY_VDD_PORT.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        if let Some(ref existing) = *guard {
            return Arc::clone(existing);
        }
        let created = match DataDirLayout::resolve_default() {
            Ok(layout) => Arc::new(SystemVirtualDisplayPort::with_state_file(
                virtual_display_state_path(layout.root()),
            )),
            Err(_) => Arc::new(SystemVirtualDisplayPort::new()),
        };
        *guard = Some(Arc::clone(&created));
        return created;
    }
    Arc::new(SystemVirtualDisplayPort::new())
}

/// 读取当前已注册的物理 `Ctrl+Alt+P` 紧急退出上层回调副本。
#[cfg(windows)]
pub(crate) fn current_emergency_callback() -> Option<EmergencyPrivacyExitCallback> {
    EMERGENCY_CALLBACK
        .get()
        .and_then(|s| s.lock().ok().and_then(|g| g.clone()))
}

/// `MonitorPowerOff` 优先通过 `PrivacyTakeover` 真断信号熄屏，无驱动/非提权时回退黑幕并隐藏物理光标。
///
/// 返回本次真实生效模式（回退时明确返回 `BlackoutCurtain`）；离开真熄屏时若确认恢复失败则保留接管与看门狗。
#[cfg(windows)]
pub(crate) fn apply_true_power_off_or_cursor_fallback(
    target: PrivacyScreenMode,
) -> Result<PrivacyScreenMode, InfraError> {
    use crate::platform::{
        state_watchdog::{
            WatchdogGuardReason, arm_global_state_watchdog, disarm_global_state_watchdog,
        },
        virtual_display_win::{capture_host_topology_snapshot, has_usable_windows_virtual_display},
        win_privacy_curtain_wnd::set_windows_system_cursor_hidden,
    };

    if target == PrivacyScreenMode::Off {
        release_true_power_off_and_cursor()?;
        return Ok(PrivacyScreenMode::Off);
    }
    if target == PrivacyScreenMode::MonitorPowerOff && has_usable_windows_virtual_display() {
        if PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire) {
            return Ok(PrivacyScreenMode::MonitorPowerOff);
        }
        let (w, h, hz) = capture_host_topology_snapshot()
            .ok()
            .and_then(|s| {
                let valid = |e: &crate::platform::virtual_display::DisplayTopologyEntry| {
                    e.active && e.width >= 640 && e.height >= 480
                };
                s.entries
                    .iter()
                    .find(|e| e.primary && valid(e))
                    .or_else(|| s.entries.iter().find(|e| valid(e)))
                    .map(|p| (p.width, p.height, p.refresh_hz.clamp(30, 240)))
            })
            .unwrap_or((1920, 1080, 60));
        arm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff)?;
        let port = resolve_privacy_virtual_display_port();
        match port.acquire_privacy_takeover(w, h, hz) {
            Ok(_) => {
                PRIVACY_TAKEOVER_ACTIVE.store(true, Ordering::Release);
                if !set_windows_system_cursor_hidden(false) {
                    return Err(InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: "真熄屏启用后恢复物理光标失败，保留恢复责任等待重试".to_owned(),
                    });
                }
                disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden)?;
                return Ok(PrivacyScreenMode::MonitorPowerOff);
            }
            Err(err) => {
                let residue = port.privacy_takeover_residue().unwrap_or(true);
                if residue {
                    PRIVACY_TAKEOVER_ACTIVE.store(true, Ordering::Release);
                    return Err(InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: format!("防窥真熄屏接管部分失败，已保留恢复责任：{err}"),
                    });
                }
                disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff)?;
            }
        }
    } else if PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire)
        || PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire)
    {
        release_true_power_off_and_cursor()?;
    }

    arm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden)?;
    if !set_windows_system_cursor_hidden(true) {
        let reason =
            match disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden) {
                Ok(()) => "隐藏系统物理光标失败，已回退看门狗保护".to_owned(),
                Err(err) => format!("隐藏系统物理光标失败，且解除看门狗保护失败：{err}"),
            };
        return Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason,
        });
    }
    Ok(PrivacyScreenMode::BlackoutCurtain)
}

/// 分项资源恢复结果：供统一生命周期账本逐项确认，绝不允许部分失败时整包误清。
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct PrivacyReleaseReport {
    pub takeover_released: Result<(), InfraError>,
    pub physical_display: PhysicalDisplayRecovery,
    pub cursor_restored: Result<(), InfraError>,
    pub ccd_watchdog_disarmed: bool,
    pub cursor_watchdog_disarmed: bool,
}

#[cfg(windows)]
impl PrivacyReleaseReport {
    /// 聚合成单个调用结果，同时保留分项状态供账本确认。
    pub(crate) fn combined(&self) -> Result<(), InfraError> {
        let mut failures = Vec::new();
        if let Err(err) = &self.takeover_released {
            failures.push(err.to_string());
        }
        if !self.physical_display.is_confirmed() {
            match &self.physical_display {
                PhysicalDisplayRecovery::PendingConfirmation(reason)
                | PhysicalDisplayRecovery::Failed(reason) => failures.push(reason.clone()),
                PhysicalDisplayRecovery::ConfirmedOnline => {}
            }
        }
        if let Err(err) = &self.cursor_restored {
            failures.push(err.to_string());
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: failures.join("；"),
            })
        }
    }
}

/// 幂等释放防窥真熄屏接管与物理光标，并返回逐项可验证恢复结果。
///
/// 设计约束：只有确认解除成功的资源才允许清除对应看门狗；失败保留恢复句柄/会话供重试。
#[cfg(windows)]
pub(crate) fn release_true_power_off_and_cursor_detailed() -> PrivacyReleaseReport {
    use crate::platform::{
        state_watchdog::{WatchdogGuardReason, disarm_global_state_watchdog},
        win_privacy_curtain_wnd::set_windows_system_cursor_hidden,
    };
    let was_takeover_active = PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire);
    let was_release_pending = PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire);
    let takeover_failed = release_takeover_with(&PRIVACY_TAKEOVER_ACTIVE, || {
        resolve_privacy_virtual_display_port()
            .release_privacy_takeover()
            .map_err(|err| InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("释放防窥真熄屏接管失败：{err}"),
            })
    });
    let (takeover_released, physical_display, ccd_watchdog_disarmed) = match takeover_failed {
        Ok(()) if !was_takeover_active && !was_release_pending => {
            match disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff) {
                Ok(()) => (Ok(()), PhysicalDisplayRecovery::ConfirmedOnline, true),
                Err(err) => (Err(err), PhysicalDisplayRecovery::ConfirmedOnline, false),
            }
        }
        Ok(()) => {
            // 只要本轮或历史轮次真正释放过接管，就必须先持久标记待确认再读真实拓扑：
            // 连续两轮释放成功但拓扑尚未确认时，第二轮也绝不允许直接撤 CCD watchdog。
            if was_takeover_active {
                PHYSICAL_DISPLAY_RELEASE_PENDING.store(true, Ordering::Release);
            }
            let recovery = confirm_physical_display_recovery_now();
            let pending = PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire);
            if can_disarm_ccd_watchdog(pending, &recovery) {
                match disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff) {
                    Ok(()) => (Ok(()), recovery, true),
                    Err(err) => (Err(err), recovery, false),
                }
            } else {
                (Ok(()), recovery, false)
            }
        }
        Err(err) => {
            let reason = format!("释放防窥真熄屏接管失败，物理屏未能确认在线：{err}");
            (Err(err), PhysicalDisplayRecovery::Failed(reason), false)
        }
    };
    let cursor_restored = if set_windows_system_cursor_hidden(false) {
        match disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden) {
            Ok(()) => (Ok(()), true),
            Err(err) => (Err(err), false),
        }
    } else {
        (
            Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "恢复系统物理光标失败（保留 Magnification 会话与看门狗等待重试）"
                    .to_owned(),
            }),
            false,
        )
    };
    PrivacyReleaseReport {
        takeover_released,
        physical_display,
        cursor_restored: cursor_restored.0,
        ccd_watchdog_disarmed,
        cursor_watchdog_disarmed: cursor_restored.1,
    }
}

/// 幂等释放防窥真熄屏接管虚拟屏并恢复物理光标与看门狗标记。
#[cfg(windows)]
pub(crate) fn release_true_power_off_and_cursor() -> Result<(), InfraError> {
    release_true_power_off_and_cursor_detailed().combined()
}

/// 读取实时拓扑并确认物理屏恢复状态；读取失败归为待确认，绝不误判在线。
#[cfg(windows)]
fn confirm_physical_display_recovery_now() -> PhysicalDisplayRecovery {
    let mut pending = PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire);
    let recovery = match crate::platform::virtual_display_win::capture_host_topology_snapshot() {
        Ok(snapshot) => advance_physical_display_release_state(&mut pending, Ok(&snapshot)),
        Err(err) => {
            let reason = err.to_string();
            advance_physical_display_release_state(&mut pending, Err(reason.as_str()))
        }
    };
    if !pending {
        PHYSICAL_DISPLAY_RELEASE_PENDING.store(false, Ordering::Release);
    }
    recovery
}

/// 同步释放 `PrivacyTakeover` 真熄屏并有界等待确认物理显示器已重新点亮在线（最长 3 秒）。
/// 只有确认在线才解除 `WindowsCcdDisplayOff` watchdog；零物理屏或读取失败一律保持待确认。
#[cfg(windows)]
pub(crate) fn relight_and_confirm_physical_display_online() -> PhysicalDisplayRecovery {
    use crate::platform::{
        state_watchdog::{WatchdogGuardReason, disarm_global_state_watchdog},
        virtual_display_ccd_restore::restore_windows_ccd_with_three_tier_fallback,
    };

    let was_takeover = PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire);
    let mut release_failure = None;
    if was_takeover {
        PHYSICAL_DISPLAY_RELEASE_PENDING.store(true, Ordering::Release);
        if let Err(err) = release_takeover_with(&PRIVACY_TAKEOVER_ACTIVE, || {
            resolve_privacy_virtual_display_port()
                .release_privacy_takeover()
                .map_err(|err| InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: format!("紧急退出释放防窥真熄屏接管失败：{err}"),
                })
        }) {
            release_failure = Some(err.to_string());
            let _ = restore_windows_ccd_with_three_tier_fallback(None, &[]);
        }
    } else if PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire) {
        PHYSICAL_DISPLAY_RELEASE_PENDING.store(true, Ordering::Release);
    }

    if let Some(reason) = release_failure {
        let _ = restore_windows_ccd_with_three_tier_fallback(None, &[]);
        return PhysicalDisplayRecovery::Failed(reason);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut retried_three_tier = !was_takeover;
    loop {
        let recovery = confirm_physical_display_recovery_now();
        let pending = PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire);
        if can_disarm_ccd_watchdog(pending, &recovery) {
            if let Err(err) =
                disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff)
            {
                return PhysicalDisplayRecovery::PendingConfirmation(format!(
                    "物理屏已在线但解除 CCD 看门狗失败：{err}"
                ));
            }
            return PhysicalDisplayRecovery::ConfirmedOnline;
        }
        if !retried_three_tier {
            retried_three_tier = true;
            let _ = restore_windows_ccd_with_three_tier_fallback(None, &[]);
        }
        if Instant::now() >= deadline {
            return recovery;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 应用指定的 Windows 隐私防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff`）。
pub fn set_windows_privacy_mode(mode: PrivacyScreenMode) -> Result<(), InfraError> {
    #[cfg(windows)]
    return crate::platform::win_privacy_curtain_gui::set_mode(mode);
    #[cfg(not(windows))]
    {
        let _ = (mode, resolve_privacy_virtual_display_port);
        Err(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "当前非 Windows 平台".to_owned(),
        })
    }
}

/// 带显式安全命令票据的 Windows 隐私模式入口，票据随 GUI 队列传递并在 OS 副作用前复核。
pub fn set_windows_privacy_mode_with_ticket(
    mode: PrivacyScreenMode,
    ticket: &nndesk_session_core::SecurityCommandTicket,
) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        crate::platform::win_privacy_curtain_gui::set_mode_with_ticket(mode, ticket.clone())
    }
    #[cfg(not(windows))]
    {
        let _ = (mode, ticket);
        Err(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "当前非 Windows 平台".to_owned(),
        })
    }
}

/// 查询底层防窥幕布运行时当前实际生效的模式。
pub fn current_windows_privacy_mode() -> PrivacyScreenMode {
    #[cfg(windows)]
    return crate::platform::win_privacy_curtain_gui::active_mode();
    #[cfg(not(windows))]
    PrivacyScreenMode::Off
}

/// 主动关闭并回收隐私防窥后台 GUI 线程及任何防窥接管虚拟屏。
pub fn shutdown_windows_privacy_curtain() {
    #[cfg(windows)]
    crate::platform::win_privacy_curtain_gui::shutdown();
}

/// 按真实资源账本兜底清理 Windows 隐私屏与物理输入锁（忽略任何会话布尔标记）。
pub fn reconcile_windows_privacy_resources_for_exit() -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        let mut result =
            crate::platform::win_privacy_curtain_gui::reconcile_privacy_resources_for_exit();
        if let Err(err) = crate::platform::physical_input_lock::retry_global_physical_input_unlock()
            && result.is_ok()
        {
            result = Err(err);
        }
        result
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

/// 查询 Windows 隐私屏是否仍处于待恢复/失败状态。
pub fn windows_privacy_recovery_pending() -> bool {
    #[cfg(windows)]
    {
        crate::platform::win_privacy_curtain_gui::privacy_recovery_pending()
    }
    #[cfg(not(windows))]
    {
        false
    }
}
