//! Windows 电源与安全系统控制适配：锁屏、注销、重启、关机、SendSAS、键鼠锁定、防窥幕及紧急锁屏退出。
//!
//! 安全红线：
//! - 底层权限拒绝如实透传为强类型错误，绝不返回假成功；
//! - `InputLockGuard` 与 `SessionSystemControlGuard` 在 `Drop` 时强制解除输入锁定、关闭防窥黑幕并还原静音原态；
//! - 被控端物理紧急退出（`emergency_exit_privacy_and_lock`）严格保证**先执行 `lock_screen` (`LockWorkStation`) 再关闭防窥幕**，防撤幕瞬间偷窥。
//!
//! @author kongweiguang

mod audio;
mod port;
mod privacy;

use std::sync::{Arc, Mutex};

use nndesk_proto::PrivacyScreenMode;
use nndesk_session_core::RemotePowerAction;

use self::audio::WinHostAudioMute;
#[cfg(windows)]
use crate::platform::win_privacy_curtain::register_privacy_emergency_exit_callback;
pub use crate::platform::{
    win_autostart_sleep::{
        WINDOWS_AUTOSTART_VALUE_NAME, WINDOWS_RUN_SUBKEY, WindowsAutoStart,
        WindowsPermissionChecker, WindowsSleepInhibitor, build_windows_autostart_command,
        classify_windows_autostart_command, evaluate_windows_permissions,
        parse_windows_autostart_parts, parse_windows_command_line,
        windows_autostart_command_for_mode, windows_autostart_needs_reconcile,
    },
    win_power_backend::{
        HostAudioMuteBaseline, SOFTWARE_SAS_ALLOW_ALL, SOFTWARE_SAS_ALLOW_EASE_OF_ACCESS,
        SOFTWARE_SAS_ALLOW_SERVICES, SOFTWARE_SAS_GENERATION_VALUE, SystemControlBackend,
        WINDOWS_POLICIES_SYSTEM_SUBKEY, WindowsSystemControlBackend, apply_host_mute_endpoints,
        dedup_host_audio_endpoints, plan_software_sas_generation_update, windows_host_capabilities,
    },
};
use crate::{error::InfraError, platform::viewport_ledger::HostViewportFitController};

#[derive(Default)]
struct SystemControlState {
    input_locked: bool,
    privacy_mode: PrivacyScreenMode,
}

/// 生产级系统电源与安全控制适配器：封装可注入后端、防窥紧急锁屏退出与 RAII 回滚守卫。
#[derive(Clone)]
pub struct SystemControlAdapter {
    backend: Arc<dyn SystemControlBackend>,
    state: Arc<Mutex<SystemControlState>>,
    host_audio: WinHostAudioMute,
    viewport_fit: Arc<HostViewportFitController>,
    /// 生产 Windows 适配器始终以全局物理输入锁账本为权威，绝不回退陈旧 `state.input_locked`。
    #[cfg(windows)]
    use_physical_input_ledger: bool,
}

impl Default for SystemControlAdapter {
    fn default() -> Self {
        Self::system()
    }
}

/// 将平台提交后的锁状态归并到账本：Windows 解除锁定时以全局物理输入锁账本是否仍持有为准，其他平台直接采用提交结果。
fn resolved_input_locked_ledger_state(locked: bool) -> bool {
    #[cfg(windows)]
    {
        locked
            || crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .has_active_lock()
    }
    #[cfg(not(windows))]
    {
        locked
    }
}

impl SystemControlAdapter {
    /// 构造绑定真实 Win32 系统的生产控制适配器，并连接物理 `Ctrl+Alt+P` 紧急退出状态回调。
    pub fn system() -> Self {
        let adapter = Self {
            backend: Arc::new(WindowsSystemControlBackend),
            state: Arc::new(Mutex::new(SystemControlState::default())),
            host_audio: WinHostAudioMute::default(),
            viewport_fit: Arc::new(HostViewportFitController::new()),
            #[cfg(windows)]
            use_physical_input_ledger: true,
        };
        #[cfg(windows)]
        {
            let shared_state = Arc::clone(&adapter.state);
            register_privacy_emergency_exit_callback(Some(Arc::new(move || {
                if let Ok(mut guard) = shared_state.lock() {
                    guard.input_locked = false;
                    guard.privacy_mode = PrivacyScreenMode::Off;
                }
            })));
        }
        adapter
    }

