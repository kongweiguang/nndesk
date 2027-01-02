//! 入站同账号信任刷新、设备注册同步与显式重绑定流程（`cloud_sync` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::ports::transport::TransportEndpoint;
use nndesk_domain::EndpointIdentity;
use nndesk_infrastructure::cloud::{
    is_device_unbound_error,
    server_client::{RegisterDeviceRequest, device_os_to_api, is_host_device_view_for_endpoint},
};
use tracing::{debug, warn};

use super::{
    HostCloudSyncManager, KNOWN_PEER_SYNC_DEBOUNCE, PRE_HANDSHAKE_SYNC_TIMEOUT,
    UNKNOWN_PEER_SYNC_DEBOUNCE, confirmed_user_id,
};
use crate::shared_peer::current_device_os;

impl HostCloudSyncManager {
    /// 入站连接握手前按需短超时刷新同账号信任白名单（兼顾新登录秒连与退出即时吊销）。
    pub async fn refresh_trust_for_incoming_peer(&self, peer: &EndpointIdentity) {
        if *peer == self.endpoint.local_endpoint_id() {
            return;
        }
        if !*self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            return;
        }
        if self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .trusted_peers
            .iter()
            .any(|tp| &tp.peer_endpoint == peer && !tp.revoked)
        {
            return;
        }
        {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.local_host_unbound
                || !guard
                    .session
                    .as_ref()
                    .is_some_and(|session| confirmed_user_id(session).is_some())
            {
                return;
            }
        }
        let Ok(_sync_guard) =
            tokio::time::timeout(PRE_HANDSHAKE_SYNC_TIMEOUT, self.sync_lock.lock()).await
        else {
            return;
        };
        let (expected_gen, sess) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(sess) = guard.session.clone() else {
                return;
            };
            if guard.local_host_unbound || confirmed_user_id(&sess).is_none() {
                return;
            }
            let known =
                guard.synced_endpoints.contains(peer) || guard.controller_endpoints.contains(peer);
            let debounce = if known {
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
            (self.session_generation.load(Ordering::SeqCst), sess)
        };
        match tokio::time::timeout(
            PRE_HANDSHAKE_SYNC_TIMEOUT,
            self.api.list_devices_full(&sess.server_url, &sess.token),
        )
        .await
        {
            Ok(Ok(list)) => {
                if self.update_cloud_endpoints_if_generation(expected_gen, &list)
                    && let Err(err) = self.apply_effective_access_policy()
                {
                    warn!("服务入站预检后发布有效访问策略失败：{err}");
                }
            }
            Ok(Err(err)) if err.contains("unauthorized") => {
                drop(_sync_guard);
                let _ = self.clear_session_if_generation(expected_gen).await;
            }
            Ok(Err(err)) => debug!("服务握手前刷新云端白名单暂不可用：{err}"),
            Err(_) => debug!("服务握手前刷新云端白名单超时，沿用最近缓存"),
        }
    }

    /// 停止后台 30s 心跳任务。
    pub async fn shutdown(&self) {
        if let Some(cancel) = self.heartbeat_cancel.lock().await.take() {
            cancel.cancel();
        }
    }

    /// 持同步锁向云端注册本机并拉取账号设备列表；`rebind` 仅用于显式登录/重新绑定。
    /// 被解绑后绝不自动重注册，但仍允许拉取列表维护同账号信任白名单。
    pub(super) async fn register_and_sync_once(&self) -> Result<usize, String> {
        self.register_and_sync_once_with_rebind(false, None).await
    }

    /// 显式重绑定入口：仅登录/重新绑定携带 `rebind: true`，心跳与恢复始终普通注册。
    async fn register_and_sync_once_with_rebind(
        &self,
        force_rebind: bool,
        expected_target: Option<(&str, Option<&str>)>,
    ) -> Result<usize, String> {
        self.register_and_sync_once_with_rebind_at_generation(force_rebind, expected_target, None)
            .await
            .map(|(count, _)| count)
    }

    /// 注册/同步并返回本次校验通过的会话代次，供显式重绑定在重启心跳前复核是否发生账号切换。
    /// 设计约束：重绑定目标校验与会话代次复核必须在持有 `sync_lock` 后执行，确保排队期间账号切换
    /// 不会把旧请求的 `rebind: true` 注册发送给新账号。
    async fn register_and_sync_once_with_rebind_at_generation(
        &self,
        force_rebind: bool,
        expected_target: Option<(&str, Option<&str>)>,
        expected_generation: Option<u64>,
    ) -> Result<(usize, u64), String> {
        let _guard = self.sync_lock.lock().await;
        let (expected_gen, sess) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(session) = guard.session.as_ref() else {
                return Err(if expected_target.is_some() {
                    "系统服务当前未登录自建服务器账号，无法重新绑定本机".to_string()
                } else {
                    "服务未配置云端会话".to_string()
                });
            };
            let expected_gen = self.session_generation.load(Ordering::SeqCst);
            if let Some(expected) = expected_generation
                && expected_gen != expected
            {
                return Err("账号会话已切换，操作已取消".to_string());
            }
            (expected_gen, session.clone())
        };
        // 只有普通同步允许先补身份；显式重绑定必须在网络请求前已经满足完整目标约束。
        if expected_target.is_none() && !force_rebind && confirmed_user_id(&sess).is_none() {
            self.ensure_account_identity(expected_gen).await?;
        }
        let (expected_gen, sess, local_unbound) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(session) = guard.session.as_ref() else {
                return Err("账号会话已切换，操作已取消".to_string());
            };
            let current_gen = self.session_generation.load(Ordering::SeqCst);
            if current_gen != expected_gen
                || expected_generation.is_some_and(|expected| expected != current_gen)
            {
                return Err("账号会话已切换，操作已取消".to_string());
            }
            (current_gen, session.clone(), guard.local_host_unbound)
        };
        if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
            return Ok((0, expected_gen));
        }

        let local_id = self.endpoint.local_endpoint_id();
        let local_addr = self.endpoint.local_peer_address().ok();
        let direct_addrs = local_addr
            .as_ref()
            .map(|a| a.direct_addrs.clone())
            .unwrap_or_default();
        let relay_url = local_addr
            .as_ref()
            .and_then(|a| a.relay_url.clone())
            .or_else(|| sess.relay_url.clone());
        let name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        // 仅记录本次注册确认；动态信任要等注册后的权威清单提交后才恢复。
        let mut rebind_confirmed = false;
        if force_rebind || !local_unbound {
            let reg_req = RegisterDeviceRequest {
                endpoint_id: local_id.as_str().to_owned(),
                name,
                os: device_os_to_api(current_device_os()).to_owned(),
                role: Some("host".to_owned()),
                favorite: None,
                wol_mac: None,
                wol_broadcast: None,
                wol_port: None,
                host_endpoint_id: None,
                client_kind: Some("desktop".to_owned()),
                rebind: force_rebind,
                relay_url,
                direct_addrs,
            };
            if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
                return Ok((0, expected_gen));
            }
            match self
                .api
                .register_device(&sess.server_url, &sess.token, &reg_req)
                .await
            {
                Ok(view) => {
                    let Ok(view_endpoint) = EndpointIdentity::parse(&view.endpoint_id) else {
                        return Err("服务器返回了无效的注册端点，未确认本机绑定".to_string());
                    };
                    if view_endpoint != local_id {
                        return Err("服务器返回的注册端点与本机不一致，未确认本机绑定".to_string());
                    }
                    if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
                        return Ok((0, expected_gen));
                    }
                    if force_rebind {
                        rebind_confirmed = true;
                    }
                    self.apply_pulled_host_name_if_generation(&view.name, expected_gen);
                }
                Err(err) if is_device_unbound_error(&err) => {
                    let still_current = self.session_generation_matches(expected_gen);
                    if still_current {
                        self.set_local_host_unbound_if_generation(expected_gen, true)?;
                    }
                    if !still_current && force_rebind {
                        return Err("账号会话已切换，操作已取消".to_owned());
                    }
                    if force_rebind {
                        return Err(format!("服务本机仍被账号解绑：{err}"));
                    }
                }
                Err(err) => {
                    if err.contains("unauthorized") {
                        drop(_guard);
                        let _ = self.clear_session_if_generation(expected_gen).await;
                    }
                    return Err(err);
                }
            }
        }
        if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
            return Ok((0, expected_gen));
        }
        let list = match self
            .api
            .list_devices_full(&sess.server_url, &sess.token)
            .await
        {
            Ok(list) => list,
            Err(err) => {
                if err.contains("unauthorized") {
                    drop(_guard);
                    let _ = self.clear_session_if_generation(expected_gen).await;
                }
                return Err(err);
            }
        };
        if rebind_confirmed {
            let host_confirmed = list
                .devices
                .iter()
                .any(|item| is_host_device_view_for_endpoint(item, &local_id));
            if !host_confirmed {
                // 清单未确认目标 Host 时失败关闭，旧端点即使仍在内存中也不得恢复动态信任。
                self.set_local_host_unbound_if_generation(expected_gen, true)?;
                return Err("重绑定后的权威设备清单未包含本机主机，请稍后重试".to_string());
            }
        }
        let endpoints_updated = if rebind_confirmed {
            self.update_cloud_endpoints_after_rebind_if_generation(expected_gen, &list)
        } else {
            self.update_cloud_endpoints_if_generation(expected_gen, &list)
        };
        if !endpoints_updated {
            if force_rebind {
                return Err("账号会话已切换，操作已取消".to_owned());
            }
            return Ok((0, expected_gen));
        }
        if !self.ensure_register_context(expected_gen, expected_target, force_rebind)? {
            return Ok((0, expected_gen));
        }
        self.apply_effective_access_policy()?;
        Ok((list.devices.len(), expected_gen))
    }

    /// 在 HTTP 前与提交前统一核验代次、已确认身份及显式重绑目标。
    pub(super) fn ensure_register_context(
        &self,
        expected_gen: u64,
        expected_target: Option<(&str, Option<&str>)>,
        force_rebind: bool,
    ) -> Result<bool, String> {
        let validation = (|| {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return Err("账号会话已切换，操作已取消".to_string());
            }
            let session = guard
                .session
                .as_ref()
                .ok_or_else(|| "账号会话已切换，操作已取消".to_string())?;
            if confirmed_user_id(session).is_none() {
                return Err("账号身份尚未确认，请联网同步后重试".to_string());
            }
            if let Some((server_url, user_id)) = expected_target {
                Self::validate_rebind_target_for_session(session, server_url, user_id)?;
            }
            Ok(())
        })();
        match validation {
            Ok(()) => Ok(true),
            Err(err) if force_rebind || expected_target.is_some() => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// 在代次匹配时变更绑定状态，并立即重算绑定派生的动态信任。
    pub(super) fn set_local_host_unbound_if_generation(
        &self,
        expected_gen: u64,
        unbound: bool,
    ) -> Result<(), String> {
        let changed = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || guard.session.is_none()
                || guard.local_host_unbound == unbound
            {
                false
            } else {
                guard.local_host_unbound = unbound;
                true
            }
        };
        if changed {
            self.apply_effective_access_policy()?;
        }
        Ok(())
    }

    /// 核验当前登录会话仍存在且代次等于 `expected_gen`，避免旧账号响应污染新会话。
    fn session_generation_matches(&self, expected_gen: u64) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.session_generation.load(Ordering::SeqCst) == expected_gen && guard.session.is_some()
    }

    /// 将服务端对本机主机的权威名称应用到本地展示与被控编排器，不触发任何写回。
    /// 设计约束：在状态锁内原子核验会话代次与登录态并更新内存名称，释放全部锁后再回调编排器，
    /// 既关闭账号切换竞态覆盖新账号名称的窗口，也避免持锁回调形成锁序倒置。
    pub(super) fn apply_pulled_host_name_if_generation(
        &self,
        server_name: &str,
        expected_gen: u64,
    ) -> bool {
        let trimmed = server_name.trim();
        if trimmed.is_empty() || nndesk_application::is_placeholder_device_name(trimmed) {
            return false;
        }
        let clean: String = trimmed.chars().take(64).collect();
        let committed = {
            let state_guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || state_guard.session.is_none()
            {
                return false;
            }
            let mut name_guard = self.device_name.lock().unwrap_or_else(|p| p.into_inner());
            if *name_guard == clean {
                None
            } else {
                *name_guard = clean.clone();
                Some(clean)
            }
        };
        if let Some(clean) = committed {
            self.orchestrator.update_host_name(&clean);
            true
        } else {
            false
        }
    }

    /// 显式重新绑定本机主机并重启心跳：仅由 `RebindLocalHost` 控制面请求调用，
    /// 实际等待服务端确认并向上返回真实结果，绝不以一次性 JSON 标志隐式触发。
    async fn rebind_local_host_and_restart_heartbeat_impl(
        self: &Arc<Self>,
        operation_id: String,
        expected_target: Option<(&str, Option<&str>)>,
    ) -> Result<(), String> {
        let expected_generation = self.session_generation.load(Ordering::SeqCst);
        let (_, expected_gen) = match self
            .register_and_sync_once_with_rebind_at_generation(
                true,
                expected_target,
                Some(expected_generation),
            )
            .await
        {
            Ok(result) => result,
            Err(err) => {
                warn!(%operation_id, "系统服务显式重新绑定本机失败：{err}");
                return Err(err);
            }
        };
        if !self.session_generation_matches(expected_gen) {
            let err = "账号会话已切换，操作已取消".to_string();
            warn!(%operation_id, "系统服务显式重新绑定本机失败：{err}");
            return Err(err);
        }
        if self.has_session() {
            self.restart_heartbeat_task().await;
        }
        Ok(())
    }

    pub async fn rebind_local_host_and_restart_heartbeat(
        self: &Arc<Self>,
        operation_id: impl Into<String>,
    ) -> Result<(), String> {
        self.rebind_local_host_and_restart_heartbeat_impl(operation_id.into(), None)
            .await
    }

    /// 显式重绑定并携带请求目标，在 `sync_lock` 内校验目标与当前会话一致后才允许注册。
    pub async fn rebind_local_host_and_restart_heartbeat_for_target(
        self: &Arc<Self>,
        operation_id: impl Into<String>,
        server_url: &str,
        user_id: Option<&str>,
    ) -> Result<(), String> {
        self.rebind_local_host_and_restart_heartbeat_impl(
            operation_id.into(),
            Some((server_url, user_id)),
        )
        .await
    }
}
