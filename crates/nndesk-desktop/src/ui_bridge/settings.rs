//! 核心设置乐观保存、中继热切换与后台服务配置同步。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::{
    storage::{
        AppSettings, MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS, MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS,
        SettingsStore,
    },
    system::AutoStartMode,
    transport::RelayPolicy,
};
use nndesk_transport::validate_relay_policy;
use nndesk_ui::i18n::{t, tf};
use tracing::warn;

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    runtime::{PendingSettingsSave, sync_lan_advertising},
    session_bridge::is_real_gui_thread,
    shared_peer::resolve_effective_device_name,
};

impl DesktopUiBridge {
    /// 保存设置并应用自定义中继、自启动与主题广播（GPUI 主线程乐观零阻塞，测试线程确定性落盘）。
    ///
    /// 设计约束（O-01 根治）：GUI 线程在**同一个** `settings_save_queue` 临界区内完成修订检查、
    /// 确认快照基线、乐观策略投影、缓存更新与 FIFO 入队，后台任务在 `settings_save_lock` 串行锁保护下按序落盘；
    /// 这样失败回滚不可能穿插进乐观事务并用旧快照覆盖新策略。仅当磁盘保存成功时回写缓存并推进已确认快照，
    /// 写入失败则优先从磁盘重读权威配置自愈，双失败时按 `last_confirmed` 原子回滚完整缓存与运行期投影。
    pub(super) fn save_settings_impl(
        &self,
        mut draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        draft.device_name = resolve_effective_device_name(&draft.device_name);
        validate_relay_policy(&draft.relay_policy).map_err(|err| err.to_string())?;
        if !(MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS..=MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS)
            .contains(&draft.custom_relay_cap_bitrate_kbps)
        {
            return Err(tf(
                "desktop.settings.relay_bitrate_out_of_range",
                &[
                    ("min", &MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS.to_string()),
                    ("max", &MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS.to_string()),
                    ("value", &draft.custom_relay_cap_bitrate_kbps.to_string()),
                ],
            ));
        }
        draft
            .access_policy
            .validate()
            .map_err(|err| err.to_string())?;
        draft
            .default_profile
            .validate()
            .map_err(|err| err.to_string())?;

        if is_real_gui_thread() {
            let optimistic = {
                // 整个乐观事务连续持有队列锁：回滚事务使用相同的 queue -> cached -> policy 锁序，
                // 因而既不能在检查与入队之间穿插，也不会与策略投影形成环形等待。
                let mut queue = self
                    .runtime
                    .settings_save_queue
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let prev_cached = {
                    let cached = self
                        .runtime
                        .cached_settings
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if cached.revision != expected_revision {
                        return Err(tf(
                            "desktop.settings.revision_conflict",
                            &[
                                ("expected", &expected_revision.to_string()),
                                ("current", &cached.revision.to_string()),
                            ],
                        ));
                    }
                    cached.clone()
                };
                self.runtime.run_gui_optimistic_transaction_hook_for_test();
                self.runtime.ensure_confirmed_settings_baseline();
                if let Err(err) = self
                    .runtime
                    .account_sync
                    .update_base_policy_and_name_with_service_sync(
                        draft.access_policy.clone(),
                        draft.device_name.clone(),
                        false,
                    )
                {
                    // 策略应用可能在返回错误前改写 base_policy；缓存与队列尚未变化，
                    // 必须以最后确认快照而非本事务的旧缓存恢复运行期策略与设备名。
                    let confirmed = self.runtime.last_confirmed_settings();
                    if let Err(rollback_err) = self
                        .runtime
                        .account_sync
                        .update_base_policy_and_name_with_service_sync(
                            confirmed.access_policy.clone(),
                            confirmed.device_name.clone(),
                            false,
                        )
                    {
                        warn!("GUI 乐观保存失败后恢复确认策略失败：{rollback_err}");
                    }
                    self.runtime
                        .host_orchestrator
                        .update_host_name(&confirmed.device_name);
                    return Err(err);
                }
                let mut optimistic = draft.clone();
                optimistic.revision = expected_revision.saturating_add(1);
                let mut cached = self
                    .runtime
                    .cached_settings
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                *cached = optimistic.clone();
                queue.push_back(PendingSettingsSave {
                    draft,
                    expected_revision,
                    prev_auto_start_mode: AutoStartMode::from_flags(
                        prev_cached.launch_on_startup,
                        prev_cached.launch_minimized_on_startup,
                    ),
                });
                optimistic
            };
            self.runtime
                .notify_theme_changed(optimistic.theme, optimistic.reduce_motion);
            self.runtime.notify_language_changed(optimistic.language);

            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                rt.wait_for_settings_saves_idle().await;
            });
            return Ok(optimistic);
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move {
                let _save_guard = rt.settings_save_lock.lock().await;
                rt.drain_settings_save_queue_locked().await;
                let prev_cached = rt.cached_settings();
                let prev_mode = AutoStartMode::from_flags(
                    prev_cached.launch_on_startup,
                    prev_cached.launch_minimized_on_startup,
                );
                let next_mode = AutoStartMode::from_flags(
                    draft.launch_on_startup,
                    draft.launch_minimized_on_startup,
                );
                let auto_start_changed = prev_mode != next_mode;
                let mut rollback_mode = prev_mode;
                if auto_start_changed {
                    let prefs = Arc::clone(&rt.prefs);
                    let actual_prev = tokio::task::spawn_blocking(move || {
                        let actual = prefs.current_auto_start_mode().unwrap_or(prev_mode);
                        prefs.apply_auto_start_mode(next_mode)?;
                        Ok::<AutoStartMode, String>(actual)
                    })
                    .await
                    .map_err(|err| {
                        tf(
                            "desktop.settings.autostart_task_error",
                            &[("error", &err.to_string())],
                        )
                    })??;
                    rollback_mode = actual_prev;
                }
                let saved = match rt
                    .settings_store
                    .save_if_revision_matches(&draft, expected_revision)
                    .await
                {
                    Ok(saved) => saved,
                    Err(err) => {
                        if auto_start_changed {
                            let prefs = Arc::clone(&rt.prefs);
                            if let Err(rollback_err) = tokio::task::spawn_blocking(move || {
                                prefs.apply_auto_start_mode(rollback_mode)
                            })
                            .await
                            .map_err(|e| {
                                tf(
                                    "desktop.settings.autostart_rollback_task_error",
                                    &[("error", &e.to_string())],
                                )
                            })
                            .and_then(|r| r)
                            {
                                warn!("设置写盘失败后回滚开机自启状态失败：{rollback_err}");
                            }
                        }
                        return Err(err.to_string());
                    }
                };
                rt.update_cached_settings_if_not_stale(&saved);
                rt.host_orchestrator.update_host_name(&saved.device_name);
                rt.host_service
                    .set_custom_relay_cap_bitrate_kbps(saved.custom_relay_cap_bitrate_kbps);
                let relay_hint = rt.account_sync.nat_discovery_hint_for(&saved.relay_policy);
                rt.endpoint
                    .apply_relay_policy_with_hint(saved.relay_policy.clone(), relay_hint)
                    .await
                    .map_err(|err| err.to_string())?;
                rt.account_sync
                    .update_base_policy_and_name_with_service_sync(
                        saved.access_policy.clone(),
                        saved.device_name.clone(),
                        false,
                    )?;
                if let Some(ref svc) = rt.service_host {
                    svc.update_config(nndesk_infrastructure::HostServiceConfigPatch {
                        device_name: Some(saved.device_name.clone()),
                        relay_policy: Some(saved.relay_policy.clone()),
                        custom_relay_cap_bitrate_kbps: Some(saved.custom_relay_cap_bitrate_kbps),
                        access_policy: Some(saved.access_policy.clone()),
                        enable_lan_discovery: Some(saved.enable_lan_discovery),
                        ..nndesk_infrastructure::HostServiceConfigPatch::default()
                    })
                    .await?;
                } else if let Some(mdns) = &rt.lan_discovery
                    && let Err(err) = sync_lan_advertising(
                        mdns.as_ref(),
                        &saved.device_name,
                        saved.enable_lan_discovery,
                        saved.access_policy.allow_incoming,
                        false,
                    )
                    .await
                {
                    warn!("更新局域网 mDNS 广播状态失败：{err}");
                }
                rt.notify_theme_changed(saved.theme, saved.reduce_motion);
                rt.notify_language_changed(saved.language);
                Ok(saved)
            },
        )
    }

    /// 本机改名权威入口：非 GUI 线程等待服务端优先/本地落盘结果；真实 GPUI 线程拒绝同步 I/O，
    /// 待 Wave C 将 UI 调用改为后台异步后再放开。
    pub(super) fn rename_local_device_impl(&self, new_name: String) -> Result<AppSettings, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.settings.rename_requires_background").to_owned());
        }
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(t("desktop.settings.device_name_empty").to_owned());
        }
        let clean: String = trimmed.chars().take(64).collect();
        let sync = Arc::clone(&self.runtime.account_sync);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move { sync.rename_local_host_authoritative(clean).await },
        )
    }

    /// 校验并保存自定义中继，复用核心设置的revision与服务同步闭环。
    pub(super) fn apply_custom_relay_impl(&self, relay_url: &str) -> Result<AppSettings, String> {
        let trimmed = relay_url.trim().trim_end_matches('/').to_owned();
        let policy = RelayPolicy::Custom(vec![trimmed]);
        validate_relay_policy(&policy).map_err(|err| err.to_string())?;
        let current = self.runtime.cached_settings();
        let expected_rev = current.revision;
        let mut next = current;
        next.relay_policy = policy;
        self.save_settings_impl(next, expected_rev)
    }
}
