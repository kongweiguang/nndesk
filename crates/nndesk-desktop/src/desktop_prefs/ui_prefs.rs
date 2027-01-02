//! 界面扩展偏好投影映射、栅栏事务与原子持久化读写方法（`desktop_prefs` 子模块）。
//!
//! @author kongweiguang

use std::{
    fs,
    sync::{Arc, atomic::Ordering},
};

use nndesk_ui::{AssistAuthMode, MacKeyMapping, MacModifierTarget, UiExtraPreferences};

use super::{
    DesktopPrefsManager, UI_PREFS_FILE,
    fence::{CancelDecision, FenceRollback, FenceWriteGuard, PreferencesFence},
    helpers::{normalize_driver_pref, restore_raw_preference_file, write_json_atomic},
};

/// 将 `ClientUiPrefs`（`nndesk-client-runtime` 权威持久化模型）投影至 `nndesk-ui::UiExtraPreferences`。
pub(super) fn ui_prefs_from_client(
    raw: nndesk_client_runtime::prefs::ClientUiPrefs,
) -> UiExtraPreferences {
    use nndesk_client_runtime::prefs::{AssistAuthMode as Canonical, MacModifierPref};
    let to_mac = |pref: MacModifierPref| match pref {
        MacModifierPref::Command => MacModifierTarget::Command,
        MacModifierPref::Option => MacModifierTarget::Option,
        MacModifierPref::Control => MacModifierTarget::Control,
    };
    UiExtraPreferences {
        prevent_sleep: raw.prevent_sleep,
        clipboard_assist_auto_detect: raw.clipboard_assist_auto_detect,
        allow_same_account_control: raw.allow_same_account_control,
        assist_auth_mode: match raw.effective_assist_auth_mode() {
            Canonical::PinOnly => AssistAuthMode::PinOnly,
            Canonical::UnattendedOnly => AssistAuthMode::UnattendedOnly,
            Canonical::Both => AssistAuthMode::Both,
        },
        allow_assist_file_transfer: raw.allow_assist_file_transfer,
        mac_key_mapping: MacKeyMapping {
            win_key: to_mac(raw.mac_win),
            alt_key: to_mac(raw.mac_alt),
            ctrl_key: to_mac(raw.mac_ctrl),
        },
        server_url: raw.server_url,
        preferred_virtual_display_driver: normalize_driver_pref(
            raw.preferred_virtual_display_driver.as_deref(),
        ),
        preferred_virtual_audio_driver: normalize_driver_pref(
            raw.preferred_virtual_audio_driver.as_deref(),
        ),
        hardware_codec_enabled: raw.hardware_codec_enabled,
        keep_virtual_displays_on_disconnect: raw.keep_virtual_displays_on_disconnect,
        show_telemetry_hud: raw.show_telemetry_hud,
        auto_lock_input_in_fullscreen: raw.auto_lock_input_in_fullscreen,
    }
}

/// 将 `nndesk-ui::UiExtraPreferences` 写入权威持久化模型 `ClientUiPrefs`。
fn client_prefs_from_ui(
    prefs: &UiExtraPreferences,
    include_auth_mode: bool,
) -> nndesk_client_runtime::prefs::ClientUiPrefs {
    use nndesk_client_runtime::prefs::{AssistAuthMode as Canonical, MacModifierPref};
    let from_mac = |target: MacModifierTarget| match target {
        MacModifierTarget::Command => MacModifierPref::Command,
        MacModifierTarget::Option => MacModifierPref::Option,
        MacModifierTarget::Control => MacModifierPref::Control,
    };
    nndesk_client_runtime::prefs::ClientUiPrefs {
        prevent_sleep: prefs.prevent_sleep,
        clipboard_assist_auto_detect: prefs.clipboard_assist_auto_detect,
        allow_same_account_control: prefs.allow_same_account_control,
        assist_auth_mode: include_auth_mode.then_some(match prefs.assist_auth_mode {
            AssistAuthMode::PinOnly => Canonical::PinOnly,
            AssistAuthMode::UnattendedOnly => Canonical::UnattendedOnly,
            AssistAuthMode::Both => Canonical::Both,
        }),
        allow_assist_file_transfer: prefs.allow_assist_file_transfer,
        mac_win: from_mac(prefs.mac_key_mapping.win_key),
        mac_alt: from_mac(prefs.mac_key_mapping.alt_key),
        mac_ctrl: from_mac(prefs.mac_key_mapping.ctrl_key),
        server_url: prefs.server_url.clone(),
        preferred_virtual_display_driver: normalize_driver_pref(
            prefs.preferred_virtual_display_driver.as_deref(),
        ),
        preferred_virtual_audio_driver: normalize_driver_pref(
            prefs.preferred_virtual_audio_driver.as_deref(),
        ),
        hardware_codec_enabled: prefs.hardware_codec_enabled,
        keep_virtual_displays_on_disconnect: prefs.keep_virtual_displays_on_disconnect,
        show_telemetry_hud: prefs.show_telemetry_hud,
        auto_lock_input_in_fullscreen: prefs.auto_lock_input_in_fullscreen,
    }
}