    /// 注入自定义系统控制后端（供零副作用集成测试使用）。
    pub fn with_backend(backend: Arc<dyn SystemControlBackend>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(SystemControlState::default())),
            host_audio: WinHostAudioMute::default(),
            viewport_fit: Arc::new(HostViewportFitController::new()),
            #[cfg(windows)]
            use_physical_input_ledger: false,
        }
    }

    /// 绑定指定持有者身份与共享账本路径的活动窗口自适应控制器（供 `nndesk-host` 服务态传入 `HostService`）。
    pub fn with_viewport_fit_controller(
        mut self,
        controller: Arc<HostViewportFitController>,
    ) -> Self {
        self.viewport_fit = controller;
        self
    }

    /// 返回内部活动窗口自适应控制器引用，供上层连接断网宽限、重连恢复与 `HostServiceTakeover` 交接。
    pub fn viewport_fit_controller(&self) -> &Arc<HostViewportFitController> {
        &self.viewport_fit
    }

    /// 锁定当前用户桌面。
    pub fn lock_screen(&self) -> Result<(), InfraError> {
        self.backend.lock_screen()
    }

    /// 注销当前用户会话。
    pub fn sign_out(&self) -> Result<(), InfraError> {
        self.backend.sign_out()
    }

    /// 触发系统安全注意序列（Ctrl+Alt+Del）。
    pub fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        self.backend.send_ctrl_alt_del()
    }

    /// 重启宿主机。
    pub fn restart(&self) -> Result<(), InfraError> {
        self.backend.restart()
    }

    /// 关闭宿主机。
    pub fn shutdown(&self) -> Result<(), InfraError> {
        self.backend.shutdown()
    }

    /// 按 `RemotePowerAction` 派发对应的系统电源或安全组合键动作。
    pub fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), InfraError> {
        match action {
            RemotePowerAction::LockScreen => self.lock_screen(),
            RemotePowerAction::SignOut => self.sign_out(),
            RemotePowerAction::Restart => self.restart(),
            RemotePowerAction::Shutdown => self.shutdown(),
            RemotePowerAction::SendCtrlAltDel => self.send_ctrl_alt_del(),
        }
    }

    /// 按统一代次闸门校验当前安全命令是否仍活跃，阻止过期任务产生/补偿平台副作用。
    fn ensure_security_effect_generation(&self) -> Result<(), InfraError> {
        nndesk_session_core::ensure_platform_security_effect_allowed().map_err(|err| {
            InfraError::SystemControl {
                action: "security_command",
                reason: err.to_string(),
            }
        })
    }

    /// 锁定或解除锁定本机物理键鼠输入；仅确认解除成功后才清除状态账本。
    pub fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        self.ensure_security_effect_generation()?;
        self.backend.set_remote_input_locked(locked)?;
        self.lock_state()?.input_locked = locked;
        nndesk_session_core::record_platform_security_effect_outcome(locked);
        Ok(())
    }

    /// 按所属会话标识切换物理键鼠锁定，确保多会话账本独立且解除失败保留责任。
    pub fn set_remote_input_locked_for_owner(
        &self,
        locked: bool,
        owner: &str,
    ) -> Result<(), InfraError> {
        self.ensure_security_effect_generation()?;
        self.backend
            .set_remote_input_locked_for_owner(locked, owner)?;
        let mut state = self.lock_state()?;
        state.input_locked = resolved_input_locked_ledger_state(locked);
        drop(state);
        let still_held = self.is_remote_input_locked();
        if locked || !still_held {
            nndesk_session_core::record_platform_security_effect_outcome(still_held);
        }
        Ok(())
    }

    /// 带显式代次票据的归属物理输入锁切换：在平台副作用前校验票据并把真实提交结果登记回票据。
    pub fn set_remote_input_locked_for_owner_with_ticket(
        &self,
        locked: bool,
        owner: &str,
        ticket: &nndesk_session_core::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        ticket.check().map_err(|err| InfraError::SystemControl {
            action: "security_command",
            reason: err.to_string(),
        })?;
        self.backend
            .set_remote_input_locked_for_owner_with_ticket(locked, owner, ticket)?;
        let mut state = self.lock_state()?;
        state.input_locked = resolved_input_locked_ledger_state(locked);
        drop(state);
        let still_held = self.is_remote_input_locked();
        ticket.note_effect_committed();
        if locked || !still_held {
            ticket.record_outcome(still_held);
        }
        Ok(())
    }

    /// 查询指定会话 owner 自身是否仍有输入锁解除失败待恢复责任（不混入其他会话）。
    pub fn input_lock_recovery_pending_for_owner(&self, owner: &str) -> bool {
        #[cfg(windows)]
        {
            crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .recovery_pending_for_owner(owner)
        }
        #[cfg(not(windows))]
        {
            let _ = owner;
            false
        }
    }

    /// 强制解除全部物理键鼠锁定，失败时保留账本恢复责任由后续重试兜底。
    pub fn force_release_remote_input(&self) -> Result<(), InfraError> {
        self.ensure_security_effect_generation()?;
        let result = self.backend.force_release_remote_input_lock();
        if result.is_ok() {
            self.lock_state()?.input_locked = false;
            nndesk_session_core::record_platform_security_effect_outcome(false);
        }
        result
    }

    /// 断开会话时按首次接管前记录的完整基线精确恢复宿主机扬声器静音态。
    pub fn restore_host_audio_state(&self) -> Result<(), InfraError> {
        self.host_audio.restore(self.backend.as_ref())
    }

    /// 显式放弃已保存的宿主机音频基线。
    pub fn discard_saved_audio_state(&self) -> Result<(), InfraError> {
        self.host_audio.discard()
    }

    /// 可逆地开启或关闭宿主机默认扬声器静音，并返回变更前的静音状态。
    pub fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        self.host_audio.set_muted(self.backend.as_ref(), muted)
    }

    /// 查询当前是否处于输入锁定状态（Windows 以物理输入锁专用线程账本为准）。
    pub fn is_remote_input_locked(&self) -> bool {
        #[cfg(windows)]
        if self.use_physical_input_ledger {
            return crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .is_held();
        }
        self.state.lock().map(|g| g.input_locked).unwrap_or(false)
    }

    /// 查询物理键鼠锁是否仍存在未确认解除的恢复责任。
    pub fn input_lock_recovery_pending(&self) -> bool {
        #[cfg(windows)]
        {
            crate::platform::physical_input_lock::global_physical_input_lock_ledger()
                .recovery_pending()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 查询当前是否开启了宿主机物理扬声器静音。
    pub fn is_host_audio_muted(&self) -> bool {
        self.host_audio.is_muted()
    }

    /// 返回首次静音前记录的宿主机原始静音状态（多端点基线取首个端点）。
    pub fn original_host_audio_muted(&self) -> Option<bool> {
        self.host_audio.original_muted()
    }

    /// 锁定远端键鼠并返回 RAII `InputLockGuard`。
    pub fn acquire_input_lock_guard(&self) -> Result<InputLockGuard, InfraError> {
        self.set_remote_input_locked(true)?;
        Ok(InputLockGuard {
            adapter: self.clone(),
            armed: true,
        })
    }

    /// 构造会话级 RAII 安全守卫。
    pub fn session_guard(&self) -> SessionSystemControlGuard {
        SessionSystemControlGuard {
            adapter: self.clone(),
        }
    }

    /// 幂等恢复宿主机安全交互默认状态（单项失败不阻断其余恢复）。
    pub fn restore_safe_defaults(&self) -> Result<(), InfraError> {
        // 退出兜底以真实资源账本为准：会话层布尔可能因超时/崩溃未更新，仍需清理残留锁定与隐私屏。
        // 先释放状态锁再查账本，避免账本查询回读状态锁导致自锁。
        let (state_unlock, state_wake) = {
            let guard = self.lock_state()?;
            (
                guard.input_locked,
                guard.privacy_mode != PrivacyScreenMode::Off,
            )
        };
        let has_saved_audio = self.host_audio.has_baseline()?;
        let need_unlock =
            state_unlock || self.is_remote_input_locked() || self.input_lock_recovery_pending();
        let need_wake = state_wake || self.privacy_recovery_pending();
        if !need_unlock && !need_wake && !has_saved_audio {
            return Ok(());
        }
        let mut failures = Vec::new();
        if need_unlock && let Err(err) = self.force_release_remote_input() {
            failures.push(format!("解除输入锁定失败：{err}"));
        }
        if need_wake && let Err(err) = self.set_privacy_mode(PrivacyScreenMode::Off) {
            failures.push(format!("关闭隐私黑屏失败：{err}"));
        }
        if has_saved_audio && let Err(err) = self.restore_host_audio_state() {
            failures.push(format!("恢复宿主机扬声器静音状态失败：{err}"));
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "restore_safe_defaults",
                reason: failures.join("；"),
            })
        }
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, SystemControlState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::SystemControl {
            action: "state_lock",
            reason: "系统控制状态锁已中毒".to_owned(),
        })
    }
}

/// 键鼠输入锁定 RAII 守卫。
pub struct InputLockGuard {
    adapter: SystemControlAdapter,
    armed: bool,
}

impl InputLockGuard {
    /// 主动解除输入锁定并返回底层结果。
    pub fn release(mut self) -> Result<(), InfraError> {
        self.armed = false;
        self.adapter.set_remote_input_locked(false)
    }
}

impl Drop for InputLockGuard {
    fn drop(&mut self) {
        if self.armed
            && let Err(err) = self.adapter.set_remote_input_locked(false)
        {
            tracing::warn!("输入锁守卫释放失败，账本保留恢复责任：{err}");
        }
    }
}

/// 会话级系统控制 RAII 守卫。
pub struct SessionSystemControlGuard {
    adapter: SystemControlAdapter,
}

impl Drop for SessionSystemControlGuard {
    fn drop(&mut self) {
        if let Err(err) = self.adapter.restore_safe_defaults() {
            tracing::warn!("会话系统控制守卫退出兜底恢复失败，账本保留恢复责任：{err}");
        }
    }
}
