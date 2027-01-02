//! 同账号受控主机设备簿合并、主控端白名单合成与入站握手按需刷新（`account_sync` 子模块）。
//!
//! 设计约束：
//! - 账号主机只通过 `AccountScope` 对账写入，切换账号后旧范围数据天然隔离；
//! - 主控端 ID 始终完整收集用于同账号免密信任，折叠只发生在只读「更多」展示层；
//! - 被解绑主机绝不自动重注册，服务器权威名称只做本地回拉，不形成写回循环。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use chrono::{Local, Utc};
use nndesk_proto::{
    AccessMode, AccessPolicy, AccountHostSnapshot, AccountScope, CloudControllerEntry,
    EndpointIdentity, SAME_ACCOUNT_HOST_TRUST_LABEL, SAME_ACCOUNT_MOBILE_TRUST_LABEL, TrustRecord,
    is_dynamic_same_account_trust_label,
};
use nndesk_session_core::ports::{
    storage::DeviceRepository,
    transport::{PeerAddress, TransportEndpoint},
};
use tracing::{debug, warn};

use super::{AccountSyncManager, account_scope_from_session};
use crate::server_client::{
    ServerDevicesListResponse, is_controller_device_view, is_host_device_view_for_endpoint,
    server_device_to_host_snapshot,
};

/// 入站握手触发按需同步的超时上限，兼顾局域网/公网快速响应与离线降级不拖慢 PIN 握手。
const PRE_HANDSHAKE_SYNC_TIMEOUT: Duration = Duration::from_millis(1_800);
/// 未知入站节点触发按需云端白名单拉取的最小去抖间隔。
const UNKNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(300);
/// 已知云端信任节点入站复核吊销状态的最小去抖间隔（合并同手机并发打开的多条轻量/桌面流）。
const KNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(500);

/// 从运行时 `AccessPolicy` 中剔除由云端同账号同步动态注入的免密信任节点，
/// 防止跨进程移交策略时将动态条目污染为静态持久化白名单。
pub(crate) fn strip_dynamic_same_account_trusted_peers(mut policy: AccessPolicy) -> AccessPolicy {
    policy.trusted_peers.retain(|tp| {
        // 撤销记录是禁止动态补活的墓碑，即使使用保留标签也必须跨进程保留。
        tp.revoked || !is_dynamic_same_account_trust_label(&tp.display_name)
    });
    policy
}

/// 已从云端设备列表解析并完成账号范围数据库对账的待提交状态。
/// 登录暂存阶段先完成对账，再一次性把该状态提交到新会话，避免失败时遗留已登录内存态。
pub(super) struct PreparedCloudSync {
    pub(super) peer_hints: HashMap<String, PeerAddress>,
    pub(super) synced_endpoints: Vec<EndpointIdentity>,
    pub(super) controller_endpoints: Vec<EndpointIdentity>,
    pub(super) more_devices: Vec<nndesk_proto::DeviceInfoItem>,
    pub(super) remote_count: usize,
    pub(super) pulled_host_name: Option<String>,
    pub(super) reconciled_devices: Option<Vec<nndesk_proto::Device>>,
}