impl DesktopPrefsManager {
    /// 读取当前扩展界面偏好快照。
    pub fn ui_preferences(&self) -> UiExtraPreferences {
        self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 返回用户是否已显式持久化保存过 `ui_preferences.json`（用于区分显式 `PinOnly` 与首次默认状态）。
    pub fn has_explicit_ui_preferences(&self) -> bool {
        self.has_explicit_ui_prefs.load(Ordering::Acquire)
    }

    /// 返回用户是否已显式选择或持久化保存过 `assist_auth_mode`（区分旧配置文件缺字段与显式 `PinOnly`）。
    pub fn has_explicit_assist_auth_mode(&self) -> bool {
        self.has_explicit_assist_auth_mode.load(Ordering::Acquire)
    }

    /// 冷启动时将推导出的有效远程协助鉴权模式同步至内存偏好快照（不落盘、不改显式标记），保证 UI 展示与实际生效一致。
    pub fn set_startup_derived_auth_mode(&self, mode: AssistAuthMode) {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .assist_auth_mode = mode;
    }

    /// 持有专用偏好变更锁时先原子落盘再投影防休眠状态；调用方必须已持有 `prefs_mutation`。
    ///
    /// 设计约束：防休眠系统调用只在磁盘保存成功后执行，写盘失败时 OS 抑制状态保持原样；
    /// 若写盘成功但防休眠调用失败，则回滚旧偏好文件，避免磁盘与运行态分叉。
    fn persist_ui_preferences_locked(
        &self,
        next: &UiExtraPreferences,
        mark_explicit_auth_mode: bool,
    ) -> Result<(), String> {
        let path = self.root_dir.join(UI_PREFS_FILE);
        let previous_file_bytes = fs::read(&path).ok();
        let include_auth =
            mark_explicit_auth_mode || self.has_explicit_assist_auth_mode.load(Ordering::Acquire);
        let persisted = client_prefs_from_ui(next, include_auth);
        write_json_atomic(&path, &persisted)?;
        if let Err(err) = self.apply_prevent_sleep(next.prevent_sleep) {
            let restore = restore_raw_preference_file(&path, previous_file_bytes.as_deref());
            return Err(match restore {
                Ok(()) => err,
                Err(restore_err) => {
                    format!("{err}；恢复旧偏好文件失败：{restore_err}")
                }
            });
        }
        self.has_explicit_ui_prefs.store(true, Ordering::Release);
        if mark_explicit_auth_mode {
            self.has_explicit_assist_auth_mode
                .store(true, Ordering::Release);
        }
        *self.prefs.lock().unwrap_or_else(|p| p.into_inner()) = next.clone();
        self.prefs_revision.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// 登记一个跨线程偏好事务栅栏；密码切换等需要超时取消的调用方在写盘前检查它，
    /// 防止阻塞任务脱离截止时间后继续把旧鉴权模式落盘。
    pub fn begin_preferences_fence(&self) -> Arc<PreferencesFence> {
        Arc::new(PreferencesFence::new())
    }

    /// 在偏好锁内执行带栅栏的读改写：只有持锁并通过栅栏检查的提交才能写盘，
    /// 提交后记录旧快照与修订号供超时取消精确回退。
    pub fn update_ui_preferences_with_fence(
        &self,
        fence: &PreferencesFence,
        mutator: impl FnOnce(&mut UiExtraPreferences),
    ) -> Result<UiExtraPreferences, String> {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        fence.begin_write()?;
        let mut write_guard = FenceWriteGuard::new(fence);
        match self.update_ui_preferences_with_fence_locked(mutator) {
            Ok((next, rollback)) => {
                fence.complete_committed(rollback);
                write_guard.disarm();
                Ok(next)
            }
            Err(err) => {
                fence.complete_failed();
                write_guard.disarm();
                Err(err)
            }
        }
    }

    /// 持偏好锁执行带栅栏事务的实际计算、落盘并返回提交快照；调用方必须已持有 `prefs_mutation`。
    fn update_ui_preferences_with_fence_locked(
        &self,
        mutator: impl FnOnce(&mut UiExtraPreferences),
    ) -> Result<(UiExtraPreferences, FenceRollback), String> {
        let previous_prefs = self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let previous_has_explicit_ui_prefs = self.has_explicit_ui_prefs.load(Ordering::Acquire);
        let previous_has_explicit_assist_auth_mode =
            self.has_explicit_assist_auth_mode.load(Ordering::Acquire);
        let mut next = previous_prefs.clone();
        let authoritative_hardware_codec = next.hardware_codec_enabled;
        mutator(&mut next);
        next.hardware_codec_enabled = authoritative_hardware_codec;
        next.preferred_virtual_display_driver =
            normalize_driver_pref(next.preferred_virtual_display_driver.as_deref());
        next.preferred_virtual_audio_driver =
            normalize_driver_pref(next.preferred_virtual_audio_driver.as_deref());
        let mark_explicit_auth_mode = previous_prefs.assist_auth_mode != next.assist_auth_mode;
        let path = self.root_dir.join(UI_PREFS_FILE);
        let previous_file_bytes = fs::read(&path).ok();
        let include_auth = mark_explicit_auth_mode || previous_has_explicit_assist_auth_mode;
        let persisted = client_prefs_from_ui(&next, include_auth);
        write_json_atomic(&path, &persisted)?;
        if let Err(err) = self.apply_prevent_sleep(next.prevent_sleep) {
            let restore = restore_raw_preference_file(&path, previous_file_bytes.as_deref());
            return Err(match restore {
                Ok(()) => err,
                Err(restore_err) => {
                    format!("{err}；恢复旧偏好文件失败：{restore_err}")
                }
            });
        }
        self.has_explicit_ui_prefs.store(true, Ordering::Release);
        if mark_explicit_auth_mode {
            self.has_explicit_assist_auth_mode
                .store(true, Ordering::Release);
        }
        *self.prefs.lock().unwrap_or_else(|p| p.into_inner()) = next.clone();
        let committed_revision = self.prefs_revision.fetch_add(1, Ordering::AcqRel) + 1;
        Ok((
            next,
            FenceRollback {
                previous_prefs,
                previous_has_explicit_ui_prefs,
                previous_has_explicit_assist_auth_mode,
                previous_file_bytes,
                committed_revision,
            },
        ))
    }

    /// 正向提交成功后固化栅栏，避免后续清理误回退已确认的偏好。
    pub fn finish_preferences_fence(&self, fence: &PreferencesFence) {
        fence.finalize();
    }

    /// 取消偏好事务并返回是否已完整撤销；已落盘且在提交后无新修订时，
    /// 在偏好锁内还原旧文件字节、内存偏好与显式标记，任何恢复失败都向上抛出。
    pub fn cancel_preferences_fence(&self, fence: &PreferencesFence) -> Result<(), String> {
        let rollback = match fence.request_cancel() {
            CancelDecision::NothingToRollback => return Ok(()),
            CancelDecision::Rollback(rollback) => rollback,
        };
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.prefs_revision.load(Ordering::Acquire) != rollback.committed_revision {
            fence.finish_rollback();
            return Err("偏好事务提交后已有新的偏好修改，无法自动回退旧鉴权模式".to_owned());
        }
        let path = self.root_dir.join(UI_PREFS_FILE);
        if let Err(err) =
            restore_raw_preference_file(&path, rollback.previous_file_bytes.as_deref())
        {
            fence.finish_rollback();
            return Err(format!("恢复旧偏好文件失败：{err}"));
        }
        self.has_explicit_ui_prefs
            .store(rollback.previous_has_explicit_ui_prefs, Ordering::Release);
        self.has_explicit_assist_auth_mode.store(
            rollback.previous_has_explicit_assist_auth_mode,
            Ordering::Release,
        );
        *self.prefs.lock().unwrap_or_else(|p| p.into_inner()) = rollback.previous_prefs;
        self.prefs_revision.fetch_add(1, Ordering::AcqRel);
        fence.finish_rollback();
        Ok(())
    }

    /// 原子保存扩展界面偏好并立即投影防休眠状态（底层防休眠调用失败时真实回报错误）。
    pub fn save_ui_preferences(&self, mut next: UiExtraPreferences) -> Result<(), String> {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        next.preferred_virtual_display_driver =
            normalize_driver_pref(next.preferred_virtual_display_driver.as_deref());
        next.preferred_virtual_audio_driver =
            normalize_driver_pref(next.preferred_virtual_audio_driver.as_deref());
        self.persist_ui_preferences_locked(&next, true)
    }

    /// 在专用变更锁内原子执行「读当前快照 → 局部修改 → 保留既有硬编/规范化 → 落盘」，避免并发保存丢弃彼此更新。
    ///
    /// 设计约束：仅当回调实际修改了 `assist_auth_mode` 时才置位显式鉴权标记，
    /// 避免在仅调整其他字段（或只改无关偏好）时把冷启动推导模式固化为显式选择。
    pub fn update_ui_preferences_with(
        &self,
        mutator: impl FnOnce(&mut UiExtraPreferences),
    ) -> Result<UiExtraPreferences, String> {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let mut next = prev.clone();
        let authoritative_hardware_codec = next.hardware_codec_enabled;
        mutator(&mut next);
        next.hardware_codec_enabled = authoritative_hardware_codec;
        next.preferred_virtual_display_driver =
            normalize_driver_pref(next.preferred_virtual_display_driver.as_deref());
        next.preferred_virtual_audio_driver =
            normalize_driver_pref(next.preferred_virtual_audio_driver.as_deref());
        let mark_explicit_auth_mode = prev.assist_auth_mode != next.assist_auth_mode;
        self.persist_ui_preferences_locked(&next, mark_explicit_auth_mode)?;
        Ok(next)
    }

    /// 在专用变更锁内原子执行「读当前快照 → 局部修改 → 落盘」，避免并发保存丢弃彼此更新。
    pub fn update_ui_preferences(
        &self,
        mutate: impl FnOnce(&mut UiExtraPreferences),
    ) -> Result<UiExtraPreferences, String> {
        self.update_ui_preferences_with(mutate)
    }

    /// 保存普通界面偏好但强制保留磁盘上的权威 `hardware_codec_enabled` 字段。
    ///
    /// 设计原因：硬件编解码开关由 `set_hardware_codec_enabled` 独立协调持久化，
    /// 普通偏好（如防休眠）保存时即使持有旧 UI 快照，也绝不能把在途硬件开关回退覆盖；
    /// 同时仅在 `assist_auth_mode` 确实较当前生效值变化时才置位显式鉴权标记。
    pub fn update_ui_preferences_preserving_hardware_codec(
        &self,
        next: UiExtraPreferences,
    ) -> Result<UiExtraPreferences, String> {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let mut merged = next;
        merged.hardware_codec_enabled = prev.hardware_codec_enabled;
        merged.preferred_virtual_display_driver =
            normalize_driver_pref(merged.preferred_virtual_display_driver.as_deref());
        merged.preferred_virtual_audio_driver =
            normalize_driver_pref(merged.preferred_virtual_audio_driver.as_deref());
        let mark_explicit_auth_mode = prev.assist_auth_mode != merged.assist_auth_mode;
        self.persist_ui_preferences_locked(&merged, mark_explicit_auth_mode)?;
        Ok(merged)
    }

    /// 在专用变更锁内原子切换硬件编解码开关偏好，未变化时不重复落盘。
    pub fn set_hardware_codec_enabled(&self, enabled: bool) -> Result<UiExtraPreferences, String> {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if next.hardware_codec_enabled == enabled {
            return Ok(next);
        }
        next.hardware_codec_enabled = enabled;
        self.persist_ui_preferences_locked(&next, false)?;
        Ok(next)
    }
}
