//! Windows `SystemControlAdapter` 隐私防窥模式切换与紧急锁屏退出方法实现。
//!
//! 拆分自 `power/win_power.rs`，隔离串行锁下的票据原子提交/回滚与物理 `Ctrl+Alt+P` 紧急退出顺序保障。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_proto::PrivacyScreenMode;

use super::SystemControlAdapter;
use crate::error::InfraError;

/// 隐私屏模式切换平台串行锁：保证“条件归属校验 + 真正 OS 关闭/开启”对其他 owner 接管原子。
static PRIVACY_MODE_SERIAL: Mutex<()> = Mutex::new(());

impl SystemControlAdapter {
    /// 精细切换本机隐私防窥模式，并记录底层实际生效模式（回退时不再伪报请求目标）。
    pub fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        let _serial = PRIVACY_MODE_SERIAL
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "Windows 隐私屏平台串行锁已中毒".to_owned(),
            })?;
        self.ensure_security_effect_generation()?;
        self.backend.set_privacy_mode(mode)?;
        let effective = self.backend.effective_privacy_mode(mode);
        self.lock_state()?.privacy_mode = effective;
        nndesk_session_core::record_platform_security_effect_outcome(
            effective != PrivacyScreenMode::Off,
        );
        Ok(())
    }

    /// 带显式代次票据的隐私屏切换：在平台副作用前校验并把真实生效模式登记回票据。
    pub fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        ticket.check().map_err(|err| InfraError::SystemControl {
            action: "security_command",
            reason: err.to_string(),
        })?;
        let _serial = PRIVACY_MODE_SERIAL
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "Windows 隐私屏平台串行锁已中毒".to_owned(),
            })?;
        ticket.check().map_err(|err| InfraError::SystemControl {
            action: "security_command",
            reason: err.to_string(),
        })?;
        let prior_mode = self.privacy_screen_mode();
        self.backend.set_privacy_mode_with_ticket(mode, ticket)?;
        let effective = self.backend.effective_privacy_mode(mode);
        if ticket.is_compensating() {
            self.lock_state()?.privacy_mode = effective;
            ticket.record_outcome(effective != PrivacyScreenMode::Off);
        } else if !ticket.try_commit_effect(effective != PrivacyScreenMode::Off) {
            // 原子提交失败：在平台串行锁内回滚到 prior_mode，且保持 effect_committed=false。
            self.backend.set_privacy_mode(prior_mode)?;
            let restored = self.backend.effective_privacy_mode(prior_mode);
            self.lock_state()?.privacy_mode = restored;
            return Err(InfraError::InvalidInput {
                field: "security_command_generation",
                reason: "安全命令提交前票据已失效，已本地回滚原隐私模式".to_owned(),
            });
        } else {
            self.lock_state()?.privacy_mode = effective;
        }
        Ok(())
    }

    /// 带显式代次票据的旧式隐私屏开关兼容入口。
    pub fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.set_privacy_mode_with_ticket(mode, ticket)
    }

    /// 开启或关闭本机隐私防窥黑屏（默认委托 `BlackoutCurtain` / `Off`）。
    pub fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.set_privacy_mode(mode)
    }

    /// 执行被控端物理 `Ctrl+Alt+P` 紧急退出防窥：**严格按「先执行 `LockWorkStation` -> 解锁键鼠 -> 撤掉防窥幕」**顺序执行，
    /// 杜绝在关闭防窥幕瞬间暴露未锁定的物理桌面；若未处于防窥态则幂等空操作返回 `Ok(())`。
    pub fn emergency_exit_privacy_and_lock(&self) -> Result<(), InfraError> {
        let (was_privacy, was_input_locked) = {
            let guard = self.lock_state()?;
            (
                guard.privacy_mode != PrivacyScreenMode::Off,
                guard.input_locked,
            )
        };
        if !was_privacy {
            return Ok(());
        }

        let lock_res = self.backend.lock_screen();
        if was_input_locked {
            let unlock_res = self.force_release_remote_input();
            if unlock_res.is_ok() {
                self.lock_state()?.input_locked = false;
            }
        }
        let curtain_res = self.set_privacy_mode(PrivacyScreenMode::Off);
        lock_res?;
        curtain_res
    }

    /// 查询隐私屏是否处于待恢复/失败状态（Windows 以统一生命周期账本为准）。
    pub fn privacy_recovery_pending(&self) -> bool {
        #[cfg(windows)]
        {
            crate::platform::win_privacy_curtain::windows_privacy_recovery_pending()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 查询当前是否处于任意隐私防窥保护状态。
    pub fn is_privacy_screen_enabled(&self) -> bool {
        self.privacy_screen_mode() != PrivacyScreenMode::Off
    }

    /// 查询当前激活的精细隐私防窥模式（Windows 以底层统一控制器的实际生效模式为准）。
    pub fn privacy_screen_mode(&self) -> PrivacyScreenMode {
        let state_mode = self
            .state
            .lock()
            .map(|g| g.privacy_mode)
            .unwrap_or(PrivacyScreenMode::Off);
        self.backend.effective_privacy_mode(state_mode)
    }
}
