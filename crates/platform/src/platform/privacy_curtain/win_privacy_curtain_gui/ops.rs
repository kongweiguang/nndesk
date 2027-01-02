//! Windows 防窥保护幕模式应用、票据提交前/后回滚与补偿关闭步骤子模块。
//!
//! @author kongweiguang

use std::{sync::atomic::Ordering, time::Instant};

use nndesk_proto::PrivacyScreenMode;
use tracing::warn;
use windows::Win32::{
    Foundation::{HINSTANCE, HWND},
    Graphics::Gdi::{InvalidateRect, UpdateWindow},
};

use super::{
    ACTIVE_MODE_TAG, PrivacyApplyOutcome, active_mode, compensation_ticket, encode_mode_tag,
    gui_err, privacy_recovery_pending, publish_active_mode,
    teardown::{destroy_all_curtain_windows, teardown_and_confirm_on_gui_thread},
    win_privacy_curtain_hooks::{reset_hotkey_tracker, sync_tls_curtains},
    with_lifecycle,
};
use crate::{
    error::InfraError,
    platform::{
        privacy_lifecycle::{PrivacyLifecycleController, PrivacyResource, PrivacyTransitionToken},
        win_privacy_curtain::{
            apply_true_power_off_or_cursor_fallback, is_privacy_takeover_active,
        },
        win_privacy_curtain_render::clear_curtain_artwork_cache,
        win_privacy_curtain_wnd::spawn_curtain_windows_for_all_monitors,
    },
};

/// 按给定资源快照精确还原生命周期账本的正常持有集合，避免回滚/失效路径残留幽灵资源记录。
fn restore_lifecycle_resources(
    lifecycle: &mut PrivacyLifecycleController,
    resources: &[PrivacyResource],
) {
    for resource in [
        PrivacyResource::CurtainWindows,
        PrivacyResource::CursorHidden,
        PrivacyResource::CursorWatchdog,
        PrivacyResource::PhysicalDisplayTakeover,
        PrivacyResource::VirtualDisplaySlot,
        PrivacyResource::CcdWatchdog,
    ] {
        if resources.contains(&resource) {
            lifecycle.activate_resource(resource);
        } else {
            lifecycle.confirm_resource_recovered(resource);
        }
    }
}

/// 票据在副作用提交后失效时的 GUI 线程同步回滚：
/// 原为 Active 则恢复原模式与原幕布，原为 Off 则立即拆卸新建幕布与取色/光标资源。
pub(super) fn rollback_active_mode_on_gui_thread(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    token: PrivacyTransitionToken,
    prior_mode: PrivacyScreenMode,
    prior_resources: &[PrivacyResource],
) -> Result<(), InfraError> {
    if prior_mode == PrivacyScreenMode::Off {
        let now = Instant::now();
        let off_token =
            with_lifecycle(|c| c.force_target_off("票据在提交后失效，回滚关闭新建防窥幕布", now));
        return teardown_and_confirm_on_gui_thread(curtain_hwnds, pending_reclaim, off_token, now);
    }
    let restored = match apply_true_power_off_or_cursor_fallback(prior_mode) {
        Ok(restored) => restored,
        Err(err) => {
            let reason = format!("回滚原防窥模式失败，保留恢复责任待巡检：{err}");
            with_lifecycle(|c| {
                let _ = c.complete(token, Err(reason.clone()), Instant::now());
            });
            return Err(gui_err(reason));
        }
    };
    if restored != prior_mode {
        let reason = format!("回滚原防窥模式未确认：期望 {prior_mode:?}，实际 {restored:?}");
        with_lifecycle(|c| {
            let _ = c.complete(token, Err(reason.clone()), Instant::now());
        });
        return Err(gui_err(reason));
    }
    ACTIVE_MODE_TAG.store(encode_mode_tag(prior_mode), Ordering::Release);
    for &hwnd in curtain_hwnds.iter() {
        // SAFETY: hwnd 来自本 GUI 线程保留的活动幕布窗口集合。
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, true);
            let _ = UpdateWindow(hwnd);
        }
    }
    with_lifecycle(|c| {
        restore_lifecycle_resources(c, prior_resources);
        c.abort_uncommitted(token);
        publish_active_mode(c);
    });
    Ok(())
}

