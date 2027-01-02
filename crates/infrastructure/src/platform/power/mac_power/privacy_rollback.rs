//! macOS 两阶段防窥切换失败/撤销/票据过期时的布局回滚与补偿撤幕逻辑。
//!
//! 拆分自 `power/mac_power.rs`，保证失败路径不暴露物理桌面且资源恢复状态严格闭环。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_domain::PrivacyScreenMode;

use super::{MacPowerControl, privacy_apply::mac_privacy_command_revoked};
use crate::{
    error::InfraError,
    platform::{
        mac_privacy_curtain::{
            current_mac_privacy_layout_epoch, hide_mac_privacy_curtain,
            reveal_mac_privacy_curtain_effective, rollback_mac_privacy_layout,
        },
        privacy_lifecycle::PrivacyResource,
    },
};

impl MacPowerControl {
    /// 票据在 prepare/sync/reveal 后失效时先销毁本轮新建窗口与热键；回滚失败则由 complete 保留 RecoveryPending。
    pub(super) fn rollback_stale_enable_after_prepare(
        &self,
        layout_epoch: u64,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        now: std::time::Instant,
        had_prior_active: bool,
        prior_mode: PrivacyScreenMode,
    ) {
        rollback_mac_privacy_layout(layout_epoch);
        if had_prior_active {
            match reveal_mac_privacy_curtain_effective(
                current_mac_privacy_layout_epoch(),
                prior_mode,
                self.privacy_hide_cursor,
            ) {
                Ok(actual) => {
                    self.actual_gamma_dark.store(
                        actual == PrivacyScreenMode::MonitorPowerOff,
                        Ordering::Release,
                    );
                    self.actual_cursor_hidden.store(
                        self.privacy_hide_cursor && actual != PrivacyScreenMode::Off,
                        Ordering::Release,
                    );
                    if let Ok(mut mode) = self.active_privacy_mode.lock() {
                        *mode = actual;
                    }
                    if let Ok(mut failure) = self.privacy_failure.lock() {
                        *failure = None;
                    }
                    if let Ok(mut lifecycle) = self.lifecycle().lock() {
                        lifecycle.abort_uncommitted(token);
                    }
                }
                Err(err) => {
                    let reason =
                        format!("票据失效回滚原 macOS 防窥模式失败，保留恢复责任待巡检：{err}");
                    self.mark_apply_failed(token, &reason, now);
                }
            }
            return;
        }
        match hide_mac_privacy_curtain() {
            Ok(()) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                if let Ok(mut failure) = self.privacy_failure.lock() {
                    *failure = None;
                }
                if let Ok(mut lc) = self.lifecycle().lock() {
                    for resource in [
                        PrivacyResource::CurtainWindows,
                        PrivacyResource::CursorHidden,
                        PrivacyResource::PhysicalDisplayTakeover,
                        PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    lc.abort_uncommitted(token);
                }
            }
            Err(err) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                let reason =
                    format!("票据失效且回滚新建 macOS 防窥资源失败，保留恢复责任待巡检：{err}");
                self.mark_apply_failed(token, &reason, now);
            }
        }
    }

    /// 开启/切换失败后统一收尾：
    /// 已有活跃防窥幕时优先恢复 `prior_mode` 防止物理屏幕瞬间暴露，失败再撤幕并同步归零 `active_privacy_mode`；
    /// 首次开启失败且撤幕完全成功时立即确认资源恢复并退出 `RecoveryPending`，绝不无端锁死恢复状态。
    pub(super) fn rollback_or_cleanup_enable_failure(
        &self,
        layout_epoch: u64,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        now: std::time::Instant,
        had_prior_active: bool,
        prior_mode: PrivacyScreenMode,
        reason: &str,
    ) {
        rollback_mac_privacy_layout(layout_epoch);
        if had_prior_active {
            match reveal_mac_privacy_curtain_effective(
                current_mac_privacy_layout_epoch(),
                prior_mode,
                self.privacy_hide_cursor,
            ) {
                Ok(actual) => {
                    self.actual_gamma_dark.store(
                        actual == PrivacyScreenMode::MonitorPowerOff,
                        Ordering::Release,
                    );
                    self.actual_cursor_hidden.store(
                        self.privacy_hide_cursor && actual != PrivacyScreenMode::Off,
                        Ordering::Release,
                    );
                    if let Ok(mut mode) = self.active_privacy_mode.lock() {
                        *mode = actual;
                    }
                    if let Ok(mut failure) = self.privacy_failure.lock() {
                        *failure = Some(reason.to_owned());
                    }
                    if let Ok(mut lc) = self.lifecycle().lock() {
                        if actual != PrivacyScreenMode::MonitorPowerOff {
                            lc.confirm_resource_recovered(PrivacyResource::PhysicalDisplayTakeover);
                            lc.confirm_resource_recovered(PrivacyResource::CcdWatchdog);
                        }
                        lc.abort_uncommitted(token);
                    }
                    return;
                }
                Err(restore_err) => {
                    tracing::warn!(
                        "macOS 模式切换失败后回滚原防窥模式失败，转入全量撤幕：{restore_err}"
                    );
                }
            }
        }
        match hide_mac_privacy_curtain() {
            Ok(()) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                if let Ok(mut mode) = self.active_privacy_mode.lock() {
                    *mode = PrivacyScreenMode::Off;
                }
                if let Ok(mut f) = self.privacy_failure.lock() {
                    *f = Some(reason.to_owned());
                }
                let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
                for resource in [
                    PrivacyResource::CurtainWindows,
                    PrivacyResource::CursorHidden,
                    PrivacyResource::PhysicalDisplayTakeover,
                    PrivacyResource::CcdWatchdog,
                ] {
                    lc.confirm_resource_recovered(resource);
                }
                let _ = lc.complete(token, Err(reason.to_owned()), now);
                if !lc.ledger().needs_cleanup_on_exit() {
                    let _ = lc.note_recovery_attempt(Ok(()), now);
                }
            }
            Err(err) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                let combined = format!("{reason}；撤除残留幕布失败：{err}");
                self.mark_apply_failed(token, &combined, now);
                if let Ok(mut lc) = self.lifecycle().lock() {
                    lc.note_layout_failure(err.to_string(), now);
                }
            }
        }
    }

    pub(super) fn mark_apply_failed(
        &self,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        reason: &str,
        now: std::time::Instant,
    ) {
        let mut lc = self.lifecycle().lock().unwrap_or_else(|p| p.into_inner());
        let _ = lc.complete(token, Err(reason.to_owned()), now);
        if let Ok(mut f) = self.privacy_failure.lock() {
            *f = Some(reason.to_owned());
        }
    }

    /// 判断一次两阶段开启代次是否仍为当前有效命令（目标仍非 Off 且模式未被紧急重置）。
    pub(super) fn privacy_command_revoked(
        &self,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
    ) -> bool {
        let lifecycle_ok = self
            .lifecycle()
            .lock()
            .map(|c| !mac_privacy_command_revoked(&c, token))
            .unwrap_or(false);
        !lifecycle_ok
    }

    /// 对已撤销但已进入准备/显影的开启事务执行布局回滚、撤幕与 Gamma/光标补偿恢复。
    pub(super) fn compensate_revoked_privacy_enable(
        &self,
        layout_epoch: u64,
        token: crate::platform::privacy_lifecycle::PrivacyTransitionToken,
        now: std::time::Instant,
    ) -> InfraError {
        rollback_mac_privacy_layout(layout_epoch);
        match hide_mac_privacy_curtain() {
            Ok(()) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                self.actual_cursor_hidden.store(false, Ordering::Release);
                if let Ok(mut mode) = self.active_privacy_mode.lock() {
                    *mode = PrivacyScreenMode::Off;
                }
                if let Ok(mut lc) = self.lifecycle().lock() {
                    for resource in [
                        PrivacyResource::CurtainWindows,
                        PrivacyResource::CursorHidden,
                        PrivacyResource::PhysicalDisplayTakeover,
                        PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.note_recovery_attempt(Ok(()), now);
                }
                InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "防窥命令已撤销，已回滚布局并补偿关闭迟到显影".to_owned(),
                }
            }
            Err(err) => {
                self.actual_gamma_dark.store(false, Ordering::Release);
                let reason = format!("防窥命令已撤销且补偿撤幕失败：{err}");
                self.mark_apply_failed(token, &reason, now);
                InfraError::SystemControl {
                    action: "privacy_screen",
                    reason,
                }
            }
        }
    }
}
