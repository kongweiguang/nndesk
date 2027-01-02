//! macOS 宿主机电源与系统控制适配入口：防休眠（`sleep`）、默认输出静音（`mute`）、锁屏/注销/重启/关机（`native`）、
//! 两阶段零泄密防窥与真熄屏（`mac_privacy_curtain`）、虚拟显示器能力上报与 `.app` 应用枚举。
//!
//! 设计取舍：
//! - 严禁假开关：`capabilities()` 在运行时动态反射检测 `CGVirtualDisplay` 与两阶段防窥排除协调器绑定状态，诚实上报能力；
//! - 防窥开启强制执行 `prepare_hidden(alpha=0) -> exclusion_sync(&window_ids) -> reveal_curtain(alpha=1)` 两阶段闭环，
//!   若未注入采集窗口排除协调器则拒绝裸开，从根源杜绝黑幕窗被 `ScreenCaptureKit` 采入推流造成远端黑屏自锁。
//!
//! @author kongweiguang

pub mod app_names;
pub mod app_running;
pub mod apps;
pub mod mute;
#[cfg(target_os = "macos")]
mod native;
mod port;
mod privacy_apply;
mod privacy_resync;
mod privacy_rollback;
mod sleep;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nndesk_proto::PrivacyScreenMode;
use nndesk_session_core::ports::system::HostPlatformCapabilities;

pub use apps::list_mac_installed_apps_v2;
pub use mute::{
    HostMuteProbe, HostMuteSupportMode, MacAudioBaseline, MacAudioTransactionStatus,
    MacChannelValue, apply_mac_mute_targets, apply_mac_mute_transaction,
    apply_mac_value_transaction, decide_host_mute_support, is_valid_core_audio_device_uid,
    parse_stream_configuration_channel_count, probe_default_output_mute_support,
    restore_mac_audio_baseline, restore_mac_audio_transaction,
    should_reprobe_mac_default_after_set_failure,
};
pub use privacy_apply::mac_privacy_command_revoked;
use privacy_resync::{
    MacLayoutResyncCoordinator, MacPrivacySyncRuntime, handle_layout_change_event,
};
pub use sleep::{
    MAC_ASSERTION_TYPE_DISPLAY_SLEEP, MAC_ASSERTION_TYPE_SYSTEM_SLEEP, MacSleepInhibitor,
    sanitize_mac_assertion_reason,
};

use crate::platform::{
    mac_privacy_curtain::{
        MacLayoutResyncCanceller, MacWindowExclusionSyncFn, bind_mac_power_mode_slot,
        hide_mac_privacy_curtain, register_mac_privacy_layout_change_callback,
        set_global_mac_privacy_mode_tag,
    },
    mac_service::MacPermissionChecker,
    privacy_lifecycle::{PrivacyLifecycleController, PrivacyResource},
    viewport_ledger::HostViewportFitController,
};

/// 构造 macOS 宿主机静态基线平台能力声明（运行时动态能力如 `CGVirtualDisplay` 与两阶段防窥由 `MacPowerControl::capabilities` 探测覆盖）。
pub fn mac_host_capabilities(missing_permissions: Vec<String>) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: false,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions,
    }
}

/// macOS 宿主机电源、两阶段零泄密防窥真熄屏与外放静音控制适配器。
#[derive(Default)]
pub struct MacPowerControl {
    permission_checker: MacPermissionChecker,
    mute: mute::MacHostMute,
    viewport_fit: Arc<HostViewportFitController>,
    privacy_exclusion_sync: Option<MacWindowExclusionSyncFn>,
    privacy_hide_cursor: bool,
    active_privacy_mode: Arc<Mutex<PrivacyScreenMode>>,
    privacy_lifecycle: Arc<Mutex<PrivacyLifecycleController>>,
    privacy_failure: Arc<Mutex<Option<String>>>,
    actual_gamma_dark: Arc<AtomicBool>,
    actual_cursor_hidden: Arc<AtomicBool>,
    layout_lock: Arc<Mutex<()>>,
    resync_coordinator: Arc<MacLayoutResyncCoordinator>,
}

impl MacPowerControl {
    /// 构造默认 macOS 电源与系统控制适配器（自动绑定 `⌃⌥P` 紧急退出状态归零钩子）。
    pub fn new() -> Self {
        let active_privacy_mode = Arc::new(Mutex::new(PrivacyScreenMode::Off));
        let privacy_lifecycle = Arc::new(Mutex::new(PrivacyLifecycleController::new()));
        let actual_gamma_dark = Arc::new(AtomicBool::new(false));
        let actual_cursor_hidden = Arc::new(AtomicBool::new(false));
        let resync_coordinator = Arc::new(MacLayoutResyncCoordinator::default());
        let resync_canceller: Arc<dyn MacLayoutResyncCanceller> =
            Arc::clone(&resync_coordinator) as Arc<MacLayoutResyncCoordinator>;
        bind_mac_power_mode_slot(
            &active_privacy_mode,
            &privacy_lifecycle,
            &actual_gamma_dark,
            &actual_cursor_hidden,
            &resync_canceller,
        );
        Self {
            permission_checker: MacPermissionChecker::new(),
            mute: mute::MacHostMute::default(),
            viewport_fit: Arc::new(HostViewportFitController::new()),
            privacy_exclusion_sync: None,
            privacy_hide_cursor: true,
            active_privacy_mode,
            privacy_lifecycle,
            privacy_failure: Arc::new(Mutex::new(None)),
            actual_gamma_dark,
            actual_cursor_hidden,
            layout_lock: Arc::new(Mutex::new(())),
            resync_coordinator,
        }
    }