impl AccountSyncManager {
    /// 解析服务端完整设备列表并在存在账号范围时原子对账 SQLite；
    /// `require_session` 为真时要求当前内存会话仍存在，登录暂存阶段传假仅核验代次。
    pub(super) async fn prepare_cloud_sync(
        &self,
        cloud: &ServerDevicesListResponse,
        scope: Option<AccountScope>,
        expected_gen: u64,
        require_session: bool,
    ) -> Result<Option<PreparedCloudSync>, String> {
        let is_stale = || {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.session_generation.load(Ordering::SeqCst) != expected_gen
                || (require_session && guard.session.is_none())
        };
        if is_stale() {
            return Ok(None);
        }
        let now = Utc::now();
        let effective_host = self.effective_host_endpoint_id();
        let desktop_endpoint = self.endpoint.local_endpoint_id();

        let mut controller_endpoints: Vec<EndpointIdentity> = Vec::new();
        for raw_ctrl_id in &cloud.controller_endpoint_ids {
            let Ok(ep) = EndpointIdentity::parse(raw_ctrl_id) else {
                continue;
            };
            if controller_endpoints.contains(&ep) {
                continue;
            }
            controller_endpoints.push(ep);
        }

        let mut hosts: Vec<AccountHostSnapshot> = Vec::new();
        let mut cloud_host_endpoints: Vec<EndpointIdentity> = Vec::new();
        let mut cloud_controllers: Vec<CloudControllerEntry> = Vec::new();
        let mut peer_hints = HashMap::new();
        let mut synced_endpoints = Vec::new();
        let mut remote_count = 0usize;
        let mut pulled_host_name: Option<String> = None;

        for item in &cloud.devices {
            if is_stale() {
                return Ok(None);
            }
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            if is_controller_device_view(item) {
                // 折叠仅影响「更多」展示，同账号免密白名单仍必须收集全部主控 ID（含折叠的 V_B）。
                if !controller_endpoints.contains(&ep) {
                    controller_endpoints.push(ep.clone());
                }
                cloud_controllers.push(CloudControllerEntry {
                    endpoint_id: ep,
                    name: item.name.clone(),
                    platform: item.os.clone(),
                    client_kind: item.client_kind.clone(),
                    host_endpoint_id: item
                        .host_endpoint_id
                        .as_deref()
                        .and_then(|raw| EndpointIdentity::parse(raw).ok()),
                    online: item.online,
                    last_seen_at: chrono::DateTime::parse_from_rfc3339(&item.last_seen_at)
                        .ok()
                        .map(|value| value.with_timezone(&chrono::Utc)),
                    relay_url: item.relay_url.clone(),
                    direct_addrs: item.direct_addrs.clone(),
                });
                continue;
            }

            if !cloud_host_endpoints.contains(&ep) {
                cloud_host_endpoints.push(ep.clone());
            }
            if ep == effective_host && !nndesk_session_core::is_placeholder_device_name(&item.name)
            {
                let current_name = self
                    .device_name
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if item.name != current_name {
                    pulled_host_name = Some(item.name.clone());
                }
            }
            if self.is_self_endpoint(&ep) {
                continue;
            }
            let Some(snapshot) = server_device_to_host_snapshot(item) else {
                continue;
            };
            remote_count += 1;
            synced_endpoints.push(ep.clone());
            peer_hints.insert(
                ep.as_str().to_owned(),
                PeerAddress {
                    endpoint_id: ep.clone(),
                    relay_url: item.relay_url.clone(),
                    direct_addrs: item.direct_addrs.clone(),
                },
            );
            hosts.push(snapshot);
        }

        // 原子对账失败必须向上返回，不得发布部分状态或推进 last_synced_instant。
        let reconciled_devices = if let Some(scope) = &scope {
            // 对账写事务与会话安装/注销串行，避免检查后、提交前插入账号切换。
            let _op_guard = self.session_op_lock.lock().await;
            if is_stale() {
                return Ok(None);
            }
            let devices = self
                .device_repo
                .reconcile_account_hosts(scope, &hosts, now)
                .await
                .map_err(|err| format!("原子对账账号设备失败：{err}"))?;
            if is_stale() {
                return Ok(None);
            }
            drop(_op_guard);
            Some(devices)
        } else {
            None
        };

        let mut self_endpoints = vec![desktop_endpoint];
        if let Some(service) = &self.service_host {
            self_endpoints.push(service.endpoint_id());
        }
        let more_devices = nndesk_session_core::build_more_device_info_items(
            self.local_self_device_info(),
            &self_endpoints,
            &cloud_host_endpoints,
            &cloud_controllers,
        );
        Ok(Some(PreparedCloudSync {
            peer_hints,
            synced_endpoints,
            controller_endpoints,
            more_devices,
            remote_count,
            pulled_host_name,
            reconciled_devices,
        }))
    }

    /// 将服务端完整设备列表（主机 + 主控）合并入当前账号范围，并提取同账号广播信任白名单。
    /// 设计约束：写入前与发布前均校验 `expected_gen`；同账号主控白名单仍收集全部主控 ID，仅在展示层折叠。
    pub(super) async fn merge_cloud_devices(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
    ) -> Result<bool, String> {
        self.merge_cloud_devices_inner(expected_gen, cloud, false)
            .await
    }

