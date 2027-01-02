//! 后台 30s 云端心跳、端点白名单更新与有效访问策略合成（`cloud_sync` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

use chrono::Utc;
use nndesk_application::ports::transport::{RelayPolicy, TransportEndpoint};
use nndesk_domain::{
    AccessPolicy,
    AccessMode, EndpointIdentity, SAME_ACCOUNT_HOST_CONTROLLER_TRUST_LABEL,
    SAME_ACCOUNT_HOST_TRUST_LABEL, TrustRecord, is_dynamic_same_account_trust_label,
};
use nndesk_infrastructure::{
    HostCloudBindingStateDto,
    cloud::{
        is_device_unbound_error,
        server_client::{
            HeartbeatDeviceRequest, ServerDevicesListResponse, is_controller_device_view,
        },
    },
};
use nndesk_transport::CustomRelayHint;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::shared_peer::resolve_effective_device_name;

use super::{
    HEARTBEAT_INTERVAL, HostCloudSyncManager, StoredHostAccountSession, confirmed_user_id,
};

impl HostCloudSyncManager {
    /// 仅在本地更新基础访问策略、同账号免密开关与设备名称并重算白名单，返回是否需要触发云端同步
    /// （基础策略/设备名称变更或启用同账号免密；仅关闭同账号免密已在本地立即撤除白名单，无需远端重注册）；
    /// 由调用方在全事务完成后统一按需调度可合并后台同步，避免局部或无变更补丁反复触发远端请求。
    pub(crate) fn apply_policy_and_name_local(
        &self,
        policy: AccessPolicy,
        allow_same_account: Option<bool>,
        device_name: String,
    ) -> Result<bool, String> {
        let effective = resolve_effective_device_name(&device_name);
        let policy_changed = {
            let mut guard = self.base_policy.lock().unwrap_or_else(|p| p.into_inner());
            if *guard != policy {
                *guard = policy;
                true
            } else {
                false
            }
        };
        let (allow_changed, allow_enabled) = if let Some(allow) = allow_same_account {
            let mut guard = self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if *guard != allow {
                *guard = allow;
                (true, allow)
            } else {
                (false, false)
            }
        } else {
            (false, false)
        };
        let name_changed = {
            let mut guard = self.device_name.lock().unwrap_or_else(|p| p.into_inner());
            if *guard != effective {
                *guard = effective.clone();
                true
            } else {
                false
            }
        };
        if name_changed {
            self.orchestrator.update_host_name(&effective);
        }
        if policy_changed || allow_changed {
            self.apply_effective_access_policy()?;
        }
        // 设备名是本地展示偏好：用户改名由桌面端服务端优先 PATCH 完成，服务不再用注册覆盖云端名称。
        Ok(policy_changed || allow_enabled)
    }

    /// 更新基础访问策略、可选同账号免密开关（`None` 时保留现有设置）与设备名称，仅在实际变更时调度后台同步。
    pub fn update_policy_and_name(
        self: &Arc<Self>,
        policy: AccessPolicy,
        allow_same_account: Option<bool>,
        device_name: String,
    ) -> Result<(), String> {
        let changed = self.apply_policy_and_name_local(policy, allow_same_account, device_name)?;
        if changed && self.has_session() {
            self.schedule_background_sync(false);
        }
        Ok(())
    }

