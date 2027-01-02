//! 账号会话 UI 快照、访问策略/设备名发布、同账号免密开关与本机设备投影（`account_sync` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::ports::transport::PeerAddress;
use nndesk_domain::{AccessPolicy, DeviceInfoItem, DeviceInfoKind, EndpointIdentity};
use nndesk_infrastructure::HostCloudBindingStateDto;
use nndesk_ui::AccountSessionSnapshot;

use super::{
    AccountSyncManager, account_scope_from_session, resolve_local_self_network_info,
    strip_dynamic_same_account_trusted_peers,
};
use crate::shared_peer::resolve_effective_device_name;

impl AccountSyncManager {
    /// 返回当前面向 UI 的只读账号会话快照（含自建服务器通告的中继地址与 QAD 端口）。
    pub fn snapshot(&self) -> AccountSessionSnapshot {
        let service_unbound = self.service_host.as_ref().is_some_and(|svc| {
            svc.snapshot().local_host_binding_state == Some(HostCloudBindingStateDto::Unbound)
        });
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match &guard.session {
            Some(sess) => {
                let local_host_unbound = guard.local_host_unbound || service_unbound;
                let count_str = guard.last_sync_count.to_string();
                let mut sync_summary = if guard.controller_endpoints.is_empty() {
                    nndesk_ui::i18n::tf("desktop.account.sync_summary", &[("count", &count_str)])
                } else {
                    let controllers_str = guard.controller_endpoints.len().to_string();
                    nndesk_ui::i18n::tf(
                        "desktop.account.sync_summary_with_controllers",
                        &[("count", &count_str), ("controllers", &controllers_str)],
                    )
                };
                if local_host_unbound {
                    sync_summary = nndesk_ui::i18n::tf(
                        "desktop.account.sync_summary_with_unbound",
                        &[("summary", &sync_summary)],
                    );
                }
                if account_scope_from_session(sess).is_none() {
                    sync_summary =
                        nndesk_ui::i18n::t("desktop.account.identity_unconfirmed").to_owned();
                }
                let advertised_relay_url = sess
                    .relay_url
                    .clone()
                    .or_else(|| guard.discovered_relay.relay_url.clone());
                let qad_port = advertised_relay_url.as_deref().and_then(|url| {
                    sess.nat_discovery
                        .as_ref()
                        .and_then(|discovery| discovery.qad_for_relay(url))
                        .map(|entry| entry.port)
                        .or_else(|| {
                            guard
                                .discovered_relay
                                .nat_discovery
                                .as_ref()
                                .and_then(|discovery| discovery.qad_for_relay(url))
                                .map(|entry| entry.port)
                        })
                });
                AccountSessionSnapshot {
                    signed_in: true,
                    username: Some(sess.username.clone()),
                    server_url: sess.server_url.clone(),
                    sync_summary,
                    last_synced_at: guard.last_synced_at.clone(),
                    advertised_relay_url,
                    relay_quic_port: qad_port
                        .or(sess.relay_quic_port)
                        .or(guard.discovered_relay.relay_quic_port),
                    local_host_unbound,
                    session_generation: self.session_generation.load(Ordering::SeqCst),
                    account_scope: account_scope_from_session(sess),
                }
            }
            None => AccountSessionSnapshot {
                session_generation: self.session_generation.load(Ordering::SeqCst),
                ..AccountSessionSnapshot::default()
            },
        }
    }

