//! 桌面端核心设置已确认基线、乐观事务协调、串行 FIFO 落盘与失败回滚（`runtime::types` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock, Weak},
};

use nndesk_application::ports::{
    storage::{AppSettings, SettingsStore},
    system::AutoStartMode,
};
use tracing::warn;

use super::{PendingSettingsSave, WindowCommand, sync_lan_advertising};
use super::super::DesktopRuntime;

/// `last_confirmed` 快照登记项：以弱引用绑定缓存实例，运行期销毁后可自动清理而不污染后续运行时。
struct ConfirmedSettingsEntry {
    cache: Weak<Mutex<AppSettings>>,
    settings: AppSettings,
}

/// 全局已确认落盘设置快照表；不侵入 `DesktopRuntime` 字段布局即可覆盖全部保存协调路径。
static CONFIRMED_SETTINGS: OnceLock<Mutex<Vec<ConfirmedSettingsEntry>>> = OnceLock::new();

/// 获取 `last_confirmed` 全局登记表（中毒时恢复内部锁，保证回滚路径永不因历史 panic 失效）。
fn confirmed_settings_registry() -> &'static Mutex<Vec<ConfirmedSettingsEntry>> {
    CONFIRMED_SETTINGS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 集成测试专用的 GUI 乐观事务观察点；生产路径未安装时仅检查空观察点。
type GuiOptimisticTransactionHook = Arc<dyn Fn() + Send + Sync + 'static>;
static GUI_OPTIMISTIC_TRANSACTION_HOOK: OnceLock<Mutex<Option<GuiOptimisticTransactionHook>>> =
    OnceLock::new();

/// 获取 GUI 乐观事务测试观察点登记表，中毒时同样恢复内部锁避免影响后续回归测试。
fn gui_optimistic_transaction_hook() -> &'static Mutex<Option<GuiOptimisticTransactionHook>> {
    GUI_OPTIMISTIC_TRANSACTION_HOOK.get_or_init(|| Mutex::new(None))
}

/// 为指定缓存实例补齐 `last_confirmed` 基线（如尚未登记）；
/// 锁序约束：先释放 `cached_settings` 再获取 `confirmed_settings_registry`，避免与写入事务死锁。
pub(crate) fn ensure_confirmed_settings_baseline_for_cache(
    cached_settings: &Arc<Mutex<AppSettings>>,
) {
    let current = cached_settings
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let cache = Arc::downgrade(cached_settings);
    let cache_ptr = cache.as_ptr();
    let mut registry = confirmed_settings_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    registry.retain(|entry| entry.cache.strong_count() > 0);
    if !registry
        .iter()
        .any(|entry| entry.cache.as_ptr() == cache_ptr)
    {
        registry.push(ConfirmedSettingsEntry {
            cache,
            settings: current,
        });
    }
}

/// 读取指定缓存实例最近一次确认落盘的完整设置快照。
///
/// 锁序约束：必须先释放 `confirmed_settings_registry` 锁再回退读取 `cached_settings`，
/// 避免与 `settings_save_queue -> cached_settings -> confirmed_settings_registry` 反转死锁。
pub(crate) fn last_confirmed_settings_for_cache(
    cached_settings: &Arc<Mutex<AppSettings>>,
) -> AppSettings {
    ensure_confirmed_settings_baseline_for_cache(cached_settings);
    let cache_ptr = Arc::as_ptr(cached_settings);
    let found = {
        let registry = confirmed_settings_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry
            .iter()
            .find(|entry| entry.cache.as_ptr() == cache_ptr && entry.cache.strong_count() > 0)
            .map(|entry| entry.settings.clone())
    };
    found.unwrap_or_else(|| {
        cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    })
}