    /// 绑定显式构造的活动窗口自适应控制器。
    pub fn with_viewport_fit_controller(
        mut self,
        controller: Arc<HostViewportFitController>,
    ) -> Self {
        self.viewport_fit = controller;
        self
    }

    /// 绑定两阶段防窥窗口排除同步器（含屏幕热插拔异步重排除、覆盖守卫与有界重试自愈闭环）。
    pub fn with_privacy_exclusion_synchronizer(
        mut self,
        sync_fn: MacWindowExclusionSyncFn,
        hide_local_cursor: bool,
    ) -> Self {
        let resync_canceller: Arc<dyn MacLayoutResyncCanceller> =
            Arc::clone(&self.resync_coordinator) as Arc<MacLayoutResyncCoordinator>;
        bind_mac_power_mode_slot(
            &self.active_privacy_mode,
            &self.privacy_lifecycle,
            &self.actual_gamma_dark,
            &self.actual_cursor_hidden,
            &resync_canceller,
        );
        let runtime = MacPrivacySyncRuntime {
            sync_fn: Arc::clone(&sync_fn),
            mode_slot: Arc::clone(&self.active_privacy_mode),
            lifecycle: Arc::clone(&self.privacy_lifecycle),
            failure: Arc::clone(&self.privacy_failure),
            gamma_dark: Arc::clone(&self.actual_gamma_dark),
            cursor_hidden: Arc::clone(&self.actual_cursor_hidden),
            layout_lock: Arc::clone(&self.layout_lock),
        };
        let coordinator = Arc::clone(&self.resync_coordinator);
        register_mac_privacy_layout_change_callback(Some(Arc::new(
            move |layout_epoch, combined_ids| {
                handle_layout_change_event(&runtime, &coordinator, layout_epoch, combined_ids);
            },
        )));
        self.privacy_exclusion_sync = Some(sync_fn);
        self.privacy_hide_cursor = hide_local_cursor;
        self
    }

    /// 查询当前是否仍有正在排队的屏幕拓扑排除有界重试任务（供诊断与回归测试校验）。
    pub fn has_pending_layout_resync(&self) -> bool {
        self.resync_coordinator.is_pending()
    }

    /// 返回内部活动窗口自适应控制器引用。
    pub fn viewport_fit_controller(&self) -> &Arc<HostViewportFitController> {
        &self.viewport_fit
    }

    /// 查询当前激活的 macOS 防窥模式（若已被物理 `⌃⌥P` 紧急解除则同步返回 `Off`）。
    pub fn privacy_screen_mode(&self) -> PrivacyScreenMode {
        self.active_privacy_mode
            .lock()
            .map(|g| *g)
            .unwrap_or(PrivacyScreenMode::Off)
    }

    /// 供跨平台单测注入内存态激活防窥模式标签与生命周期目标（验证 `⌃⌥P` 紧急重置与热插拔二次校验防竞态）。
    pub fn set_simulated_privacy_mode_for_test(&self, mode: PrivacyScreenMode) {
        if let Ok(mut g) = self.active_privacy_mode.lock() {
            *g = mode;
        }
        self.actual_gamma_dark.store(
            mode == PrivacyScreenMode::MonitorPowerOff,
            Ordering::Release,
        );
        self.actual_cursor_hidden
            .store(mode != PrivacyScreenMode::Off, Ordering::Release);
        if let Ok(mut lc) = self.lifecycle().lock() {
            let now = std::time::Instant::now();
            let token = lc.begin(mode, now);
            if mode == PrivacyScreenMode::Off {
                let _ = lc.complete(token, Ok(mode), now);
            } else {
                lc.activate_resource(PrivacyResource::CurtainWindows);
                lc.activate_resource(PrivacyResource::CursorHidden);
                if mode == PrivacyScreenMode::MonitorPowerOff {
                    lc.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
                    lc.activate_resource(PrivacyResource::CcdWatchdog);
                }
                let _ = lc.complete(token, Ok(mode), now);
            }
        }
        set_global_mac_privacy_mode_tag(mode);
    }

    fn lifecycle(&self) -> &Arc<Mutex<PrivacyLifecycleController>> {
        &self.privacy_lifecycle
    }

    /// 最近的隐私屏失效原因（供宿主 ACK 与诊断如实上报）。
    pub fn last_privacy_failure(&self) -> Option<String> {
        self.privacy_failure.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for MacPowerControl {
    /// 实例释放时停止拓扑重试线程，若仍处于防窥激活态则自动撤除遮罩幕布并还原 Gamma/光标。
    fn drop(&mut self) {
        self.resync_coordinator.stop();
        if (self.privacy_screen_mode() != PrivacyScreenMode::Off
            || self
                .lifecycle()
                .lock()
                .map(|c| c.needs_cleanup_on_exit())
                .unwrap_or(true))
            && let Err(err) = hide_mac_privacy_curtain()
        {
            tracing::warn!("macOS 防窥控制器释放时撤除幕布失败，保留恢复责任：{err}");
        } else {
            self.actual_gamma_dark.store(false, Ordering::Release);
            self.actual_cursor_hidden.store(false, Ordering::Release);
        }
    }
}