    /// 返回当前是否允许同账号免密控制本机（供控制面与测试校验）。
    pub fn allow_same_account(&self) -> bool {
        *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 应用中继策略并按已保存云端会话自动匹配挂载自建 STUN 站点与逐中继 QAD 提示。
    pub async fn apply_relay_policy_with_matching_hint(&self, policy: &RelayPolicy) {
        let hint = if matches!(policy, RelayPolicy::Disabled) {
            CustomRelayHint::default()
        } else {
            // STUN 站点与中继无关，纯 STUN 服务器（无 `relay_url`）也必须生效。
            self.nat_discovery_hint_for(policy)
        };
        if let Err(err) = self
            .endpoint
            .apply_relay_policy_with_hint(policy.clone(), hint)
            .await
        {
            debug!("服务应用中继策略与 QAD 提示失败：{err}");
        }
    }

    /// 重启后台 30s 云端心跳任务，并在每次上报与拉取设备列表前后校验会话代次。
    pub(super) async fn restart_heartbeat_task(self: &Arc<Self>) {
        let next_cancel = CancellationToken::new();
        {
            let mut guard = self.heartbeat_cancel.lock().await;
            if !self.has_session() {
                return;
            }
            if let Some(old) = guard.replace(next_cancel.clone()) {
                old.cancel();
            }
        }
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = next_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let expected_gen = {
                            let guard = mgr.state.lock().unwrap_or_else(|p| p.into_inner());
                            if guard.session.is_none() {
                                break;
                            }
                            mgr.session_generation.load(Ordering::SeqCst)
                        };
                        if let Err(err) = mgr.ensure_account_identity(expected_gen).await {
                            if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                                break;
                            }
                            debug!("服务心跳身份确认暂未完成，下轮重试：{err}");
                            continue;
                        }
                        let (sess, local_unbound) = {
                            let guard = mgr.state.lock().unwrap_or_else(|p| p.into_inner());
                            let Some(sess) = guard.session.clone() else {
                                break;
                            };
                            (sess, guard.local_host_unbound)
                        };
                        let local_id = mgr.endpoint.local_endpoint_id();
                        let local_addr = mgr.endpoint.local_peer_address().ok();
                        if !local_unbound {
                            let hb_req = HeartbeatDeviceRequest {
                                endpoint_id: local_id.as_str().to_owned(),
                                relay_url: local_addr
                                    .as_ref()
                                    .and_then(|a| a.relay_url.clone())
                                    .or_else(|| sess.relay_url.clone()),
                                direct_addrs: local_addr
                                    .map(|a| a.direct_addrs)
                                    .unwrap_or_default(),
                            };
                            match mgr.api.heartbeat_device(&sess.server_url, &sess.token, &hb_req).await {
                                Ok(_) => {}
                                Err(err) if err.contains("unauthorized") => {
                                    warn!("服务 30s 心跳检测到账号令牌失效，清理会话：{err}");
                                    if mgr.clear_session_if_generation(expected_gen).await.unwrap_or(false)
                                        || !mgr.has_session()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                Err(err) if is_device_unbound_error(&err) => {
                                    warn!("服务心跳发现本机主机已被账号解绑，停止自动重绑：{err}");
                                    if let Err(policy_err) =
                                        mgr.set_local_host_unbound_if_generation(expected_gen, true)
                                    {
                                        warn!("服务解绑后立即撤销动态信任失败：{policy_err}");
                                    }
                                }
                                Err(err) if err.contains("not_found") => {
                                    if mgr.session_generation.load(Ordering::SeqCst) == expected_gen {
                                        let _ = mgr.register_and_sync_once().await;
                                    }
                                    continue;
                                }
                                Err(err) => {
                                    debug!("服务 30s 心跳上报失败：{err}");
                                    continue;
                                }
                            }
                        }
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            continue;
                        }
                        let _guard = mgr.sync_lock.lock().await;
                        match mgr.ensure_register_context(expected_gen, None, false) {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(err) => {
                                debug!("服务心跳同步上下文已失效：{err}");
                                continue;
                            }
                        }
                        match mgr.api.list_devices_full(&sess.server_url, &sess.token).await {
                            Ok(list) => {
                                if mgr.update_cloud_endpoints_if_generation(expected_gen, &list)
                                    && let Err(err) = mgr.apply_effective_access_policy()
                                {
                                    warn!("服务心跳后发布有效访问策略失败：{err}");
                                }
                            }
                            Err(err) if err.contains("unauthorized") => {
                                drop(_guard);
                                if mgr.clear_session_if_generation(expected_gen).await.unwrap_or(false)
                                    || !mgr.has_session()
                                {
                                    break;
                                }
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        });
    }

    /// 仅当内存会话仍存在且代次匹配 `expected_gen` 时才更新云端同步端点白名单，返回是否已采纳。
    pub(super) fn update_cloud_endpoints_if_generation(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
    ) -> bool {
        self.update_cloud_endpoints_inner(expected_gen, cloud, false)
    }

    /// 重绑定 fresh list 专用入口，端点更新与清解绑必须在同一状态锁内原子完成。
    pub(super) fn update_cloud_endpoints_after_rebind_if_generation(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
    ) -> bool {
        self.update_cloud_endpoints_inner(expected_gen, cloud, true)
    }

