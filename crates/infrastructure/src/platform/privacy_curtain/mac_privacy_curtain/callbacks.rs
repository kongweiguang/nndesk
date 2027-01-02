//! macOS 物理 `⌃⌥P` 紧急退出、Gamma 降级通知、状态槽绑定与 Objective-C C ABI 回调桥接。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::Ordering,
};

use nndesk_domain::PrivacyScreenMode;

#[cfg(target_os = "macos")]
use crate::platform::state_watchdog::{
    WatchdogGuardReason, arm_global_state_watchdog, disarm_global_state_watchdog,
};

use super::{
    MAC_ACTIVE_PRIVACY_MODE, MAC_BOUND_MODE_SLOTS, MAC_EMERGENCY_CB, MAC_LAYOUT_CB,
    MAC_SIMULATED_LAYOUT_EPOCH, MAC_VK_ANSI_P, MacPrivacyEmergencyExitCallback,
    MacPrivacyLayoutChangedCallback, current_mac_privacy_mode, set_global_mac_privacy_mode_tag,
    simulated_layout_slot,
};
#[cfg(target_os = "macos")]
use super::{MAC_LAYOUT_EPOCH, nndesk_mac_privacy_set_callbacks};

/// 绑定到 `MacPowerControl` 实例的共享运行态弱引用：热键紧急退出时同步撤销模式、生命周期、真实资源标记并唤醒重试线程。
/// macOS 拓扑排除重试取消接口：用于在 `⌃⌥P` 物理紧急退出时立即取消退避状态并唤醒后台线程。
pub(crate) trait MacLayoutResyncCanceller: Send + Sync {
    fn cancel_resync(&self);
}

pub(super) struct BoundMacPrivacyState {
    mode: Weak<Mutex<PrivacyScreenMode>>,
    lifecycle: Weak<Mutex<crate::platform::privacy_lifecycle::PrivacyLifecycleController>>,
    gamma_dark: Weak<std::sync::atomic::AtomicBool>,
    cursor_hidden: Weak<std::sync::atomic::AtomicBool>,
    resync_canceller: Weak<dyn MacLayoutResyncCanceller>,
}

/// 将 `MacPowerControl` 实例的共享状态弱引用注册到 `⌃⌥P` 自动归零列表，并按 `mode` 弱指针去重防止重复触发。
pub(crate) fn bind_mac_power_mode_slot(
    slot: &Arc<Mutex<PrivacyScreenMode>>,
    lifecycle: &Arc<Mutex<crate::platform::privacy_lifecycle::PrivacyLifecycleController>>,
    gamma_dark: &Arc<std::sync::atomic::AtomicBool>,
    cursor_hidden: &Arc<std::sync::atomic::AtomicBool>,
    resync_canceller: &Arc<dyn MacLayoutResyncCanceller>,
) {
    let list = MAC_BOUND_MODE_SLOTS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = list.lock() {
        let mode_weak = Arc::downgrade(slot);
        guard.retain(|b| b.mode.strong_count() > 0);
        if guard.iter().any(|b| Weak::ptr_eq(&b.mode, &mode_weak)) {
            return;
        }
        guard.push(BoundMacPrivacyState {
            mode: mode_weak,
            lifecycle: Arc::downgrade(lifecycle),
            gamma_dark: Arc::downgrade(gamma_dark),
            cursor_hidden: Arc::downgrade(cursor_hidden),
            resync_canceller: Arc::downgrade(resync_canceller),
        });
    }
}

/// 处理物理键盘 `⌃⌥P` 紧急退出状态重置：清零全局原子态、同步撤销全部绑定的 `MacPowerControl` 生命周期并触发上层回调。
pub fn handle_mac_emergency_hotkey_reset() {
    handle_mac_emergency_hotkey_reset_with_cleanup_status(0);
}

/// 透传 Objective-C 原生清理真实结果：失败时保留光标恢复责任与 watchdog，绝不伪报紧急退出成功。
pub fn handle_mac_emergency_hotkey_reset_with_cleanup_status(cleanup_status: i32) {
    let cleanup_ok = cleanup_status == 0;
    MAC_ACTIVE_PRIVACY_MODE.store(0, Ordering::Release);
    #[cfg(target_os = "macos")]
    {
        if cleanup_ok {
            let _ = disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
        } else {
            let _ = arm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
        }
    }
    if let Some(list) = MAC_BOUND_MODE_SLOTS.get()
        && let Ok(mut guard) = list.lock()
    {
        guard.retain(|bound| {
            let Some(mode_arc) = bound.mode.upgrade() else {
                return false;
            };
            if let Ok(mut mode_guard) = mode_arc.lock() {
                *mode_guard = PrivacyScreenMode::Off;
            }
            if let Some(gamma) = bound.gamma_dark.upgrade() {
                gamma.store(false, Ordering::Release);
            }
            if cleanup_ok
                && let Some(cursor) = bound.cursor_hidden.upgrade()
            {
                cursor.store(false, Ordering::Release);
            }
            if let Some(lifecycle) = bound.lifecycle.upgrade()
                && let Ok(mut lc) = lifecycle.lock()
            {
                let now = std::time::Instant::now();
                lc.force_target_off("macOS 物理 ⌃⌥P 紧急退出防窥", now);
                if cleanup_ok {
                    for resource in [
                        crate::platform::privacy_lifecycle::PrivacyResource::CurtainWindows,
                        crate::platform::privacy_lifecycle::PrivacyResource::CursorHidden,
                        crate::platform::privacy_lifecycle::PrivacyResource::PhysicalDisplayTakeover,
                        crate::platform::privacy_lifecycle::PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.note_recovery_attempt(Ok(()), now);
                } else {
                    for resource in [
                        crate::platform::privacy_lifecycle::PrivacyResource::CurtainWindows,
                        crate::platform::privacy_lifecycle::PrivacyResource::PhysicalDisplayTakeover,
                        crate::platform::privacy_lifecycle::PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.note_recovery_attempt(
                        Err(format!(
                            "macOS 紧急退出清理未完成（状态码 {cleanup_status}），物理光标仍隐藏待恢复"
                        )),
                        now,
                    );
                }
            }
            if let Some(canceller) = bound.resync_canceller.upgrade() {
                canceller.cancel_resync();
            }
            true
        });
    }
    if cleanup_ok && MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
        let mut sim = simulated_layout_slot()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sim.curtain_revealed = false;
        sim.active_displays.clear();
        sim.active_window_ids.clear();
        sim.retiring_displays.clear();
        sim.retiring_window_ids.clear();
    }
    if cleanup_ok
        && let Some(cb) = MAC_EMERGENCY_CB
            .get()
            .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        cb();
    }
    crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
}

