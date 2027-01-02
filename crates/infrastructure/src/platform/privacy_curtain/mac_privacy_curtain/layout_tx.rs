//! macOS 屏幕拓扑防窥幕布换代事务、覆盖守卫回滚与跨平台模拟布局状态。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use crate::error::InfraError;
use crate::platform::privacy_lifecycle::{
    DisplayCoverageBounds, LayoutSyncFailureAction, decide_layout_sync_failure_action,
};

use super::{MAC_LAYOUT_CB, MAC_LAYOUT_EPOCH, MAC_SIMULATED_LAYOUT, MAC_SIMULATED_LAYOUT_EPOCH};
#[cfg(target_os = "macos")]
use super::{
    nndesk_mac_privacy_commit_layout, nndesk_mac_privacy_current_window_ids,
    nndesk_mac_privacy_layout_epoch, nndesk_mac_privacy_rollback_layout_guarded,
};

/// macOS 屏幕拓扑回滚决策结果：区分安全回退旧窗口、覆盖守卫保留全屏遮罩与代次过期。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutRollbackOutcome {
    RolledBackToPrevious,
    PreservedFullCoverage,
    StaleEpoch,
}

/// 跨平台确定性测试观测到的模拟 macOS 防窥幕布布局与显影状态快照。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SimulatedMacLayoutSnapshot {
    pub active_displays: Vec<DisplayCoverageBounds>,
    pub active_window_ids: Vec<u32>,
    pub retiring_displays: Vec<DisplayCoverageBounds>,
    pub retiring_window_ids: Vec<u32>,
    pub curtain_revealed: bool,
    pub rollback_shrunk_blocked_count: u64,
    pub rollback_performed_count: u64,
}

/// 返回 macOS 当前单调布局代次（供回调校验过期事件与确定性测试构造）。
pub(crate) fn current_mac_privacy_layout_epoch() -> u64 {
    #[cfg(target_os = "macos")]
    {
        if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            return MAC_LAYOUT_EPOCH.load(Ordering::Acquire);
        }
        let epoch = unsafe { nndesk_mac_privacy_layout_epoch() };
        MAC_LAYOUT_EPOCH.fetch_max(epoch, Ordering::AcqRel);
        epoch
    }
    #[cfg(not(target_os = "macos"))]
    {
        MAC_LAYOUT_EPOCH.load(Ordering::Acquire)
    }
}

/// 测试注入非零模拟布局代次并进入可推进模拟模式，返回当前生效代次。
pub fn inject_mac_privacy_layout_epoch_for_test(initial_epoch: u64) -> u64 {
    let epoch = initial_epoch.max(1);
    MAC_LAYOUT_EPOCH.store(epoch, Ordering::Release);
    MAC_SIMULATED_LAYOUT_EPOCH.store(true, Ordering::Release);
    epoch
}

/// 获取模拟 macOS 布局状态槽（供跨平台确定性热插拔回归测试读写）。
pub(super) fn simulated_layout_slot() -> &'static std::sync::Mutex<SimulatedMacLayoutSnapshot> {
    MAC_SIMULATED_LAYOUT
        .get_or_init(|| std::sync::Mutex::new(SimulatedMacLayoutSnapshot::default()))
}