    /// 按对端 `EndpointId` 查询云端最新同步的直连地址与中继 URL 提示，辅助 P2P 一键建链。
    pub fn peer_address_hint(&self, endpoint_id: &str) -> Option<PeerAddress> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peer_hints
            .get(endpoint_id)
            .cloned()
    }

    /// 返回当前已同步缓存的同账号移动端主控节点（`controller_endpoint_ids`）只读列表。
    pub fn controller_endpoints(&self) -> Vec<EndpointIdentity> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .controller_endpoints
            .clone()
    }

    /// 同步用户核心设置变更（设备名与基础 `AccessPolicy`），更新被控编排器主机名并在已登录时后台同步云端。
    pub fn update_base_policy_and_name(
        self: &Arc<Self>,
        policy: AccessPolicy,
        device_name: String,
    ) -> Result<(), String> {
        self.update_base_policy_and_name_with_service_sync(policy, device_name, true)
    }

    /// 供完整设置保存路径调用：在 `policy_apply_lock` 保护下先更新 `base_policy` 再合成发布有效策略，
    /// 失败时原子回滚 `base_policy`；普通设置保存只更新本地运行态，绝不隐式触发服务端改名 PATCH 或注册。
    pub(crate) fn update_base_policy_and_name_with_service_sync(
        self: &Arc<Self>,
        policy: AccessPolicy,
        device_name: String,
        push_to_service: bool,
    ) -> Result<(), String> {
        // 跨进程保存/推送前剥离可重算的动态记录，避免它们被 Host 持久化成静态授权。
        let policy = strip_dynamic_same_account_trusted_peers(policy);
        policy.validate().map_err(|err| {
            nndesk_ui::i18n::tf(
                "desktop.account.access_policy_update_failed",
                &[("error", &err.to_string())],
            )
        })?;
        let effective = resolve_effective_device_name(&device_name);
        {
            let _apply_guard = self
                .policy_apply_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let prev_policy = {
                let mut guard = self.base_policy.lock().unwrap_or_else(|p| p.into_inner());
                let prev = guard.clone();
                *guard = policy.clone();
                prev
            };
            if let Err(err) = self.apply_effective_access_policy_locked() {
                *self.base_policy.lock().unwrap_or_else(|p| p.into_inner()) = prev_policy;
                return Err(err);
            }
            let name_changed = {
                let mut guard = self.device_name.lock().unwrap_or_else(|p| p.into_inner());
                if *guard != effective {
                    *guard = effective.clone();
                    self.host_orchestrator.update_host_name(&effective);
                    true
                } else {
                    false
                }
            };
            if push_to_service && let Some(ref svc) = self.service_host {
                svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                    device_name: name_changed.then_some(effective),
                    access_policy: Some(policy),
                    ..nndesk_infrastructure::HostServiceConfigPatch::default()
                });
            }
        }
        Ok(())
    }

    /// 动态开关「允许同账号设备免密直接控制本机」，实时增删被控端信任白名单。
    pub fn set_allow_same_account_control(&self, allow: bool) -> Result<(), String> {
        self.set_allow_same_account_control_with_service_sync(allow, true)
    }

    /// 完整偏好保存可跳过内部推送，由外层与其他字段合并为单次 UpdateConfig；
    /// 更新与发布均受 `policy_apply_lock` 串行保护，失败时回滚旧开关。
    pub(crate) fn set_allow_same_account_control_with_service_sync(
        &self,
        allow: bool,
        push_to_service: bool,
    ) -> Result<(), String> {
        let _apply_guard = self
            .policy_apply_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_allow = {
            let mut guard = self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let prev = *guard;
            *guard = allow;
            prev
        };
        if let Err(err) = self.apply_effective_access_policy_locked() {
            *self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = prev_allow;
            return Err(err);
        }
        if push_to_service && let Some(ref svc) = self.service_host {
            svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                allow_same_account: Some(allow),
                ..nndesk_infrastructure::HostServiceConfigPatch::default()
            });
        }
        Ok(())
    }

    /// 读取只读「更多」设备投影；未登录或尚未同步时仍保留本机主机条目。
    pub fn more_devices_snapshot(&self) -> Vec<DeviceInfoItem> {
        let local = self.local_self_device_info();
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut items = vec![local.clone()];
        items.extend(
            guard
                .more_devices
                .iter()
                .filter(|item| !item.is_local && item.endpoint_id != local.endpoint_id)
                .cloned(),
        );
        items
    }

    /// 构造不依赖账号快照的本机主机只读条目，保证离线与注销态也能展示当前有效主机。
    ///
    /// 委派模式下严格通过 `resolve_local_self_network_info` 读取系统服务 `H` 的网络信息并在
    /// 离线时清空陈旧地址，避免误将桌面主控进程 `V` 的中继/直连地址投影成被控主机地址。
    pub(crate) fn local_self_device_info(&self) -> DeviceInfoItem {
        let endpoint_id = self.effective_host_endpoint_id();
        let name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let service_online = self
            .service_host
            .as_ref()
            .map(|service| service.is_online());
        let service_addr = match (&self.service_host, service_online) {
            (Some(service), Some(true)) => Some(service.peer_address()),
            _ => None,
        };
        let local_addr = if service_online.is_none() {
            self.endpoint.local_peer_address().ok()
        } else {
            None
        };
        let (relay_url, direct_addrs) = resolve_local_self_network_info(
            service_online,
            service_addr.as_ref(),
            local_addr.as_ref(),
        );
        DeviceInfoItem {
            endpoint_id,
            name,
            kind: DeviceInfoKind::LocalHost,
            platform: crate::server_client::device_os_to_api(
                crate::shared_peer::current_device_os(),
            )
            .to_owned(),
            online: Some(service_online.unwrap_or_else(|| !self.endpoint.is_closed())),
            last_seen_at: None,
            relay_url,
            direct_addrs,
            is_local: true,
            service_mode_summary: Some(if self.service_host.is_some() {
                nndesk_ui::i18n::t("desktop.account.host_mode_service").to_owned()
            } else {
                nndesk_ui::i18n::t("desktop.account.host_mode_desktop").to_owned()
            }),
        }
    }
}
