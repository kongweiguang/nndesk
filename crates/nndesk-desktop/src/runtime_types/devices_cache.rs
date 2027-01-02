//! 桌面端设备缓存快照、修订门禁、占位名自愈与对端鉴权凭据解析（`runtime::types` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use nndesk_proto::{AccountScope, Device, DeviceId, DeviceOs, EndpointIdentity};
use nndesk_session_core::{is_placeholder_device_name, ports::storage::DeviceRepository};

use super::super::DesktopRuntime;
use super::{AccountDeviceCacheSnapshot, WindowCommand};
use crate::{shared_peer::current_device_os, viewer_session::LiveViewerSession};

impl DesktopRuntime {
    /// 读取内存缓存的最新合并设备列表（GPUI 主线程 0ms 无阻塞读取）。
    pub fn cached_devices(&self) -> Vec<Device> {
        self.cached_devices
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .devices
            .clone()
    }

    /// 返回当前设备缓存绑定的账号范围与代次，供诊断与测试核验异步写入隔离。
    pub fn cached_devices_generation(&self) -> (Option<AccountScope>, u64) {
        let guard = self
            .cached_devices
            .read()
            .unwrap_or_else(|p| p.into_inner());
        (guard.scope.clone(), guard.generation)
    }

    /// 仅从可操作列表中剔除本机端点，不再按 IP 启发式删除本地或账号记录；
    /// 服务端账号设备名称、收藏与 WoL 一律不被展示层改写；仅离线旧版本地设备可清洗占位名。
    pub(crate) fn filter_out_self_devices(&self, devices: Vec<Device>) -> Vec<Device> {
        let signed_in = self.account_sync.snapshot().signed_in;
        let mut kept = Vec::with_capacity(devices.len());
        let mut sanitized_legacy = Vec::new();
        for mut dev in devices {
            if self.is_local_self_endpoint(&dev.endpoint_id) {
                continue;
            }
            if !signed_in {
                let cleaned =
                    nndesk_session_core::clean_peer_display_name_for_os(&dev.name, dev.os);
                if dev.name != cleaned {
                    dev.name = cleaned;
                    sanitized_legacy.push(dev.clone());
                }
            }
            kept.push(dev);
        }
        if !sanitized_legacy.is_empty() {
            let repo = Arc::clone(&self.device_repo);
            self.runtime_handle.spawn(async move {
                for dev in sanitized_legacy {
                    if let Err(err) = repo.save_device_details(&dev).await {
                        tracing::warn!("保存本地设备名称失败：{err}");
                    }
                }
            });
        }
        kept
    }

    /// 收到远端 `HostInfo.host_name` 后自动自愈会话标题与 SQLite/云端占位设备名（绝不覆盖用户手动设置的自定义名）。
    pub fn heal_peer_device_name(
        self: &Arc<Self>,
        peer_endpoint: EndpointIdentity,
        peer_os: Option<DeviceOs>,
        real_host_name: String,
    ) {
        let trimmed = real_host_name.trim();
        if is_placeholder_device_name(trimmed) {
            return;
        }
        let clean: String = trimmed.chars().take(64).collect();

        let matching_sessions: Vec<Arc<LiveViewerSession>> = self
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|s| {
                let snap = s.snapshot();
                !snap.phase.is_terminal() && snap.target_endpoint == peer_endpoint
            })
            .cloned()
            .collect();
        for session in matching_sessions {
            let cur = session.device_name();
            if (is_placeholder_device_name(&cur) || cur == peer_endpoint.short_label())
                && session.update_device_name(clean.clone())
            {
                session.notify_all_session_windows();
            }
        }

