//! macOS 两阶段零泄密防窥切换执行逻辑（`prepare_hidden -> sync_exclude -> reveal`）。
//!
//! 拆分自 `power/mac_power.rs`，隔离带票据复核的两阶段事务与撤销判断。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_proto::PrivacyScreenMode;

use super::MacPowerControl;
use crate::{
    error::InfraError,
    platform::{
        mac_privacy_curtain::{
            current_mac_privacy_layout_epoch, hide_mac_privacy_curtain,
            prepare_mac_privacy_curtain_hidden, reveal_mac_privacy_curtain_effective_with_ticket,
        },
        privacy_lifecycle::{
            PrivacyCompletionDecision, PrivacyLifecycleController, PrivacyLifecyclePhase,
            PrivacyResource,
        },
    },
};

/// 判定一次 macOS 隐私命令是否已被撤销：仅看生命周期代次/目标与取消凭证，
/// 绝不使用尚未提交的实际模式槽，避免首次从 Off 开启在显影前被误判为撤销。
pub fn mac_privacy_command_revoked(
    lifecycle: &PrivacyLifecycleController,
    token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
) -> bool {
    !(lifecycle.can_apply(token) && lifecycle.target() != PrivacyScreenMode::Off)
}

fn record_mac_privacy_effect_outcome(
    ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
    active: bool,
) {
    match ticket {
        Some(ticket) => ticket.record_outcome(active),
        None => nndesk_session_core::record_platform_security_effect_outcome(active),
    }
}

fn mac_privacy_ticket_error(err: nndesk_session_core::AppError) -> InfraError {
    InfraError::SystemControl {
        action: "privacy_screen",
        reason: err.to_string(),
    }
}

