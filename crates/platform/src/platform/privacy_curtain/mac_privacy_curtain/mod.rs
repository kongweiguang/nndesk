//! macOS 两阶段零泄密防窥幕布（先排除 `CGWindowID` 后置 `alpha = 1`）、`SetsCursorInBackground` 物理藏光标、
//! `⌃⌥P` 本地紧急退出与 `CGSetDisplayTransferByTable` 全黑 Gamma 真熄屏安全封装。
//!
//! 职责拆离：
//! - 热键/Gamma 降级回调绑定与 C ABI 桥接拆离至 `callbacks.rs`；
//! - 屏幕拓扑换代事务与覆盖守卫/模拟状态拆离至 `layout_tx.rs`。
//!
//! @author kongweiguang

mod callbacks;
mod layout_tx;

#[cfg(target_os = "macos")]
use callbacks::ensure_objc_callbacks_installed;
pub(crate) use callbacks::{MacLayoutResyncCanceller, bind_mac_power_mode_slot};
pub use callbacks::{
    handle_mac_emergency_hotkey_reset, handle_mac_emergency_hotkey_reset_with_cleanup_status,
    handle_mac_gamma_downgraded, is_mac_physical_emergency_hotkey,
    register_mac_privacy_emergency_exit_callback, register_mac_privacy_layout_change_callback,
};
use layout_tx::simulated_layout_slot;
pub use layout_tx::{
    LayoutRollbackOutcome, SimulatedMacLayoutSnapshot, inject_mac_privacy_layout_epoch_for_test,
    notify_mac_layout_changed_for_test, notify_mac_layout_topology_changed_for_test,
    set_simulated_mac_layout_screens_for_test, simulated_mac_layout_snapshot,
};
pub(crate) use layout_tx::{
    commit_mac_privacy_layout, current_mac_privacy_layout_epoch, current_mac_privacy_window_ids,
    rollback_mac_privacy_layout, rollback_mac_privacy_layout_guarded,
};

#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use nndesk_proto::PrivacyScreenMode;

use crate::error::InfraError;
pub use crate::platform::privacy_lifecycle::{
    DisplayCoverageBounds, LayoutSyncFailureAction, MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS,
    MacLayoutResyncStateMachine, current_screens_covered_by, decide_layout_sync_failure_action,
};
#[cfg(target_os = "macos")]
use crate::platform::{
    mac_virtual_display::MAC_VIRTUAL_DISPLAY_VENDOR_ID,
    privacy_curtain_artwork::{BRAND_ICON_PNG, CURTAIN_ARTWORK_PNG},
    state_watchdog::{
        WatchdogGuardReason, arm_global_state_watchdog, disarm_global_state_watchdog,
        is_global_state_watchdog_armed,
    },
};

/// macOS 物理键盘 `P` 键的 Carbon/CGEvent 虚拟键码（`kVK_ANSI_P`）。
pub const MAC_VK_ANSI_P: i64 = 0x23;

/// AppKit 主线程显影前取消检查返回 false 时桥接层的专用取消码（无任何 OS 副作用）。
pub const MAC_PRIVACY_REVEAL_CANCELLED: i32 = -5;

/// macOS 防窥遮罩窗排除同步器：接收阶段一创建的透明窗口 `CGWindowID` 切片，待 `SCContentFilter` 更新生效后返回 `Ok(())`。
pub type MacWindowExclusionSyncFn =
    Arc<dyn Fn(&[u32]) -> Result<(), InfraError> + Send + Sync + 'static>;

/// macOS 物理键盘 `⌃⌥P` 紧急退出回调类型。
pub type MacPrivacyEmergencyExitCallback = Arc<dyn Fn() + Send + Sync + 'static>;

/// macOS 屏幕插拔重排导致重建透明防窥窗时的布局变更通知回调（携带 layout_epoch 与新一代透明窗口 ID 并集）。
pub type MacPrivacyLayoutChangedCallback = Arc<dyn Fn(u64, Vec<u32>) + Send + Sync + 'static>;