    /// 重绑定后的 fresh list 专用提交入口，避免注册成功与权威对账之间提前恢复旧动态信任。
    pub(super) async fn merge_cloud_devices_after_rebind(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
    ) -> Result<bool, String> {
        self.merge_cloud_devices_inner(expected_gen, cloud, true)
            .await
    }

    /// 在同一状态锁内提交端点快照，并仅在目标 Host 已确认的重绑定 fresh list 路径上清除解绑标记。
    /// 清单缺少目标 Host 时先保持 Unbound 并返回错误，不进入设备簿对账或端点更新。
    async fn merge_cloud_devices_inner(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
        clear_local_host_unbound: bool,
    ) -> Result<bool, String> {
        if !self.session_generation_matches(expected_gen) {
            return Ok(false);
        }
        let scope = self
            .active_account_scope()
            .ok_or_else(|| "账号身份尚未确认，请联网同步后重试".to_string())?;
        if clear_local_host_unbound {
            let target_host = self.effective_host_endpoint_id();
            let host_confirmed = cloud
                .devices
                .iter()
                .any(|item| is_host_device_view_for_endpoint(item, &target_host));
            if !host_confirmed {
                self.set_local_host_unbound_if_generation(expected_gen, true)?;
                return Err("重绑定后的权威设备清单未包含本机主机，请稍后重试".to_string());
            }
        }
        let Some(prepared) = self
            .prepare_cloud_sync(cloud, Some(scope.clone()), expected_gen, true)
            .await?
        else {
            return Ok(false);
        };
        if !self.session_generation_matches(expected_gen) {
            return Ok(false);
        }
        if let Some(name) = &prepared.pulled_host_name {
            let effective_host = self.effective_host_endpoint_id();
            let _ = self
                .apply_server_pulled_host_name(&effective_host, name, expected_gen)
                .await;
        }
        if !self.session_generation_matches(expected_gen) {
            return Ok(false);
        }
        let reconciled_devices = prepared.reconciled_devices.clone();
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || guard.session.is_none()
            {
                return Ok(false);
            }
            guard.peer_hints = prepared.peer_hints;
            guard.synced_endpoints = prepared.synced_endpoints;
            guard.controller_endpoints = prepared.controller_endpoints;
            if clear_local_host_unbound {
                guard.local_host_unbound = false;
            }
            guard.more_devices = prepared.more_devices;
            guard.last_sync_count = prepared.remote_count;
            guard.last_synced_at = Some(Local::now().format("%H:%M:%S").to_string());
            guard.last_synced_instant = Some(Instant::now());
        }
        // 提交后立即绕过 450ms 节流刷新运行期列表并唤醒主控制台；对账提交会推进数据修订号，
        // 使此前已开始但尚未提交的后台刷新被拒绝。
        if let Some(devices) = reconciled_devices
            && let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade)
            && rt.set_cached_devices_for_current_session(Some(scope), expected_gen, devices)
        {
            let _ = rt
                .window_cmd_tx
                .send(crate::runtime::WindowCommand::RefreshConsoleSnapshots);
        }
        Ok(true)
    }

    /// 核验当前登录会话仍存在且代次等于 `expected_gen`，防止旧账号成功响应在切换后提交动态信任。
    pub(super) fn session_generation_matches(&self, expected_gen: u64) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.session_generation.load(Ordering::SeqCst) == expected_gen && guard.session.is_some()
    }

    /// 在 `policy_apply_lock` 保护下将基础 `AccessPolicy` 与同账号免 PIN 信任节点合成后写入被控端编排器。
    pub(super) fn apply_effective_access_policy(&self) -> Result<(), String> {
        let _apply_guard = self
            .policy_apply_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.apply_effective_access_policy_locked()
    }

    /// 已持有 `policy_apply_lock` 时执行的有效访问策略合成与发布共享路径。
    /// 设计约束：每次合成先剔除保留标签的动态信任条目，确保切换/注销后旧账号设备无法以静态白名单残留。
    pub(super) fn apply_effective_access_policy_locked(&self) -> Result<(), String> {
        let mut policy = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        policy
            .trusted_peers
            .retain(|tp| tp.revoked || !is_dynamic_same_account_trust_label(&tp.display_name));
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (identity_confirmed, local_unbound, synced_eps, controller_eps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard
                    .session
                    .as_ref()
                    .and_then(account_scope_from_session)
                    .is_some(),
                guard.local_host_unbound,
                guard.synced_endpoints.clone(),
                guard.controller_endpoints.clone(),
            )
        };

        if identity_confirmed && allow_same && !local_unbound {
            let now = Utc::now();
            for (ep, label) in synced_eps
                .into_iter()
                .map(|ep| (ep, SAME_ACCOUNT_HOST_TRUST_LABEL))
                .chain(
                    controller_eps
                        .into_iter()
                        .map(|ep| (ep, SAME_ACCOUNT_MOBILE_TRUST_LABEL)),
                )
            {
                if !policy.trusted_peers.iter().any(|tp| tp.peer_endpoint == ep) {
                    policy.trusted_peers.push(TrustRecord {
                        peer_endpoint: ep,
                        display_name: label.to_owned(),
                        granted_mode: AccessMode::FullControl,
                        trusted_at: now,
                        expires_at: None,
                        revoked: false,
                    });
                }
            }
        }

        self.host_orchestrator
            .update_access_policy(policy)
            .map_err(|err| format!("更新被控端访问策略失败：{err}"))
    }

    /// 入站连接进入鉴权握手前按需刷新云端同账号信任白名单：
    /// 既解决手机刚登录尚未等到 30s 心跳时的首连免密，又确保手机刚退出登录 `DELETE` 吊销后即时撤销信任。
    pub async fn refresh_trust_for_incoming_peer(&self, peer: &EndpointIdentity) {
        if self.is_self_endpoint(peer) {
            return;
        }
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !allow_same {
            return;
        }
        let is_statically_trusted = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .trusted_peers
            .iter()
            .any(|tp| &tp.peer_endpoint == peer && !tp.revoked);
        if is_statically_trusted {
            return;
        }
        let (identity_confirmed, local_unbound) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard
                    .session
                    .as_ref()
                    .and_then(account_scope_from_session)
                    .is_some(),
                guard.local_host_unbound,
            )
        };
        if !identity_confirmed || local_unbound {
            return;
        }

        let Ok(_sync_guard) =
            tokio::time::timeout(PRE_HANDSHAKE_SYNC_TIMEOUT, self.sync_lock.lock()).await
        else {
            return;
        };

        let (maybe_sess, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(sess) = guard.session.clone() else {
                return;
            };
            if account_scope_from_session(&sess).is_none() || guard.local_host_unbound {
                return;
            }
            let known_cloud =
                guard.synced_endpoints.contains(peer) || guard.controller_endpoints.contains(peer);
            let debounce = if known_cloud {
                KNOWN_PEER_SYNC_DEBOUNCE
            } else {
                UNKNOWN_PEER_SYNC_DEBOUNCE
            };
            if guard
                .last_synced_instant
                .is_some_and(|ts| ts.elapsed() < debounce)
            {
                return;
            }
            (sess, self.session_generation.load(Ordering::SeqCst))
        };

        match tokio::time::timeout(
            PRE_HANDSHAKE_SYNC_TIMEOUT,
            self.api
                .list_devices_full(&maybe_sess.server_url, &maybe_sess.token),
        )
        .await
        {
            Ok(Ok(cloud_resp)) => match self.merge_cloud_devices(expected_gen, &cloud_resp).await {
                Ok(true) => {
                    if let Err(err) = self.apply_effective_access_policy() {
                        warn!("入站预检后发布有效访问策略失败：{err}");
                    }
                }
                Ok(false) => {
                    debug!("入站预检云端响应属于已过期账号会话代次，已丢弃");
                }
                Err(err) => {
                    debug!("入站预检合并云端白名单失败：{err}");
                }
            },
            Ok(Err(err)) if err.contains("unauthorized") => {
                warn!("入站预检发现桌面端账号令牌已失效，清理过期会话：{err}");
                drop(_sync_guard);
                if let Err(clear_err) = self.clear_local_session_if_generation(expected_gen).await {
                    warn!("入站预检失效会话清理本地凭据失败：{clear_err}");
                }
            }
            Ok(Err(err)) => {
                debug!("入站预检刷新云端白名单暂不可用，沿用最近缓存：{err}");
            }
            Err(_) => {
                debug!("入站预检刷新云端白名单超时，沿用最近缓存继续握手");
            }
        }
    }
}