impl MacPowerControl {
    /// 执行两阶段零泄密防窥或真熄屏切换：`prepare_hidden(alpha=0) -> sync_exclude(&window_ids) -> reveal_curtain(alpha=1)`。
    pub fn apply_two_phase_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        self.apply_two_phase_privacy_mode_inner(mode, None)
    }

    /// 带显式安全命令票据的两阶段防窥切换，票据在准备、同步完成与真正显影/撤幕前均复核。
    pub fn apply_two_phase_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        self.apply_two_phase_privacy_mode_inner(mode, Some(ticket))
    }

    fn apply_two_phase_privacy_mode_inner(
        &self,
        mode: PrivacyScreenMode,
        ticket: Option<&nndesk_session_core::SecurityCommandTicket>,
    ) -> Result<(), InfraError> {
        match ticket {
            Some(ticket) => ticket.check().map_err(|err| InfraError::SystemControl {
                action: "privacy_screen",
                reason: err.to_string(),
            })?,
            None => {
                nndesk_session_core::ensure_platform_security_effect_allowed().map_err(|err| {
                    InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: err.to_string(),
                    }
                })?
            }
        }
        if mode == PrivacyScreenMode::Off {
            self.resync_coordinator.cancel();
        }
        let Ok(_serial) = self.layout_lock.lock() else {
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥布局事务锁已中毒".to_owned(),
            });
        };
        // 拿布局串行锁后先校验票据再决定是否 begin：过期票据不得创建/污染全局生命周期事务。
        if let Some(ticket) = ticket
            && let Err(err) = ticket.check()
        {
            return Err(mac_privacy_ticket_error(err));
        }
        let now = std::time::Instant::now();
        let token = self
            .lifecycle()
            .lock()
            .map(|mut c| c.begin(mode, now))
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥生命周期锁已中毒".to_owned(),
            })?;
        if mode == PrivacyScreenMode::Off {
            self.resync_coordinator.cancel();
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                if let Ok(mut lifecycle) = self.lifecycle().lock() {
                    lifecycle.abort_uncommitted(token);
                }
                return Err(mac_privacy_ticket_error(err));
            }
            if let Ok(mut guard) = self.active_privacy_mode.lock() {
                *guard = PrivacyScreenMode::Off;
            }
            let _ = self.lifecycle().lock().map(|mut c| c.begin_all_recovery());
            let hide_res = hide_mac_privacy_curtain();
            let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
            match hide_res {
                Ok(()) => {
                    self.actual_gamma_dark.store(false, Ordering::Release);
                    self.actual_cursor_hidden.store(false, Ordering::Release);
                    for resource in [
                        PrivacyResource::CurtainWindows,
                        PrivacyResource::CursorHidden,
                        PrivacyResource::PhysicalDisplayTakeover,
                        PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.complete(token, Ok(PrivacyScreenMode::Off), now);
                    lc.note_recovery_attempt(Ok(()), now);
                    if let Ok(mut f) = self.privacy_failure.lock() {
                        *f = None;
                    }
                    record_mac_privacy_effect_outcome(ticket, false);
                    Ok(())
                }
                Err(err) => {
                    self.actual_gamma_dark.store(false, Ordering::Release);
                    let _ = lc.complete(token, Err(err.to_string()), now);
                    if let Ok(mut f) = self.privacy_failure.lock() {
                        *f = Some(err.to_string());
                    }
                    Err(err)
                }
            }
        } else {
            self.resync_coordinator.cancel();
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                if let Ok(mut lifecycle) = self.lifecycle().lock() {
                    lifecycle.abort_uncommitted(token);
                }
                return Err(mac_privacy_ticket_error(err));
            }
            let Some(ref sync_fn) = self.privacy_exclusion_sync else {
                let err = InfraError::Unsupported {
                    feature: "privacy_screen",
                    reason: "macOS 防窥需绑定 ScreenCapturer 窗口排除协调器以防黑幕采入推流"
                        .to_owned(),
                };
                // 尚未触碰任何原生 OS 资源，必须直接回退未提交事务而不滞留 RecoveryPending。
                if let Ok(mut f) = self.privacy_failure.lock() {
                    *f = Some(err.to_string());
                }
                if let Ok(mut lifecycle) = self.lifecycle().lock() {
                    lifecycle.abort_uncommitted(token);
                }
                return Err(err);
            };
            let prior_slot_mode = self.privacy_screen_mode();
            let prior_mode = if prior_slot_mode != PrivacyScreenMode::Off {
                prior_slot_mode
            } else {
                self.lifecycle()
                    .lock()
                    .map(|c| c.effective_mode())
                    .unwrap_or(PrivacyScreenMode::Off)
            };
            let had_prior_active = prior_mode != PrivacyScreenMode::Off;
            let (window_ids, layout_epoch) = match prepare_mac_privacy_curtain_hidden(mode) {
                Ok(prepared) => prepared,
                Err(err) => {
                    if let Some(ticket) = ticket
                        && let Err(ticket_err) = ticket.check()
                    {
                        if let Ok(mut lifecycle) = self.lifecycle().lock() {
                            lifecycle.abort_uncommitted(token);
                        }
                        return Err(mac_privacy_ticket_error(ticket_err));
                    }
                    // `prepare` 失败尚未创建有效透明窗口，同样直接取消未提交事务，避免虚假 RecoveryPending。
                    if let Ok(mut f) = self.privacy_failure.lock() {
                        *f = Some(err.to_string());
                    }
                    if let Ok(mut lifecycle) = self.lifecycle().lock() {
                        lifecycle.abort_uncommitted(token);
                    }
                    return Err(err);
                }
            };
            {
                let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
                lc.activate_resource(PrivacyResource::CurtainWindows);
                lc.activate_resource(PrivacyResource::CursorHidden);
                lc.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
                lc.activate_resource(PrivacyResource::CcdWatchdog);
            }
            if let Err(err) = sync_fn(&window_ids) {
                if let Some(ticket) = ticket
                    && let Err(ticket_err) = ticket.check()
                {
                    // 已创建隐藏幕布/热键：票据失效必须先回滚销毁本轮原生资源，失败保留 RecoveryPending。
                    self.rollback_stale_enable_after_prepare(
                        layout_epoch,
                        token,
                        now,
                        had_prior_active,
                        prior_mode,
                    );
                    return Err(mac_privacy_ticket_error(ticket_err));
                }
                // 采集排除等待期间若已被新拓扑代次接管：回滚旧事务并收尾生命周期，绝不残留 Enabling。
                if layout_epoch != current_mac_privacy_layout_epoch() {
                    let reason = "macOS 防窥首次开启期间布局代次已推进，已回滚旧代事务";
                    self.rollback_or_cleanup_enable_failure(
                        layout_epoch,
                        token,
                        now,
                        had_prior_active,
                        prior_mode,
                        reason,
                    );
                    return Err(InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: format!("{reason}：{err}"),
                    });
                }
                self.rollback_or_cleanup_enable_failure(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                    &err.to_string(),
                );
                return Err(err);
            }
            // 排除同步是异步等待窗口：返回后必须复核凭证与目标代次，过期票据先回滚本轮已创建资源。
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                self.rollback_stale_enable_after_prepare(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                );
                return Err(mac_privacy_ticket_error(err));
            }
            if layout_epoch != current_mac_privacy_layout_epoch() {
                let reason = "macOS 防窥首次开启期间布局代次已更新，已回滚旧代开启事务";
                self.rollback_or_cleanup_enable_failure(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                    reason,
                );
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: reason.to_owned(),
                });
            }
            if self.privacy_command_revoked(token) {
                return Err(self.compensate_revoked_privacy_enable(layout_epoch, token, now));
            }
            let actual = match reveal_mac_privacy_curtain_effective_with_ticket(
                layout_epoch,
                mode,
                self.privacy_hide_cursor,
                ticket,
            ) {
                Ok(actual) => actual,
                Err(err) => {
                    let reveal_cancelled = matches!(
                        &err,
                        InfraError::SystemControl { action, .. }
                            if *action == "mac_privacy_reveal_cancelled"
                    );
                    let ticket_stale = ticket.is_some_and(|ticket| ticket.check().is_err());
                    if reveal_cancelled || ticket_stale {
                        // AppKit 主线程显影前已识别票据过期：先回滚隐藏幕布/热键，再返回票据错误。
                        self.rollback_stale_enable_after_prepare(
                            layout_epoch,
                            token,
                            now,
                            had_prior_active,
                            prior_mode,
                        );
                        return Err(err);
                    }
                    if layout_epoch != current_mac_privacy_layout_epoch() {
                        let reason = "macOS 防窥首次开启期间布局代次已推进，已回滚显影失败事务";
                        self.rollback_or_cleanup_enable_failure(
                            layout_epoch,
                            token,
                            now,
                            had_prior_active,
                            prior_mode,
                            reason,
                        );
                        return Err(InfraError::SystemControl {
                            action: "privacy_screen",
                            reason: format!("{reason}：{err}"),
                        });
                    }
                    self.rollback_or_cleanup_enable_failure(
                        layout_epoch,
                        token,
                        now,
                        had_prior_active,
                        prior_mode,
                        &err.to_string(),
                    );
                    return Err(err);
                }
            };
            if let Some(ticket) = ticket
                && let Err(err) = ticket.check()
            {
                // 显影后票据失效：先恢复原活跃模式或回滚新建资源；本票据未提交全局状态，不触发外层 Off 补偿。
                self.rollback_stale_enable_after_prepare(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                );
                return Err(mac_privacy_ticket_error(err));
            }
            if layout_epoch != current_mac_privacy_layout_epoch() {
                let reason = "macOS 防窥显影期间布局代次已更新，已回滚旧代显影事务";
                self.rollback_or_cleanup_enable_failure(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                    reason,
                );
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: reason.to_owned(),
                });
            }
            // 显影期间若发生紧急退出/目标撤销，立即回滚布局并撤幕补偿，绝不提交迟到模式。
            if self.privacy_command_revoked(token) {
                return Err(self.compensate_revoked_privacy_enable(layout_epoch, token, now));
            }
            if let Some(ticket) = ticket
                && !ticket.is_compensating()
                && !ticket.try_commit_effect(actual != PrivacyScreenMode::Off)
            {
                self.rollback_stale_enable_after_prepare(
                    layout_epoch,
                    token,
                    now,
                    had_prior_active,
                    prior_mode,
                );
                return Err(mac_privacy_ticket_error(
                    nndesk_session_core::AppError::InvalidState(
                        "安全命令提交前票据已失效，已本地回滚原 macOS 防窥模式".to_owned(),
                    ),
                ));
            }
            let gamma_dark = actual == PrivacyScreenMode::MonitorPowerOff;
            self.actual_gamma_dark.store(gamma_dark, Ordering::Release);
            self.actual_cursor_hidden.store(
                self.privacy_hide_cursor && actual != PrivacyScreenMode::Off,
                Ordering::Release,
            );
            if let Ok(mut guard) = self.active_privacy_mode.lock() {
                *guard = actual;
            }
            if let Ok(mut f) = self.privacy_failure.lock() {
                *f = None;
            }
            let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
            lc.activate_resource(PrivacyResource::CurtainWindows);
            if self.privacy_hide_cursor {
                lc.activate_resource(PrivacyResource::CursorHidden);
            }
            if actual == PrivacyScreenMode::MonitorPowerOff {
                lc.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
                lc.activate_resource(PrivacyResource::CcdWatchdog);
            } else {
                lc.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
                lc.confirm_resource_recovered(PrivacyResource::CcdWatchdog);
            }
            match lc.complete(token, Ok(actual), now) {
                PrivacyCompletionDecision::Applied {
                    phase: PrivacyLifecyclePhase::Active,
                    effective,
                } if effective != PrivacyScreenMode::Off => {
                    drop(lc);
                    if ticket.is_none() {
                        record_mac_privacy_effect_outcome(None, true);
                    }
                    Ok(())
                }
                _ => Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "macOS 防窥显影后状态未确认".to_owned(),
                }),
            }
        }
    }
}
