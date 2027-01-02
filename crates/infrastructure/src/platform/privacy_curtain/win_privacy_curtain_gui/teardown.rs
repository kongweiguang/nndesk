//! Windows 防窥保护幕拆卸确认、待回收窗口句柄巡检与多屏拓扑原子重建子模块。
//!
//! @author kongweiguang

use std::time::Instant;

use nndesk_domain::PrivacyScreenMode;
use tracing::warn;
use windows::Win32::{
    Foundation::{HINSTANCE, HWND},
    UI::WindowsAndMessaging::DestroyWindow,
};

use super::{
    gui_err, publish_active_mode, win_privacy_curtain_hooks::sync_tls_curtains, with_lifecycle,
};
use crate::{
    error::InfraError,
    platform::{
        privacy_lifecycle::{PrivacyLifecyclePhase, PrivacyResource, PrivacyTransitionToken},
        win_privacy_curtain::release_true_power_off_and_cursor_detailed,
        win_privacy_curtain_render::clear_curtain_artwork_cache,
        win_privacy_curtain_wnd::{
            destroy_curtain_windows, spawn_curtain_windows_for_all_monitors,
        },
    },
};

/// 定时巡检恢复入口：重复释放所有未确认恢复的资源，全部成功才进入 Off。
pub(super) fn recover_privacy_resources_on_gui_thread(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
) -> Result<(), InfraError> {
    let now = Instant::now();
    let token = with_lifecycle(|c| {
        if c.target() != PrivacyScreenMode::Off {
            c.force_target_off("恢复巡检强制目标为 Off", now)
        } else {
            PrivacyTransitionToken {
                generation: c.generation(),
                requested: PrivacyScreenMode::Off,
            }
        }
    });
    let result = teardown_and_confirm_on_gui_thread(curtain_hwnds, pending_reclaim, token, now);
    let resolved = with_lifecycle(|c| {
        publish_active_mode(c);
        c.phase() == PrivacyLifecyclePhase::Off
    });
    if result.is_ok() || resolved {
        crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
    }
    result
}

/// 统一拆卸并逐项确认资源恢复结果；任一项失败都保留账本、watchdog 与 RecoveryPending。
pub(super) fn teardown_and_confirm_on_gui_thread(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    _token: PrivacyTransitionToken,
    now: Instant,
) -> Result<(), InfraError> {
    let mut failures = Vec::new();
    with_lifecycle(|c| c.begin_all_recovery());
    let windows_res = destroy_all_curtain_windows(curtain_hwnds, pending_reclaim);
    if windows_res.is_ok() {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CurtainWindows));
        clear_curtain_artwork_cache();
        sync_tls_curtains(&[]);
    } else if let Err(err) = &windows_res {
        failures.push(err.to_string());
    }

    let report = release_true_power_off_and_cursor_detailed();
    let physical_confirmed = report.physical_display.is_confirmed();
    if report.takeover_released.is_ok() {
        with_lifecycle(|c| {
            c.confirm_resource_recovered(PrivacyResource::VirtualDisplaySlot);
            if physical_confirmed {
                c.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
            }
        });
    }
    if report.cursor_restored.is_ok() {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CursorHidden));
    }
    if physical_confirmed && report.ccd_watchdog_disarmed {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CcdWatchdog));
    }
    if report.cursor_watchdog_disarmed {
        with_lifecycle(|c| c.confirm_resource_recovered(PrivacyResource::CursorWatchdog));
    }
    if let Err(err) = report.combined() {
        failures.push(err.to_string());
    }

    let result = if failures.is_empty() {
        Ok(())
    } else {
        Err(gui_err(failures.join("；")))
    };
    let phase = with_lifecycle(|c| {
        let outcome = match &result {
            Ok(()) => Ok(()),
            Err(err) => Err(err.to_string()),
        };
        c.note_recovery_attempt(outcome, now)
    });
    with_lifecycle(publish_active_mode);
    if phase == PrivacyLifecyclePhase::Off {
        Ok(())
    } else {
        result
    }
}

/// 销毁当前幕布与待回收句柄；失败句柄保留在各自集合供后续巡检重试。
pub(super) fn destroy_all_curtain_windows(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
) -> Result<(), InfraError> {
    let mut failures = Vec::new();
    if let Err(err) = destroy_curtain_windows(curtain_hwnds) {
        failures.push(err.to_string());
    }
    let mut pending = std::mem::take(pending_reclaim);
    if let Err(err) = destroy_curtain_windows(&mut pending) {
        failures.push(err.to_string());
    }
    if !pending.is_empty() {
        pending_reclaim.extend(pending);
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(gui_err(failures.join("；")))
    }
}

/// 仅重试回收已脱离当前集合的旧幕布失败句柄；仅当活动/待回收集合同时为空才确认恢复。
pub(super) fn reclaim_pending_windows(curtain_hwnds: &[HWND], pending_reclaim: &mut Vec<HWND>) {
    let mut pending = std::mem::take(pending_reclaim);
    match destroy_curtain_windows(&mut pending) {
        Ok(()) => {
            if pending.is_empty() && curtain_hwnds.is_empty() {
                with_lifecycle(|c| {
                    c.confirm_resource_recovered(PrivacyResource::CurtainWindows);
                    publish_active_mode(c);
                });
            }
        }
        Err(err) => {
            warn!("旧防窥幕布句柄回收失败，已保留等待下一次重试：{err}");
            pending_reclaim.extend(pending);
        }
    }
}

/// 多屏拓扑热重排原子事务：先创建完整新幕布，成功后再销毁旧幕布并保留失败待回收句柄。
pub(super) fn try_rebuild_curtain_windows(
    hinstance: HINSTANCE,
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
) -> bool {
    let mut new_hwnds = match spawn_curtain_windows_for_all_monitors(hinstance, pending_reclaim) {
        Ok(hwnds) => hwnds,
        Err(err) => {
            warn!("多屏拓扑变化后创建新防窥幕布失败，已保留旧幕布并等待重试：{err}");
            return false;
        }
    };
    let old = std::mem::take(curtain_hwnds);
    let mut failed = Vec::new();
    for hwnd in old {
        if hwnd.is_invalid() {
            continue;
        }
        if unsafe { DestroyWindow(hwnd) }.is_err() {
            failed.push(hwnd);
        }
    }
    if !failed.is_empty() {
        warn!(
            "旧防窥幕布窗口销毁失败 {} 个，已保留至独立待回收集合继续重试",
            failed.len()
        );
        pending_reclaim.extend(failed);
    }
    *curtain_hwnds = std::mem::take(&mut new_hwnds);
    sync_tls_curtains(curtain_hwnds);
    true
}