pub(super) static MAC_ACTIVE_PRIVACY_MODE: AtomicU8 = AtomicU8::new(0);
pub(super) static MAC_LAYOUT_EPOCH: AtomicU64 = AtomicU64::new(1);
/// 测试注入的模拟布局代次开关：即使运行在 macOS 上也使用可推进的非零模拟代次，
/// 避免原生 AppKit 未进入事件循环时 epoch==0 使热插拔回归测试被错误丢弃。
pub(super) static MAC_SIMULATED_LAYOUT_EPOCH: AtomicBool = AtomicBool::new(false);
pub(super) static MAC_EMERGENCY_CB: OnceLock<Mutex<Option<MacPrivacyEmergencyExitCallback>>> =
    OnceLock::new();
pub(super) static MAC_LAYOUT_CB: OnceLock<Mutex<Option<MacPrivacyLayoutChangedCallback>>> =
    OnceLock::new();
static MAC_BOUND_MODE_SLOTS: OnceLock<Mutex<Vec<callbacks::BoundMacPrivacyState>>> =
    OnceLock::new();
pub(super) static MAC_SIMULATED_LAYOUT: OnceLock<Mutex<SimulatedMacLayoutSnapshot>> =
    OnceLock::new();

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn nndesk_mac_privacy_is_supported() -> bool;
    pub(super) fn nndesk_mac_privacy_set_callbacks(
        on_hotkey: Option<unsafe extern "C" fn(i32)>,
        on_layout: Option<unsafe extern "C" fn(u64, *const u32, usize)>,
        on_gamma_downgraded: Option<unsafe extern "C" fn()>,
    );
    fn nndesk_mac_privacy_prepare_hidden(
        show_notice: bool,
        our_virtual_vendor: u32,
        artwork_bytes: *const u8,
        artwork_len: usize,
        brand_bytes: *const u8,
        brand_len: usize,
        out_window_ids: *mut u32,
        max_window_ids: usize,
        out_count: *mut usize,
        out_layout_epoch: *mut u64,
    ) -> i32;
    fn nndesk_mac_privacy_reveal(
        layout_epoch: u64,
        hide_cursor: bool,
        enable_black_gamma: bool,
        should_proceed: Option<unsafe extern "C" fn(*mut c_void) -> bool>,
        context: *mut c_void,
        out_gamma_dark: *mut bool,
        out_cursor_hidden: *mut bool,
    ) -> i32;
    fn nndesk_mac_privacy_hide_checked() -> i32;
    fn nndesk_mac_restore_gamma_and_cursor();
    pub(super) fn nndesk_mac_privacy_commit_layout(layout_epoch: u64) -> i32;
    pub(super) fn nndesk_mac_privacy_rollback_layout_guarded(layout_epoch: u64) -> i32;
    pub(super) fn nndesk_mac_privacy_current_window_ids(
        out_window_ids: *mut u32,
        max_window_ids: usize,
    ) -> usize;
    pub(super) fn nndesk_mac_privacy_layout_epoch() -> u64;
}

/// 将 `PrivacyScreenMode` 编码为原子字节标签。
const fn encode_mac_mode(mode: PrivacyScreenMode) -> u8 {
    match mode {
        PrivacyScreenMode::Off => 0,
        PrivacyScreenMode::BlackoutCurtain => 1,
        PrivacyScreenMode::MonitorPowerOff => 2,
    }
}

/// 读取当前全局原子记录的 macOS 防窥激活模式。
pub fn current_mac_privacy_mode() -> PrivacyScreenMode {
    match MAC_ACTIVE_PRIVACY_MODE.load(Ordering::Acquire) {
        1 => PrivacyScreenMode::BlackoutCurtain,
        2 => PrivacyScreenMode::MonitorPowerOff,
        _ => PrivacyScreenMode::Off,
    }
}

/// 更新全局原子防窥模式标签（供 `MacPowerControl` 与紧急退出回调同步状态）。
pub(crate) fn set_global_mac_privacy_mode_tag(mode: PrivacyScreenMode) {
    MAC_ACTIVE_PRIVACY_MODE.store(encode_mac_mode(mode), Ordering::Release);
}