/// 新建幕布后票据失效：先销毁本轮新建窗口并恢复此前账本；销毁失败保留残留句柄并转入 RecoveryPending。
fn rollback_new_curtain_windows_after_stale_ticket(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    token: PrivacyTransitionToken,
    previously_active: &[PrivacyResource],
    ticket_error: &str,
) -> InfraError {
    let now = Instant::now();
    match destroy_all_curtain_windows(curtain_hwnds, pending_reclaim) {
        Ok(()) => {
            clear_curtain_artwork_cache();
            sync_tls_curtains(&[]);
            with_lifecycle(|c| {
                for resource in [
                    PrivacyResource::CurtainWindows,
                    PrivacyResource::CursorHidden,
                    PrivacyResource::CursorWatchdog,
                    PrivacyResource::PhysicalDisplayTakeover,
                    PrivacyResource::VirtualDisplaySlot,
                    PrivacyResource::CcdWatchdog,
                ] {
                    if !previously_active.contains(&resource) {
                        c.confirm_resource_recovered(resource);
                    }
                }
                c.abort_uncommitted(token);
            });
            gui_err(format!(
                "票据在创建原生幕布后失效，已销毁本轮新建资源：{ticket_error}"
            ))
        }
        Err(cleanup_err) => {
            sync_tls_curtains(curtain_hwnds);
            let reason = format!(
                "票据失效且回滚新建幕布失败，已保留残留句柄待巡检：{cleanup_err}（{ticket_error}）"
            );
            with_lifecycle(|c| {
                let _ = c.complete(token, Err(reason.clone()), now);
            });
            gui_err(reason)
        }
    }
}