impl DesktopRuntime {
    /// 返回当前已缓存的最新应用设置快照。
    pub fn cached_settings(&self) -> AppSettings {
        self.cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 安装或清除 GUI 乐观事务测试观察点；仅供集成测试确定性编排并发回滚，生产调用不安装时为空操作。
    #[doc(hidden)]
    pub fn set_gui_optimistic_transaction_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        *gui_optimistic_transaction_hook()
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// 在 GUI 乐观事务的修订检查后执行已安装的测试观察点；先克隆再调用，避免观察点回调时死锁登记表。
    pub(crate) fn run_gui_optimistic_transaction_hook_for_test(&self) {
        let hook = gui_optimistic_transaction_hook()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// 首次进入保存流程前以当前缓存补齐 `last_confirmed` 基线；
    /// 设计约束：必须发生在任何乐观覆盖之前，否则首笔保存失败时会把未落盘草稿误当权威快照。
    pub(crate) fn ensure_confirmed_settings_baseline(&self) {
        ensure_confirmed_settings_baseline_for_cache(&self.cached_settings);
    }

    /// 读取该运行时最近一次确认落盘的完整设置快照；供写盘与重读双失败时执行确定性全量回滚。
    #[doc(hidden)]
    pub fn last_confirmed_settings(&self) -> AppSettings {
        last_confirmed_settings_for_cache(&self.cached_settings)
    }

    /// 仅在磁盘持久化或权威重读真正成功后推进 `last_confirmed`；
    /// 普通落盘回执受修订单调约束保护，权威重读/回滚则 `force` 全量替换以避免外部降版后快照永久漂移。
    fn record_confirmed_settings(&self, settings: &AppSettings, force: bool) {
        let cache = Arc::downgrade(&self.cached_settings);
        let cache_ptr = cache.as_ptr();
        let mut registry = confirmed_settings_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry.retain(|entry| entry.cache.strong_count() > 0);
        if let Some(entry) = registry
            .iter_mut()
            .find(|entry| entry.cache.as_ptr() == cache_ptr)
        {
            if force || settings.revision >= entry.settings.revision {
                entry.settings = settings.clone();
            }
        } else {
            registry.push(ConfirmedSettingsEntry {
                cache,
                settings: settings.clone(),
            });
        }
    }

    /// 原子更新内存缓存与已确认快照；仅用于磁盘权威状态已确认的提交或恢复路径。
    /// 与 GUI 乐观事务统一采用 queue -> cached -> registry 锁序，避免确认写入穿插进乐观事务。
    pub fn update_cached_settings(&self, settings: AppSettings) {
        let _queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        {
            *self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = settings.clone();
        }
        self.record_confirmed_settings(&settings, true);
    }

    /// 仅在已落盘设置修订不低于当前缓存修订时回写内存缓存，防止旧异步任务覆盖新乐观状态；
    /// 同时无条件推进 `last_confirmed`（调用方保证 `saved` 已成功落盘），使后续失败回滚锚定真实磁盘状态。
    pub(crate) fn update_cached_settings_if_not_stale(&self, saved: &AppSettings) {
        let _queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        {
            let mut cached = self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if saved.revision >= cached.revision {
                *cached = saved.clone();
            }
        }
        self.record_confirmed_settings(saved, false);
    }

    /// 供账号自动中继等已落盘写入方使用：仅当修订严格新于缓存时回写，避免覆盖更新的乐观草稿；
    /// 无论缓存是否因修订方向跳过，都按成功落盘回执推进 `last_confirmed`（旧回执不会因修订单调而回退快照）。
    pub fn update_cached_settings_if_newer(&self, saved: &AppSettings) {
        let _queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        {
            let mut cached = self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if saved.revision > cached.revision {
                *cached = saved.clone();
            }
        }
        self.record_confirmed_settings(saved, false);
    }

    /// 提交账号通告中继已落盘的设置，避免并发 GUI 自启乐观草稿污染 `last_confirmed`。
    /// 锁序固定为 `settings_save_queue -> cached_settings -> confirmed_settings_registry`；
    /// 自启字段仅取已确认基线，且队列非空时不覆盖仍在飞行的 GUI 草稿。
    pub(crate) fn commit_advertised_relay_settings(&self, mut saved: AppSettings) {
        let queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut cached = self
            .cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let cache_ptr = Arc::as_ptr(&self.cached_settings);
        let mut registry = confirmed_settings_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry.retain(|entry| entry.cache.strong_count() > 0);

        let (confirmed_launch_on_startup, confirmed_launch_minimized_on_startup) = registry
            .iter()
            .find(|entry| entry.cache.as_ptr() == cache_ptr)
            .map(|entry| {
                (
                    entry.settings.launch_on_startup,
                    entry.settings.launch_minimized_on_startup,
                )
            })
            .unwrap_or((cached.launch_on_startup, cached.launch_minimized_on_startup));
        saved.launch_on_startup = confirmed_launch_on_startup;
        saved.launch_minimized_on_startup = confirmed_launch_minimized_on_startup;

        if let Some(entry) = registry
            .iter_mut()
            .find(|entry| entry.cache.as_ptr() == cache_ptr)
        {
            if saved.revision >= entry.settings.revision {
                entry.settings = saved.clone();
            }
        } else {
            registry.push(ConfirmedSettingsEntry {
                cache: Arc::downgrade(&self.cached_settings),
                settings: saved.clone(),
            });
        }

        if queue.is_empty() && saved.revision >= cached.revision {
            *cached = saved;
        }
    }

    /// 以单一原子回滚事务清空建立在失败草稿之上的全部后代修订、还原缓存与 `last_confirmed`，
    /// 并确定性重投影被控编排器策略、设备名与主题；持有队列锁可阻止 GUI 线程在回滚中途继续入队。
    fn restore_confirmed_settings_transaction(&self, confirmed: AppSettings) {
        let mut queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.restore_confirmed_settings_transaction_locked(confirmed, &mut queue);
    }

    /// 尝试在不等待队列锁的情况下执行完整回滚；仅供集成测试验证 GUI 事务是否连续持有队列锁。
    #[doc(hidden)]
    pub fn try_restore_confirmed_settings_for_test(&self, confirmed: AppSettings) -> bool {
        let mut queue = match self.settings_save_queue.try_lock() {
            Ok(queue) => queue,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        self.restore_confirmed_settings_transaction_locked(confirmed, &mut queue);
        true
    }

    /// 已持有 `settings_save_queue` 时执行回滚的共享实现，保证普通失败路径与测试编排完全一致。
    fn restore_confirmed_settings_transaction_locked(
        &self,
        confirmed: AppSettings,
        queue: &mut VecDeque<PendingSettingsSave>,
    ) {
        queue.clear();
        {
            let mut cached = self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            *cached = confirmed.clone();
        }
        self.record_confirmed_settings(&confirmed, true);
        self.host_orchestrator
            .update_host_name(&confirmed.device_name);
        self.host_service
            .set_custom_relay_cap_bitrate_kbps(confirmed.custom_relay_cap_bitrate_kbps);
        if let Err(err) = self
            .account_sync
            .update_base_policy_and_name_with_service_sync(
                confirmed.access_policy.clone(),
                confirmed.device_name.clone(),
                false,
            )
        {
            warn!("设置保存失败回滚被控端策略与设备名失败：{err}");
        }
        self.notify_theme_changed(confirmed.theme, confirmed.reduce_motion);
        self.notify_language_changed(confirmed.language);
    }

    /// 获取串行落盘锁并按 FIFO 顺序排空全部待落盘设置；用于 GUI 异步落盘任务及测试显式等待。
    pub async fn wait_for_settings_saves_idle(&self) {
        let _save_guard = self.settings_save_lock.lock().await;
        self.drain_settings_save_queue_locked().await;
    }

    /// 在持有 `settings_save_lock` 时按提交先后依次落盘设置；
    /// 先同步 OS 开机自启再写入 `settings.toml`（失败不占掉下一笔 revision），
    /// 若任意步骤失败则原子清空过期队列、恢复本次修改过的 OS 自启（未修改时绝不碰 OS 自启），
    /// 并优先从磁盘权威配置自愈；磁盘重读也失败时按 `last_confirmed` 全量还原缓存与运行期投影。
    pub(crate) async fn drain_settings_save_queue_locked(&self) {
        loop {
            let job = {
                self.settings_save_queue
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .pop_front()
            };
            let Some(job) = job else {
                break;
            };
            let next_auto_mode = AutoStartMode::from_flags(
                job.draft.launch_on_startup,
                job.draft.launch_minimized_on_startup,
            );
            let auto_start_changed = job.prev_auto_start_mode != next_auto_mode;
            let mut auto_start_applied = false;
            let mut rollback_auto_start_mode = job.prev_auto_start_mode;
            let persist_res: Result<AppSettings, String> = async {
                if auto_start_changed {
                    let prefs = Arc::clone(&self.prefs);
                    let fallback_prev = job.prev_auto_start_mode;
                    let actual_prev = tokio::task::spawn_blocking(move || {
                        let actual = prefs.current_auto_start_mode().unwrap_or(fallback_prev);
                        prefs.apply_auto_start_mode(next_auto_mode)?;
                        Ok::<AutoStartMode, String>(actual)
                    })
                    .await
                    .map_err(|err| format!("后台执行开机自启写入任务异常：{err}"))??;
                    rollback_auto_start_mode = actual_prev;
                    auto_start_applied = true;
                }
                match self
                    .settings_store
                    .save_if_revision_matches(&job.draft, job.expected_revision)
                    .await
                {
                    Ok(saved) => Ok(saved),
                    Err(err) => {
                        if auto_start_applied {
                            let prefs = Arc::clone(&self.prefs);
                            let prev_mode = rollback_auto_start_mode;
                            if let Err(rollback_err) = tokio::task::spawn_blocking(move || {
                                prefs.apply_auto_start_mode(prev_mode)
                            })
                            .await
                            .map_err(|e| format!("后台回滚开机自启任务异常：{e}"))
                            .and_then(|r| r)
                            {
                                warn!("设置写盘失败后回滚开机自启状态失败：{rollback_err}");
                            }
                        }
                        Err(err.to_string())
                    }
                }
            }
            .await;

            match persist_res {
                Ok(saved) => {
                    self.update_cached_settings_if_not_stale(&saved);
                    self.host_orchestrator.update_host_name(&saved.device_name);
                    self.host_service
                        .set_custom_relay_cap_bitrate_kbps(saved.custom_relay_cap_bitrate_kbps);
                    let relay_hint = self
                        .account_sync
                        .nat_discovery_hint_for(&saved.relay_policy);
                    if let Err(err) = self
                        .endpoint
                        .apply_relay_policy_with_hint(saved.relay_policy.clone(), relay_hint)
                        .await
                    {
                        warn!("异步应用自定义中继策略失败：{err}");
                    }
                    if let Some(ref svc) = self.service_host {
                        svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                            device_name: Some(saved.device_name.clone()),
                            relay_policy: Some(saved.relay_policy.clone()),
                            custom_relay_cap_bitrate_kbps: Some(
                                saved.custom_relay_cap_bitrate_kbps,
                            ),
                            access_policy: Some(saved.access_policy.clone()),
                            enable_lan_discovery: Some(saved.enable_lan_discovery),
                            ..nndesk_infrastructure::HostServiceConfigPatch::default()
                        });
                    } else if let Some(mdns) = &self.lan_discovery
                        && let Err(err) = sync_lan_advertising(
                            mdns.as_ref(),
                            &saved.device_name,
                            saved.enable_lan_discovery,
                            saved.access_policy.allow_incoming,
                            false,
                        )
                        .await
                    {
                        warn!("后台设置保存后更新局域网 mDNS 广播状态失败：{err}");
                    }
                    let _ = self
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                }
                Err(err) => {
                    warn!("后台异步落盘设置失败：{err}");
                    let user_err = err.clone();
                    let mut authoritative = match self.settings_store.load().await {
                        Ok(disk) => disk,
                        Err(load_err) => {
                            warn!("设置落盘失败后从磁盘重读权威配置失败：{load_err}");
                            self.last_confirmed_settings()
                        }
                    };
                    if !self.isolated_env
                        && let Ok(actual_mode) = self.prefs.current_auto_start_mode()
                    {
                        authoritative.launch_on_startup = actual_mode.is_enabled();
                        if actual_mode.is_enabled() {
                            authoritative.launch_minimized_on_startup =
                                actual_mode == AutoStartMode::MinimizedToTray;
                        }
                    }
                    self.restore_confirmed_settings_transaction(authoritative);
                    let _ = self
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                    let _ = self
                        .window_cmd_tx
                        .send(WindowCommand::SettingsSaveFailed(user_err));
                }
            }
        }
    }
}