/// 探测当前宿主环境是否支持创建 macOS AppKit `CGShieldingWindowLevel` 防窥保护幕。
pub fn is_mac_privacy_curtain_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: 只读检测 AppKit `NSApp` 运行时初始化状态。
        unsafe { nndesk_mac_privacy_is_supported() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 第一阶段（零泄密准备）：以 `alphaValue = 0.0` 完全透明态创建遮罩窗并返回 `(CGWindowID 列表, layout_epoch)`。
pub fn prepare_mac_privacy_curtain_hidden(
    mode: PrivacyScreenMode,
) -> Result<(Vec<u32>, u64), InfraError> {
    if mode == PrivacyScreenMode::Off {
        hide_mac_privacy_curtain()?;
        return Ok((Vec::new(), current_mac_privacy_layout_epoch()));
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(InfraError::Unsupported {
            feature: "mac_privacy_screen",
            reason: "当前非 macOS 平台，不支持 macOS CGShieldingWindowLevel 防窥幕布".to_owned(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        ensure_objc_callbacks_installed();
        let show_notice = mode == PrivacyScreenMode::BlackoutCurtain;
        let mut raw_ids = [0u32; 32];
        let mut count = 0usize;
        let mut layout_epoch = 0u64;
        // SAFETY: `raw_ids` 容量为 32，桥接层严格限制写入不超过 `max_window_ids`。
        let rc = unsafe {
            nndesk_mac_privacy_prepare_hidden(
                show_notice,
                MAC_VIRTUAL_DISPLAY_VENDOR_ID,
                CURTAIN_ARTWORK_PNG.as_ptr(),
                CURTAIN_ARTWORK_PNG.len(),
                BRAND_ICON_PNG.as_ptr(),
                BRAND_ICON_PNG.len(),
                raw_ids.as_mut_ptr(),
                raw_ids.len(),
                &mut count,
                &mut layout_epoch,
            )
        };
        if rc != 0 {
            return Err(InfraError::Unsupported {
                feature: "mac_privacy_screen",
                reason: format!("当前 macOS 进程未激活 AppKit GUI 主循环（错误码 {rc}）"),
            });
        }
        if layout_epoch == 0 {
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥布局未获得有效代次".to_owned(),
            });
        }
        MAC_LAYOUT_EPOCH.fetch_max(layout_epoch, Ordering::AcqRel);
        Ok((raw_ids[..count.min(raw_ids.len())].to_vec(), layout_epoch))
    }
}

/// 第二阶段（显影与真熄屏）：确认 `SCContentFilter` 代数生效后拉起看门狗、置 `alpha = 1.0`、隐藏本地光标并按需应用全黑 Gamma LUT。
/// 返回实际生效模式（例如零真实显示器时全黑 Gamma 未生效，降级为 `BlackoutCurtain`）。
pub fn reveal_mac_privacy_curtain_effective(
    layout_epoch: u64,
    mode: PrivacyScreenMode,
    hide_cursor: bool,
) -> Result<PrivacyScreenMode, InfraError> {
    reveal_mac_privacy_curtain_effective_with_ticket(layout_epoch, mode, hide_cursor, None)
}

#[cfg(target_os = "macos")]
struct MacRevealCancelContext<'a> {
    ticket: &'a nndesk_session_core::SecurityCommandTicket,
}

/// AppKit 主线程真正显影/藏光标/改 Gamma 前的取消回调：显式参数原子复核票据/归属。
#[cfg(target_os = "macos")]
unsafe extern "C" fn mac_reveal_should_proceed(context: *mut c_void) -> bool {
    if context.is_null() {
        return false;
    }
    // SAFETY: 调用方在 `nndesk_mac_privacy_reveal` 同步返回前保持上下文栈帧存活。
    let context = unsafe { &*(context as *const MacRevealCancelContext<'_>) };
    context.ticket.check().is_ok()
}

/// 带显式票据的显影入口：AppKit 主线程在产生任何显影/藏光标/Gamma 副作用前回调复核票据。
pub fn reveal_mac_privacy_curtain_effective_with_ticket(
    layout_epoch: u64,
    mode: PrivacyScreenMode,
    hide_cursor: bool,
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
) -> Result<PrivacyScreenMode, InfraError> {
    if let Some(ticket) = ticket
        && let Err(err) = ticket.check()
    {
        return Err(InfraError::SystemControl {
            action: "mac_privacy_ticket",
            reason: err.to_string(),
        });
    }
    if mode == PrivacyScreenMode::Off {
        hide_mac_privacy_curtain()?;
        return Ok(PrivacyScreenMode::Off);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (layout_epoch, hide_cursor, ticket);
        Err(InfraError::Unsupported {
            feature: "mac_privacy_screen",
            reason: "当前非 macOS 平台，不支持显影 macOS 防窥保护幕".to_owned(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        let enable_black_gamma = mode == PrivacyScreenMode::MonitorPowerOff;
        let cancel_context = ticket.map(|ticket| MacRevealCancelContext { ticket });
        let (should_proceed, context_ptr) = match &cancel_context {
            Some(context) => (
                Some(mac_reveal_should_proceed as unsafe extern "C" fn(*mut c_void) -> bool),
                (context as *const MacRevealCancelContext<'_>) as *mut c_void,
            ),
            None => (None, std::ptr::null_mut()),
        };
        let mut gamma_dark = false;
        let mut cursor_hidden = false;
        let had_prior_watchdog_resources =
            is_global_state_watchdog_armed(WatchdogGuardReason::MacGammaOrCursorHidden)
                || current_mac_privacy_mode() != PrivacyScreenMode::Off;
        // 必须在真正进入 AppKit 显影/藏光标/改 Gamma 前布防：即使 FFI 返回后进程立即崩溃也有外部自愈。
        arm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden)?;
        // SAFETY: 仅在 `prepare_hidden` 建窗完成后在主线程切换窗口 alpha、光标与 Gamma 表；
        // 取消上下文在同步 FFI 返回前保持栈帧有效。
        let rc = unsafe {
            nndesk_mac_privacy_reveal(
                layout_epoch,
                hide_cursor,
                enable_black_gamma,
                should_proceed,
                context_ptr,
                &mut gamma_dark,
                &mut cursor_hidden,
            )
        };
        if !had_prior_watchdog_resources && !cursor_hidden && !gamma_dark {
            disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden)?;
        }
        if rc == MAC_PRIVACY_REVEAL_CANCELLED {
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal_cancelled",
                reason: "显影前票据已撤销或被替代，AppKit 主线程零副作用取消".to_owned(),
            });
        }
        if rc != 0 {
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal",
                reason: format!("显影 macOS 防窥保护幕失败（状态码 {rc}）"),
            });
        }
        if hide_cursor && !cursor_hidden {
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal",
                reason: "macOS 防窥隐藏物理光标失败，保留看门狗与恢复责任".to_owned(),
            });
        }
        let actual = if enable_black_gamma && gamma_dark {
            PrivacyScreenMode::MonitorPowerOff
        } else {
            PrivacyScreenMode::BlackoutCurtain
        };
        set_global_mac_privacy_mode_tag(actual);
        Ok(actual)
    }
}