/// 校验代次后执行一次模式切换；迟到/撤权命令立即转为补偿 Off。
pub(super) fn apply_mode_step(
    hinstance: HINSTANCE,
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    topology_rebuild_pending: &mut bool,
    token: PrivacyTransitionToken,
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
) -> Result<PrivacyApplyOutcome, InfraError> {
    if let Some(ticket) = ticket {
        ticket.check().map_err(|err| gui_err(err.to_string()))?;
    }
    let allowed = with_lifecycle(|c| c.can_apply(token));
    if !allowed {
        if ticket.is_some_and(|ticket| ticket.is_conditional_privacy_release()) {
            // 条件释放票据对应生命周期已换代时绝不触发补偿撤幕，直接按过期返回。
            *topology_rebuild_pending = false;
            return Err(gui_err("条件释放票据已过期，拒绝触碰新生命周期"));
        }
        compensate_off_on_gui_thread(
            hinstance,
            curtain_hwnds,
            pending_reclaim,
            token,
            compensation_ticket(ticket).as_ref(),
        );
        *topology_rebuild_pending = false;
        return Err(gui_err("防窥模式命令已过期或目标已撤销，已执行补偿关闭"));
    }
    reset_hotkey_tracker();

    if token.requested == PrivacyScreenMode::Off {
        let outcome = teardown_and_confirm_on_gui_thread(
            curtain_hwnds,
            pending_reclaim,
            token,
            Instant::now(),
        );
        if outcome.is_ok()
            && let Some(ticket) = ticket
        {
            ticket.record_outcome(false);
        }
        return outcome.map(|()| PrivacyApplyOutcome {
            effective: PrivacyScreenMode::Off,
            recovery_pending: privacy_recovery_pending(),
        });
    }

    let created_new_windows = curtain_hwnds.is_empty();
    let previously_active: Vec<PrivacyResource> = with_lifecycle(|c| {
        [
            PrivacyResource::CurtainWindows,
            PrivacyResource::CursorHidden,
            PrivacyResource::CursorWatchdog,
            PrivacyResource::PhysicalDisplayTakeover,
            PrivacyResource::VirtualDisplaySlot,
            PrivacyResource::CcdWatchdog,
        ]
        .into_iter()
        .filter(|resource| c.has_active_resource(*resource))
        .collect()
    });
    // 票据有效且首次系统副作用前登记全部可能持有的正常资源；外层唯一 complete 失败时会统一转入恢复责任。
    with_lifecycle(|c| {
        c.activate_resource(PrivacyResource::CurtainWindows);
        c.activate_resource(PrivacyResource::CursorHidden);
        c.activate_resource(PrivacyResource::CursorWatchdog);
        c.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
        c.activate_resource(PrivacyResource::VirtualDisplaySlot);
        c.activate_resource(PrivacyResource::CcdWatchdog);
    });

    if created_new_windows {
        let hwnds = spawn_curtain_windows_for_all_monitors(hinstance, pending_reclaim)?;
        *curtain_hwnds = hwnds;
        sync_tls_curtains(curtain_hwnds);
    } else {
        for &hwnd in curtain_hwnds.iter() {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, true);
                let _ = UpdateWindow(hwnd);
            }
        }
    }

    if let Some(ticket) = ticket
        && let Err(err) = ticket.check()
    {
        if created_new_windows {
            return Err(rollback_new_curtain_windows_after_stale_ticket(
                curtain_hwnds,
                pending_reclaim,
                token,
                &previously_active,
                &err.to_string(),
            ));
        }
        // 二次切换尚未发生实质模式变更时撤销预先登记的资源槽，避免幽灵资源污染账本。
        with_lifecycle(|c| restore_lifecycle_resources(c, &previously_active));
        return Err(gui_err(err.to_string()));
    }
    let prior_mode = active_mode();
    let actual = match apply_true_power_off_or_cursor_fallback(token.requested) {
        Ok(actual) => actual,
        Err(err) => {
            // 新建幕布后若底层熄屏/光标隐藏失败，必须同步销毁新建全屏黑幕再交还错误，避免屏幕被黑幕卡死。
            if created_new_windows {
                let _ = destroy_all_curtain_windows(curtain_hwnds, pending_reclaim);
                clear_curtain_artwork_cache();
                sync_tls_curtains(&[]);
            } else {
                with_lifecycle(|c| restore_lifecycle_resources(c, &previously_active));
            }
            return Err(err);
        }
    };
    // GUI 线程已确定真实生效模式（含真熄屏失败回退黑幕）：必须在返回调用方前立即更新绘制模式标签，
    // 否则首次创建窗口时 ACTIVE_MODE_TAG 仍为 Off，紧跟的 WM_PAINT 会把幕布错误绘制成纯黑。
    ACTIVE_MODE_TAG.store(encode_mode_tag(actual), Ordering::Release);
    for &hwnd in curtain_hwnds.iter() {
        // SAFETY: hwnd 来自本 GUI 线程刚创建并保留的活动幕布窗口集合。
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, true);
            let _ = UpdateWindow(hwnd);
        }
    }
    let takeover_active = is_privacy_takeover_active();
    with_lifecycle(|c| {
        if takeover_active && actual == PrivacyScreenMode::MonitorPowerOff {
            c.confirm_resource_recovered(PrivacyResource::CursorHidden);
            c.confirm_resource_recovered(PrivacyResource::CursorWatchdog);
        } else {
            c.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
            c.confirm_resource_recovered(PrivacyResource::VirtualDisplaySlot);
            c.confirm_resource_recovered(PrivacyResource::CcdWatchdog);
        }
    });

    if let Some(ticket) = ticket {
        if ticket.is_compensating() {
            ticket.record_outcome(actual != PrivacyScreenMode::Off);
        } else if !ticket.try_commit_effect(actual != PrivacyScreenMode::Off) {
            if prior_mode != PrivacyScreenMode::Off {
                rollback_active_mode_on_gui_thread(
                    curtain_hwnds,
                    pending_reclaim,
                    token,
                    prior_mode,
                    &previously_active,
                )?;
            } else {
                let release = apply_true_power_off_or_cursor_fallback(PrivacyScreenMode::Off);
                if let Err(release_err) = release {
                    let reason =
                        format!("安全命令提交前票据已失效且回滚熄屏资源失败：{release_err}");
                    with_lifecycle(|c| {
                        let _ = c.complete(token, Err(reason.clone()), Instant::now());
                    });
                    return Err(gui_err(reason));
                }
                // 首次开启（prior_mode == Off）回滚：ACTIVE_MODE_TAG 在原子提交前已写入非 Off，
                // 销毁窗口并 abort_uncommitted 后必须同步重置回 prior_mode，
                // 否则幕布已撤但主控仍读到开启态。
                ACTIVE_MODE_TAG.store(encode_mode_tag(prior_mode), Ordering::Release);
                return Err(rollback_new_curtain_windows_after_stale_ticket(
                    curtain_hwnds,
                    pending_reclaim,
                    token,
                    &previously_active,
                    "安全命令提交前票据已失效",
                ));
            }
            return Err(gui_err(
                "安全命令提交前票据已失效，已本地回滚原 Windows 防窥模式",
            ));
        }
    }
    Ok(PrivacyApplyOutcome {
        effective: actual,
        recovery_pending: with_lifecycle(|c| c.recovery_pending()),
    })
}

/// 补偿关闭：尝试恢复全部资源，失败则保持 RecoveryPending 由巡检定时器持续兜底。
pub(super) fn compensate_off_on_gui_thread(
    _hinstance: HINSTANCE,
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
    token: PrivacyTransitionToken,
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
) {
    if let Some(ticket) = ticket {
        if let Err(err) = ticket.check() {
            warn!("补偿关闭票据代次已失效，拒绝执行旧代次副作用：{err}");
            return;
        }
    } else if !with_lifecycle(|c| {
        c.generation() == token.generation && c.target() == PrivacyScreenMode::Off
    }) {
        warn!("内部补偿关闭已过期或被更新防窥代次接管，跳过旧代清理");
        return;
    }
    let now = Instant::now();
    let result = teardown_and_confirm_on_gui_thread(curtain_hwnds, pending_reclaim, token, now);
    match result {
        Ok(()) => {
            if let Some(ticket) = ticket {
                ticket.record_outcome(false);
            }
        }
        Err(err) => {
            warn!("防窥补偿关闭未完全确认，已保留恢复责任继续重试：{err}");
        }
    }
    with_lifecycle(publish_active_mode);
}