    /// 根据调用路径决定是否清解绑，普通心跳和列表刷新绝不能意外恢复重绑定信任。
    fn update_cloud_endpoints_inner(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
        clear_local_host_unbound: bool,
    ) -> bool {
        {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || !guard
                    .session
                    .as_ref()
                    .is_some_and(|session| confirmed_user_id(session).is_some())
            {
                return false;
            }
        }
        let local_id = self.endpoint.local_endpoint_id();
        let mut controller_eps = Vec::new();
        for raw in &cloud.controller_endpoint_ids {
            if let Ok(ep) = EndpointIdentity::parse(raw)
                && ep != local_id
                && !controller_eps.contains(&ep)
            {
                controller_eps.push(ep);
            }
        }
        let mut synced_eps = Vec::new();
        let mut pulled_host_name = None;
        for item in &cloud.devices {
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            if ep == local_id {
                if !is_controller_device_view(item) {
                    pulled_host_name = Some(item.name.clone());
                }
                continue;
            }
            if is_controller_device_view(item) {
                if !controller_eps.contains(&ep) {
                    controller_eps.push(ep);
                }
            } else if !synced_eps.contains(&ep) {
                synced_eps.push(ep);
            }
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || !guard
                    .session
                    .as_ref()
                    .is_some_and(|session| confirmed_user_id(session).is_some())
            {
                return false;
            }
            guard.synced_endpoints = synced_eps;
            guard.controller_endpoints = controller_eps;
            if clear_local_host_unbound {
                guard.local_host_unbound = false;
            }
            guard.last_synced_instant = Some(Instant::now());
        }
        if let Some(name) = pulled_host_name {
            self.apply_pulled_host_name_if_generation(&name, expected_gen);
        }
        true
    }

    /// 返回当前云端绑定状态，供控制面快照让桌面端准确决定是否展示「重新绑定本机」。
    pub fn binding_state(&self) -> HostCloudBindingStateDto {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match (&guard.session, guard.local_host_unbound) {
            (None, _) => HostCloudBindingStateDto::Unauthenticated,
            (Some(_), true) => HostCloudBindingStateDto::Unbound,
            (Some(_), false) => HostCloudBindingStateDto::Bound,
        }
    }

    /// 在已持有状态锁时校验会话与显式重绑定目标是否一致。
    pub(super) fn validate_rebind_target_for_session(
        session: &StoredHostAccountSession,
        server_url: &str,
        user_id: Option<&str>,
    ) -> Result<(), String> {
        let normalize = |url: &str| url.trim().trim_end_matches('/').to_ascii_lowercase();
        if normalize(&session.server_url) != normalize(server_url) {
            return Err("重新绑定目标服务器与当前登录服务器不一致".to_owned());
        }
        let requested_user = user_id.map(str::trim).filter(|value| !value.is_empty());
        let current_user = confirmed_user_id(session);
        match (requested_user, current_user) {
            (Some(requested), Some(current)) if requested == current => Ok(()),
            (Some(_), Some(_)) => Err("重新绑定目标账号与当前登录账号不一致".to_string()),
            (_, None) => Err("当前账号身份尚未确认，请联网同步后重试".to_string()),
            (None, Some(_)) => Err("重新绑定请求缺少 user_id，无法确认目标账号".to_string()),
        }
    }

    /// 校验当前活跃会话与显式重绑定目标；双方 user_id 必须同时存在且完全匹配，缺失任一方都失败。
    pub fn ensure_rebind_target(
        &self,
        server_url: &str,
        user_id: Option<&str>,
    ) -> Result<(), String> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(session) = guard.session.as_ref() else {
            return Err("系统服务当前未登录自建服务器账号，无法重新绑定本机".to_owned());
        };
        Self::validate_rebind_target_for_session(session, server_url, user_id)
    }

    /// 串行汇总基础访问策略与同账号免密端点并发布到 `HostSessionOrchestrator`。
    pub(super) fn apply_effective_access_policy(&self) -> Result<(), String> {
        let _apply_guard = self
            .policy_apply_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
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
        let local_id = self.endpoint.local_endpoint_id();
        let (identity_confirmed, local_unbound, synced_eps, controller_eps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard
                    .session
                    .as_ref()
                    .is_some_and(|session| confirmed_user_id(session).is_some()),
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
                        .map(|ep| (ep, SAME_ACCOUNT_HOST_CONTROLLER_TRUST_LABEL)),
                )
            {
                if ep == local_id {
                    continue;
                }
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
        self.orchestrator
            .update_access_policy(policy)
            .map_err(|err| format!("更新服务被控端访问策略失败：{err}"))
    }
}