/// 兼容旧入口：显影防窥幕并忽略实际模式回传。
pub fn reveal_mac_privacy_curtain(
    layout_epoch: u64,
    mode: PrivacyScreenMode,
    hide_cursor: bool,
) -> Result<(), InfraError> {
    reveal_mac_privacy_curtain_effective(layout_epoch, mode, hide_cursor).map(|_| ())
}

/// 幂等关闭 macOS 防窥保护幕、还原全黑 Gamma LUT 与物理光标，并只在确认关闭成功后解除 `--state-watchdog` 保护位。
pub fn hide_mac_privacy_curtain() -> Result<(), InfraError> {
    #[cfg(target_os = "macos")]
    {
        let rc = unsafe { nndesk_mac_privacy_hide_checked() };
        if rc != 0 {
            restore_mac_cursor_and_gamma_idempotent();
            return Err(InfraError::SystemControl {
                action: "mac_privacy_hide",
                reason: format!("关闭 macOS 防窥保护幕失败（状态码 {rc}），保留恢复责任重试"),
            });
        }
        set_global_mac_privacy_mode_tag(PrivacyScreenMode::Off);
        disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden)?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        set_global_mac_privacy_mode_tag(PrivacyScreenMode::Off);
    }
    if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
        let mut sim = simulated_layout_slot()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sim.curtain_revealed = false;
        sim.active_displays.clear();
        sim.active_window_ids.clear();
        sim.retiring_displays.clear();
        sim.retiring_window_ids.clear();
    }
    Ok(())
}

/// 供 `--state-watchdog` 强杀自愈与冷启动无条件幂等恢复 macOS ColorSync Gamma 与系统鼠标光标。
pub fn restore_mac_cursor_and_gamma_idempotent() {
    #[cfg(target_os = "macos")]
    unsafe {
        nndesk_mac_restore_gamma_and_cursor();
    }
}
