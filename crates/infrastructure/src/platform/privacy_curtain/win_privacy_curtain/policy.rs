//! Windows 隐私防窥屏保幕纯逻辑策略：物理 `Ctrl+Alt+P` 状态机、置顶限频、紧急退出顺序与物理屏恢复判定。
//!
//! @author kongweiguang

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use crate::{error::InfraError, platform::virtual_display::DisplayTopologySnapshot};

/// 隐私防窥屏保幕居中显示的主提示文案。
pub const PRIVACY_CURTAIN_NOTICE_TEXT: &str = "隐私防窥模式已开启 · 屏幕已被远程安全保护";

/// 隐私防窥屏保幕副标题：告知被控端现场用户紧急解除并安全锁屏的物理组合键。
pub const PRIVACY_EMERGENCY_EXIT_HINT_TEXT: &str =
    "本机物理键盘按 Ctrl + Alt + P 可紧急退出防窥并立即锁定屏幕";

/// Win32 `KBDLLHOOKSTRUCT::flags` 中标识合成输入（`SendInput` / `keybd_event`）的标志位。
pub const LLKHF_INJECTED_FLAG: u32 = 0x0000_0010;

/// `SetWinEventHook` 抢层防护每秒最大重夺 `HWND_TOPMOST` 次数上限。
pub const MAX_TOPMOST_RAISES_PER_SECOND: u32 = 30;

/// Win32 键盘虚拟键码常量。
pub const VK_P_CODE: u32 = 0x50;
pub const VK_CONTROL_CODE: u32 = 0x11;
pub const VK_LCONTROL_CODE: u32 = 0xA2;
pub const VK_RCONTROL_CODE: u32 = 0xA3;
pub const VK_MENU_CODE: u32 = 0x12;
pub const VK_LMENU_CODE: u32 = 0xA4;
pub const VK_RMENU_CODE: u32 = 0xA5;

/// 纯逻辑物理键盘 `Ctrl+Alt+P` 检测状态机：严格过滤 `LLKHF_INJECTED` 远端合成按键。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PhysicalEmergencyHotkeyTracker {
    ctrl_down: bool,
    alt_down: bool,
    armed_latch: bool,
}

impl PhysicalEmergencyHotkeyTracker {
    /// 构造初始空闲的物理紧急退出热键状态机。
    pub const fn new() -> Self {
        Self {
            ctrl_down: false,
            alt_down: false,
            armed_latch: false,
        }
    }

    /// 输入一次低级键盘事件 `(vk_code, is_key_down, flags)`，若刚达成物理 `Ctrl+Alt+P` 按下边沿则返回 `true`。
    pub fn on_key_event(&mut self, vk_code: u32, is_key_down: bool, flags: u32) -> bool {
        if (flags & LLKHF_INJECTED_FLAG) != 0 {
            return false;
        }
        match vk_code {
            VK_CONTROL_CODE | VK_LCONTROL_CODE | VK_RCONTROL_CODE => {
                self.ctrl_down = is_key_down;
                self.armed_latch &= is_key_down;
                false
            }
            VK_MENU_CODE | VK_LMENU_CODE | VK_RMENU_CODE => {
                self.alt_down = is_key_down;
                self.armed_latch &= is_key_down;
                false
            }
            VK_P_CODE if is_key_down && self.ctrl_down && self.alt_down && !self.armed_latch => {
                self.armed_latch = true;
                true
            }
            VK_P_CODE => {
                self.armed_latch &= is_key_down;
                false
            }
            _ => false,
        }
    }

    /// 重置内部修饰键状态。
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// 防窥幕布 `HWND_TOPMOST` 抢层防护限频器：1 秒滑动窗口内最多允许 30 次即时重夺置顶。
#[derive(Clone, Debug, Default)]
pub struct TopmostRaiseLimiter {
    window_start: Option<Instant>,
    count_in_window: u32,
}

impl TopmostRaiseLimiter {
    /// 构造初始未限频的置顶限频器。
    pub const fn new() -> Self {
        Self {
            window_start: None,
            count_in_window: 0,
        }
    }

    /// 记录一次外部置顶窗口抢层事件并判定本次是否允许立即抬升。
    pub fn allow_raise(&mut self, now: Instant) -> bool {
        let within_sec = self
            .window_start
            .is_some_and(|start| now.saturating_duration_since(start) < Duration::from_secs(1));
        if !within_sec {
            self.window_start = Some(now);
            self.count_in_window = 0;
        }
        if self.count_in_window < MAX_TOPMOST_RAISES_PER_SECOND {
            self.count_in_window += 1;
            true
        } else {
            false
        }
    }