/// Objective-C 异步 Gamma 定时刷新/拓扑变化发现部分失败已恢复 ColorSync 时，通知 Rust 同步降级实际模式。
pub fn handle_mac_gamma_downgraded() {
    let mut changed = false;
    if let Some(list) = MAC_BOUND_MODE_SLOTS.get()
        && let Ok(mut guard) = list.lock()
    {
        guard.retain(|bound| {
            let Some(mode_arc) = bound.mode.upgrade() else {
                return false;
            };
            if let Some(gamma) = bound.gamma_dark.upgrade() {
                gamma.store(false, Ordering::Release);
            }
            let downgraded = {
                let mut mode_guard = mode_arc.lock().unwrap_or_else(|p| p.into_inner());
                if *mode_guard == PrivacyScreenMode::MonitorPowerOff {
                    *mode_guard = PrivacyScreenMode::BlackoutCurtain;
                    true
                } else {
                    false
                }
            };
            if downgraded {
                changed = true;
                if let Some(lifecycle) = bound.lifecycle.upgrade()
                    && let Ok(mut lc) = lifecycle.lock()
                {
                    lc.note_mode_downgraded(
                        PrivacyScreenMode::BlackoutCurtain,
                        std::time::Instant::now(),
                    );
                }
            }
            true
        });
    }
    if current_mac_privacy_mode() == PrivacyScreenMode::MonitorPowerOff {
        set_global_mac_privacy_mode_tag(PrivacyScreenMode::BlackoutCurtain);
        changed = true;
    }
    let _ = changed;
    crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
}

/// 纯函数判定一次 macOS `CGEvent` 键盘事件是否属于本机真实物理按键 `⌃⌥P`（严格过滤本进程远端注入的 `source_pid == self_pid`）。
pub const fn is_mac_physical_emergency_hotkey(
    keycode: i64,
    ctrl_held: bool,
    alt_held: bool,
    cmd_held: bool,
    autorepeat: i64,
    event_source_pid: i64,
    current_process_pid: i64,
) -> bool {
    if event_source_pid == current_process_pid {
        return false;
    }
    keycode == MAC_VK_ANSI_P && ctrl_held && alt_held && !cmd_held && autorepeat == 0
}

/// 注册或替换 macOS 物理 `⌃⌥P` 紧急退出后的上层锁屏/状态同步回调。
pub fn register_mac_privacy_emergency_exit_callback(cb: Option<MacPrivacyEmergencyExitCallback>) {
    let slot = MAC_EMERGENCY_CB.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = cb;
    }
    #[cfg(target_os = "macos")]
    ensure_objc_callbacks_installed();
}

/// 注册或替换 macOS 显示器插拔重排后的新透明遮罩窗 `CGWindowID` 回调。
pub fn register_mac_privacy_layout_change_callback(cb: Option<MacPrivacyLayoutChangedCallback>) {
    let slot = MAC_LAYOUT_CB.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = cb;
    }
    #[cfg(target_os = "macos")]
    ensure_objc_callbacks_installed();
}

/// 确保 Objective-C 桥接层的热键与屏幕重排函数指针仅初始化注册一次。
#[cfg(target_os = "macos")]
pub(super) fn ensure_objc_callbacks_installed() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| unsafe {
        nndesk_mac_privacy_set_callbacks(
            Some(on_objc_emergency_hotkey),
            Some(on_objc_layout_changed),
            Some(on_objc_gamma_downgraded),
        );
    });
}

/// Objective-C `CGEventTap` 捕获到物理 `⌃⌥P` 后的 C ABI 回调桥接入口（透传真实清理状态码）。
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_emergency_hotkey(cleanup_status: i32) {
    handle_mac_emergency_hotkey_reset_with_cleanup_status(cleanup_status);
}

/// Objective-C 异步 Gamma 部分失败恢复 ColorSync 后的 C ABI 回调桥接入口。
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_gamma_downgraded() {
    handle_mac_gamma_downgraded();
}

/// Objective-C `NSApplicationDidChangeScreenParametersNotification` 重建透明窗后的 C ABI 回调桥接入口。
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_layout_changed(layout_epoch: u64, ptr: *const u32, count: usize) {
    if ptr.is_null() || count == 0 {
        return;
    }
    MAC_LAYOUT_EPOCH.fetch_max(layout_epoch, Ordering::AcqRel);
    // SAFETY: `ptr` 指向堆缓冲内长度为 `count` 的有效 `uint32_t` 数组，立即拷贝为自有 `Vec<u32>`。
    let ids = unsafe { std::slice::from_raw_parts(ptr, count) }.to_vec();
    if let Some(cb) = MAC_LAYOUT_CB
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        cb(layout_epoch, ids);
    }
}