/// 读取当前模拟 macOS 防窥幕布布局与覆盖状态快照。
pub fn simulated_mac_layout_snapshot() -> SimulatedMacLayoutSnapshot {
    simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// 初始化或重置测试模拟 macOS 防窥幕布的当前覆盖屏幕、窗口 ID 与显影状态。
pub fn set_simulated_mac_layout_screens_for_test(
    displays: Vec<DisplayCoverageBounds>,
    window_ids: Vec<u32>,
    revealed: bool,
) {
    MAC_SIMULATED_LAYOUT_EPOCH.store(true, Ordering::Release);
    MAC_LAYOUT_EPOCH.fetch_max(1, Ordering::AcqRel);
    let mut sim = simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    *sim = SimulatedMacLayoutSnapshot {
        active_displays: displays,
        active_window_ids: window_ids,
        retiring_displays: Vec::new(),
        retiring_window_ids: Vec::new(),
        curtain_revealed: revealed,
        rollback_shrunk_blocked_count: 0,
        rollback_performed_count: 0,
    };
}

/// 供跨平台确定性单测模拟触发带真实物理屏集合变化的 macOS 显示器热插拔透明窗重建事件。
///
/// 设计意图：复现「已有屏幕 A 幕布 -> 热插拔接入扩展屏 B 后重建 `alpha=0` 新窗 [A', B'] 并将 [A] 设为待退役」
/// 的完整换代拓扑上下文，使测试能够在 Windows/Linux 上严格验证覆盖守卫禁止缩回单屏覆盖。
pub fn notify_mac_layout_topology_changed_for_test(
    new_displays: Vec<DisplayCoverageBounds>,
    new_window_ids: Vec<u32>,
) {
    let combined_ids = {
        let mut sim = simulated_layout_slot()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sim.retiring_displays = std::mem::take(&mut sim.active_displays);
        sim.retiring_window_ids = std::mem::take(&mut sim.active_window_ids);
        sim.active_displays = new_displays;
        sim.active_window_ids = new_window_ids;
        sim.curtain_revealed = false;
        let mut combined = sim.active_window_ids.clone();
        combined.extend(sim.retiring_window_ids.iter().copied());
        combined
    };
    notify_mac_layout_changed_for_test(combined_ids);
}

/// 供跨平台确定性单测模拟触发 macOS 显示器热插拔透明窗重建事件。
pub fn notify_mac_layout_changed_for_test(window_ids: Vec<u32>) {
    if let Some(cb) = MAC_LAYOUT_CB
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        let current = current_mac_privacy_layout_epoch();
        MAC_SIMULATED_LAYOUT_EPOCH.store(true, Ordering::Release);
        MAC_LAYOUT_EPOCH.fetch_max(current.max(1), Ordering::AcqRel);
        // 每次模拟热插拔都推进到新的非零代次，真实覆盖回调过期判定与生命周期换代隔离。
        let epoch = MAC_LAYOUT_EPOCH
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        cb(epoch, window_ids);
    }
}

/// 提交 macOS 屏幕拓扑换代事务（必须匹配当前 layout_epoch 且确认 SCK 排除并集同步成功）。
pub(crate) fn commit_mac_privacy_layout(layout_epoch: u64) -> Result<(), InfraError> {
    #[cfg(target_os = "macos")]
    {
        if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            if layout_epoch != 0 && layout_epoch == MAC_LAYOUT_EPOCH.load(Ordering::Acquire) {
                let mut sim = simulated_layout_slot()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if !sim.active_displays.is_empty() || !sim.active_window_ids.is_empty() {
                    sim.curtain_revealed = true;
                    sim.retiring_displays.clear();
                    sim.retiring_window_ids.clear();
                }
                return Ok(());
            }
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥模拟布局代次已过期".to_owned(),
            });
        }
        let rc = unsafe { nndesk_mac_privacy_commit_layout(layout_epoch) };
        if rc == 0 {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("macOS 防窥幕布换代提交失败（状态码 {rc}）"),
            })
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            if layout_epoch == 0 || layout_epoch != MAC_LAYOUT_EPOCH.load(Ordering::Acquire) {
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "macOS 防窥模拟布局代次已过期".to_owned(),
                });
            }
            let mut sim = simulated_layout_slot()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !sim.active_displays.is_empty() || !sim.active_window_ids.is_empty() {
                sim.curtain_revealed = true;
                sim.retiring_displays.clear();
                sim.retiring_window_ids.clear();
            }
        }
        Ok(())
    }
}