    /// 重置限频计数窗口。
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// 物理 `Ctrl+Alt+P` 本地紧急退出的执行结果回执。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EmergencyPrivacyExitOutcome {
    pub physical_display_confirmed_online: bool,
    pub workstation_locked: bool,
}

/// 执行物理 `Ctrl+Alt+P` 本地紧急退出的严格因果顺序状态机：
/// 1. 解除输入锁；2. 同步恢复并确认物理屏点亮成功；3. 恢复系统光标；4. `LockWorkStation()`；5. 撤除黑幕。
pub fn execute_emergency_privacy_exit_sequence(
    mut unblock_input: impl FnMut(),
    mut relight_and_confirm_physical: impl FnMut() -> Result<bool, InfraError>,
    mut restore_cursor: impl FnMut(),
    mut lock_workstation: impl FnMut() -> Result<(), InfraError>,
    mut teardown_curtain: impl FnMut(),
) -> Result<EmergencyPrivacyExitOutcome, InfraError> {
    unblock_input();
    let relight_res = relight_and_confirm_physical();
    restore_cursor();

    match relight_res {
        Ok(true) => {
            lock_workstation()?;
            teardown_curtain();
            Ok(EmergencyPrivacyExitOutcome {
                physical_display_confirmed_online: true,
                workstation_locked: true,
            })
        }
        Ok(false) => Err(InfraError::VirtualDisplay {
            reason: "紧急退出时物理屏未确认点亮，已中止 LockWorkStation 并保留恢复责任".to_owned(),
        }),
        Err(err) => Err(err),
    }
}

/// 仅当底层释放动作成功后才清除防窥接管标志；失败时保留 `true` 供下一次 `Off` 重试。
///
/// 设计原因：若提前清旗标，后续 `Off` 会误判为未接管而跳过释放，导致虚拟屏与物理熄屏状态
/// 永久残留；抽取为纯状态转移便于外置测试确定性覆盖失败保留与重试成功路径。
pub fn release_takeover_with(
    takeover_active: &AtomicBool,
    release: impl FnOnce() -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    if !takeover_active.load(Ordering::Acquire) {
        return Ok(());
    }
    release()?;
    takeover_active.store(false, Ordering::Release);
    Ok(())
}

/// Windows 物理屏恢复确认结果：未确认在线绝不允许解除 CCD 看门狗或宣称已恢复。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PhysicalDisplayRecovery {
    /// 已从实时拓扑确认至少一块物理显示器在线。
    ConfirmedOnline,
    /// 尚未确认（拓扑读取失败或返回零物理屏），必须保持待确认并继续重试。
    PendingConfirmation(String),
    /// 明确恢复动作失败，仍保持待恢复责任。
    Failed(String),
}

impl PhysicalDisplayRecovery {
    /// 只有确认在线才允许视为安全恢复。
    pub const fn is_confirmed(&self) -> bool {
        matches!(self, Self::ConfirmedOnline)
    }
}

/// 持久“接管已释放、物理屏待确认在线”状态的纯推进：只有真实拓扑确认在线才清除待确认标记。
pub fn advance_physical_display_release_state(
    release_pending: &mut bool,
    snapshot: Result<&DisplayTopologySnapshot, &str>,
) -> PhysicalDisplayRecovery {
    let recovery = classify_physical_display_recovery(snapshot);
    if recovery.is_confirmed() {
        *release_pending = false;
    }
    recovery
}

/// 只有物理屏确认在线且已无待确认释放记录时才允许解除 CCD watchdog。
pub const fn can_disarm_ccd_watchdog(
    release_pending: bool,
    recovery: &PhysicalDisplayRecovery,
) -> bool {
    !release_pending && recovery.is_confirmed()
}

/// 根据拓扑读取结果分类物理屏恢复状态，供真实执行器与确定性回归共用。
pub fn classify_physical_display_recovery(
    snapshot: Result<&DisplayTopologySnapshot, &str>,
) -> PhysicalDisplayRecovery {
    match snapshot {
        Ok(topology) if topology.active_physical_count() > 0 => {
            PhysicalDisplayRecovery::ConfirmedOnline
        }
        Ok(_) => {
            PhysicalDisplayRecovery::PendingConfirmation("实时拓扑尚无活跃物理显示器".to_owned())
        }
        Err(reason) => {
            PhysicalDisplayRecovery::PendingConfirmation(format!("读取实时显示拓扑失败：{reason}"))
        }
    }
}