        let rt = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            if let Ok(Some(mut dev)) = rt.device_repo.find_by_endpoint(&peer_endpoint).await
                && is_placeholder_device_name(&dev.name)
                && dev.rename(clean.clone(), chrono::Utc::now()).is_ok()
            {
                if let Some(os) = peer_os {
                    dev.os = os;
                }
                if rt.device_repo.save_device_details(&dev).await.is_ok() {
                    rt.bump_devices_data_version();
                    let _ = rt.load_devices_and_update_cache().await;
                    let _ = rt
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                }
            }
        });
    }

    /// 返回当前设备数据修订号，供测试与诊断核验权威变更后的缓存门禁。
    pub fn devices_data_version(&self) -> u64 {
        self.devices_data_version.load(Ordering::SeqCst)
    }

    /// 标记权威设备数据已在 SQLite 侧发生变更，使此前开始的后台刷新在提交时被拒绝。
    pub(crate) fn bump_devices_data_version(&self) {
        self.devices_data_version.fetch_add(1, Ordering::SeqCst);
    }

    /// 从账号范围或本地来源重读可操作设备，并在提交前同时核对账号范围、代次与数据修订号；
    /// 是否通知主控制台由调用方显式选择，避免纯只读查询产生窗口命令副作用。
    async fn refresh_devices_cache_from_source_inner(
        &self,
        notify_console: bool,
    ) -> Result<Vec<Device>, String> {
        let (expected_scope, expected_gen) = self.account_sync.current_scope_and_generation();
        let read_version = self.devices_data_version.load(Ordering::SeqCst);
        let fresh = self.account_sync.load_actionable_devices().await?;
        let filtered = self.filter_out_self_devices(fresh);
        if self.set_cached_devices_if_matches(
            expected_scope,
            expected_gen,
            read_version,
            filtered.clone(),
        ) {
            if notify_console {
                let _ = self
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            }
            Ok(filtered)
        } else {
            // 查询期间账号已切换、登出或权威设备数据已变更：丢弃过期结果，返回当前缓存。
            Ok(self.cached_devices())
        }
    }

    /// 设备变更或同步后的刷新保留原语义：缓存替换成功时通知主控制台重建快照。
    pub(crate) async fn refresh_devices_cache_from_source(&self) -> Result<Vec<Device>, String> {
        self.refresh_devices_cache_from_source_inner(true).await
    }

    /// 纯只读查询只刷新当前作用域缓存，不发送窗口命令；
    /// 与变更刷新共享过期结果校验，避免读取设备列表反而打断后续 UI 命令顺序。
    pub(crate) async fn load_devices_and_update_cache(&self) -> Result<Vec<Device>, String> {
        self.refresh_devices_cache_from_source_inner(false).await
    }

    /// 统一解析对端连接鉴权凭据链（供主会话、轻量通道与独立应用通道共用）。
    pub async fn resolve_peer_auth_credentials(
        &self,
        endpoint_id: &EndpointIdentity,
        explicit_credential: Option<&str>,
        is_same_account_synced: bool,
    ) -> crate::peer_credentials::ResolvedPeerAuth {
        crate::peer_credentials::resolve_peer_auth_with_store(
            Some(self.peer_credentials.as_ref()),
            endpoint_id,
            explicit_credential,
            is_same_account_synced,
        )
        .await
    }

    /// 零阻塞判断目标节点是否属于当前已确认账号同步集合。
    pub fn is_same_account_synced_endpoint(&self, endpoint_id: &EndpointIdentity) -> bool {
        let guard = self
            .account_sync
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.synced_endpoints.contains(endpoint_id)
    }

    /// 增量触发新出现设备的 Vault 密码存在性探活，使 `has_saved_peer_password` 无需重启即实时生效。
    fn schedule_credential_presence_refresh(&self, devices: &[Device]) {
        let endpoints: Vec<EndpointIdentity> =
            devices.iter().map(|d| d.endpoint_id.clone()).collect();
        let missing = self.peer_credentials.missing_cached_endpoints(&endpoints);
        if missing.is_empty() {
            return;
        }
        let store = Arc::clone(&self.peer_credentials);
        let tx = self.window_cmd_tx.clone();
        self.runtime_handle.spawn(async move {
            let had_any_before: Vec<bool> = missing
                .iter()
                .map(|ep| store.has_saved_password_cached(ep))
                .collect();
            store.refresh_presence_for_endpoints(&missing).await;
            let changed = missing
                .iter()
                .zip(had_any_before)
                .any(|(ep, before)| store.has_saved_password_cached(ep) != before);
            if changed {
                let _ = tx.send(WindowCommand::RefreshConsoleSnapshots);
            }
        });
    }

    /// 仅在账号范围、会话代次与设备数据修订号仍等于期望值时原子替换设备缓存；
    /// 只用于后台读取结果提交，不推进数据修订号，避免并发刷新互相误判。
    pub fn set_cached_devices_if_matches(
        &self,
        expected_scope: Option<AccountScope>,
        expected_gen: u64,
        expected_data_version: u64,
        devices: Vec<Device>,
    ) -> bool {
        let filtered = self.filter_out_self_devices(devices);
        let (current_scope, current_gen) = self.account_sync.current_scope_and_generation();
        if current_scope != expected_scope
            || current_gen != expected_gen
            || self.devices_data_version.load(Ordering::SeqCst) != expected_data_version
        {
            return false;
        }
        let mut cache = self
            .cached_devices
            .write()
            .unwrap_or_else(|p| p.into_inner());
        let (current_scope, current_gen) = self.account_sync.current_scope_and_generation();
        if current_scope != expected_scope
            || current_gen != expected_gen
            || self.devices_data_version.load(Ordering::SeqCst) != expected_data_version
        {
            return false;
        }
        let devices_for_presence = filtered.clone();
        *cache = AccountDeviceCacheSnapshot {
            scope: expected_scope,
            generation: expected_gen,
            devices: filtered,
        };
        drop(cache);
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
        self.schedule_credential_presence_refresh(&devices_for_presence);
        true
    }

    /// 提交已确认的权威设备变更（改名、收藏、WoL、删除、对账）：
    /// 在缓存写锁内核对账号范围与代次、写入新设备列表并推进数据修订号，
    /// 使此前发起但尚未完成的后台刷新在提交时被拒绝。
    pub(crate) fn set_cached_devices_for_current_session(
        &self,
        expected_scope: Option<AccountScope>,
        expected_gen: u64,
        devices: Vec<Device>,
    ) -> bool {
        let filtered = self.filter_out_self_devices(devices);
        let mut cache = self
            .cached_devices
            .write()
            .unwrap_or_else(|p| p.into_inner());
        let (current_scope, current_gen) = self.account_sync.current_scope_and_generation();
        if current_scope != expected_scope || current_gen != expected_gen {
            return false;
        }
        let devices_for_presence = filtered.clone();
        *cache = AccountDeviceCacheSnapshot {
            scope: expected_scope,
            generation: expected_gen,
            devices: filtered,
        };
        self.devices_data_version.fetch_add(1, Ordering::SeqCst);
        drop(cache);
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
        self.schedule_credential_presence_refresh(&devices_for_presence);
        true
    }

    /// 用最新合并设备列表原子刷新内存缓存（自动剔除本机自身节点）、写入当前会话戳记并推进数据修订号。
    pub fn set_cached_devices(&self, devices: Vec<Device>) {
        let filtered = self.filter_out_self_devices(devices);
        let devices_for_presence = filtered.clone();
        let (scope, generation) = self.account_sync.current_scope_and_generation();
        let mut cache = self
            .cached_devices
            .write()
            .unwrap_or_else(|p| p.into_inner());
        *cache = AccountDeviceCacheSnapshot {
            scope,
            generation,
            devices: filtered,
        };
        self.devices_data_version.fetch_add(1, Ordering::SeqCst);
        drop(cache);
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
        self.schedule_credential_presence_refresh(&devices_for_presence);
    }

    /// 会话代次推进时同步清空缓存并绑定到新账号戳记，确保旧异步结果不能再写入。
    pub(crate) fn reset_cached_devices_for_current_session(&self) {
        let (scope, generation) = self.account_sync.current_scope_and_generation();
        *self
            .cached_devices
            .write()
            .unwrap_or_else(|p| p.into_inner()) = AccountDeviceCacheSnapshot {
            scope,
            generation,
            devices: Vec::new(),
        };
    }

    /// 异步从 SQLite + mDNS 合并刷新设备缓存并在变化时唤醒主控制台。
    pub fn trigger_background_devices_refresh(self: &Arc<Self>) {
        let should_refresh = self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elapsed()
            >= Duration::from_millis(450);
        if !should_refresh {
            return;
        }
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
        let rt = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let _guard = rt.app_edit_lock.lock().await;
            let (expected_scope, expected_gen) = rt.account_sync.current_scope_and_generation();
            let read_version = rt.devices_data_version.load(Ordering::SeqCst);
            if let Ok(raw_fresh) = rt.account_sync.load_actionable_devices().await {
                let fresh = rt.filter_out_self_devices(raw_fresh);
                let changed = {
                    let prev = rt.cached_devices.read().unwrap_or_else(|p| p.into_inner());
                    prev.devices != fresh
                };
                if rt.set_cached_devices_if_matches(
                    expected_scope,
                    expected_gen,
                    read_version,
                    fresh,
                ) && changed
                {
                    let _ = rt
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                }
            }
        });
    }

    /// 查找指定设备主键对应的设备记录（优先读取内存缓存，无阻塞零 `block_on`）。
    pub fn resolve_device_record(&self, device_id: DeviceId) -> Option<Device> {
        if let Some(dev) = self
            .cached_devices()
            .into_iter()
            .find(|dev| dev.id == device_id)
        {
            return Some(dev);
        }
        // 若为一次性远程协助会话（无持久化 Device），合成临时描述以供文件传输/终端窗口正常展示标题与目标端点。
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id) {
            let snap = session.snapshot();
            if let Ok(temp_dev) = Device::new(
                session.device_name(),
                snap.target_endpoint,
                snap.remote_os.unwrap_or_else(current_device_os),
                chrono::Utc::now(),
            ) {
                return Some(Device {
                    id: device_id,
                    ..temp_dev
                });
            }
        }
        None
    }

    /// 按设备主键或一次性远程协助会话解析窗口展示名称。
    pub fn resolve_device_display_name(&self, device_id: DeviceId) -> String {
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id) {
            return session.device_name();
        }
        self.resolve_device_record(device_id)
            .map(|dev| dev.name)
            .unwrap_or_else(|| "远端设备".to_owned())
    }
}