/// 在模拟布局状态中执行与 Objective-C 覆盖守卫等价的回滚决策。
fn rollback_simulated_mac_privacy_layout(layout_epoch: u64) -> LayoutRollbackOutcome {
    let advanced = MAC_LAYOUT_EPOCH
        .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            (layout_epoch != 0 && layout_epoch == cur).then_some(cur.saturating_add(1))
        })
        .is_ok();
    if !advanced {
        return LayoutRollbackOutcome::StaleEpoch;
    }
    let mut sim = simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if sim.retiring_displays.is_empty() && sim.retiring_window_ids.is_empty() {
        return LayoutRollbackOutcome::RolledBackToPrevious;
    }
    match decide_layout_sync_failure_action(&sim.retiring_displays, &sim.active_displays) {
        LayoutSyncFailureAction::RollbackToPreviousWindows => {
            sim.active_displays = std::mem::take(&mut sim.retiring_displays);
            sim.active_window_ids = std::mem::take(&mut sim.retiring_window_ids);
            sim.curtain_revealed = true;
            sim.rollback_performed_count = sim.rollback_performed_count.saturating_add(1);
            LayoutRollbackOutcome::RolledBackToPrevious
        }
        LayoutSyncFailureAction::PreserveFullCoverageAndResync => {
            // 禁止回滚缩回覆盖范围更小的旧集合：保留当前覆盖全屏的新窗口与屏幕集合，
            // 立即置为已显影（alpha=1.0）防止旁人窥视新增屏幕，并清理旧窗口记录。
            sim.retiring_displays.clear();
            sim.retiring_window_ids.clear();
            sim.curtain_revealed = true;
            sim.rollback_shrunk_blocked_count = sim.rollback_shrunk_blocked_count.saturating_add(1);
            LayoutRollbackOutcome::PreservedFullCoverage
        }
    }
}

/// 带屏幕覆盖守卫的 macOS 拓扑回滚：若旧幕布无法覆盖当前全部物理屏则禁止缩回旧集合，
/// 改为保留全屏遮罩并显影，返回结果供上层安排有界重试同步 SCK 排除。
pub(crate) fn rollback_mac_privacy_layout_guarded(layout_epoch: u64) -> LayoutRollbackOutcome {
    #[cfg(target_os = "macos")]
    {
        if !MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            let rc = unsafe { nndesk_mac_privacy_rollback_layout_guarded(layout_epoch) };
            let latest_epoch = unsafe { nndesk_mac_privacy_layout_epoch() };
            MAC_LAYOUT_EPOCH.fetch_max(latest_epoch, Ordering::AcqRel);
            return match rc {
                0 => LayoutRollbackOutcome::RolledBackToPrevious,
                -3 => LayoutRollbackOutcome::StaleEpoch,
                _ => LayoutRollbackOutcome::PreservedFullCoverage,
            };
        }
        rollback_simulated_mac_privacy_layout(layout_epoch)
    }
    #[cfg(not(target_os = "macos"))]
    {
        rollback_simulated_mac_privacy_layout(layout_epoch)
    }
}

/// 回滚 macOS 屏幕拓扑换代事务（仅匹配当前 layout_epoch 时生效，内部同样受覆盖守卫约束）。
pub(crate) fn rollback_mac_privacy_layout(layout_epoch: u64) {
    let _ = rollback_mac_privacy_layout_guarded(layout_epoch);
}

/// 读取当前活跃防窥窗口 `CGWindowID` 列表；若当前处于跨平台模拟或尚未建立窗口则回退给定切片。
pub(crate) fn current_mac_privacy_window_ids(fallback: &[u32]) -> Vec<u32> {
    #[cfg(target_os = "macos")]
    {
        if !MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            let mut buf = [0u32; 32];
            let count =
                unsafe { nndesk_mac_privacy_current_window_ids(buf.as_mut_ptr(), buf.len()) };
            if count > 0 {
                return buf[..count.min(buf.len())].to_vec();
            }
            return fallback.to_vec();
        }
    }
    let sim = simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if !sim.active_window_ids.is_empty() {
        sim.active_window_ids.clone()
    } else {
        fallback.to_vec()
    }
}
