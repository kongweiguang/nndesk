//! 自建服务器设备注册合并、30s 心跳任务、同账号信任白名单合成与会话清理（`account_sync` 子模块）。
//!
//! @author kongweiguang

use std::{collections::HashMap, sync::Arc};

use chrono::{Local, Utc};
use nndesk_application::ports::{
    storage::{DeviceRepository, SecretVault, SettingsStore},
    transport::{PeerAddress, RelayPolicy, TransportEndpoint},
};
use nndesk_domain::{AccessMode, Device, EndpointIdentity, TrustRecord};
use nndesk_transport::CustomRelayHint;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::{ACCOUNT_SESSION_VAULT_KEY, AccountSyncManager, HEARTBEAT_INTERVAL};
use crate::{
    server_client::{
        HeartbeatDeviceRequest, RegisterDeviceRequest, ServerDeviceView, api_to_device_os,
        device_os_to_api,
    },
    shared_peer::current_device_os,
};

impl AccountSyncManager {
    /// 启动恢复登录态后，若当前已持久化策略指向同服自建中继，则重新挂载 QAD 端口与固定证书提示。
    pub(super) async fn reapply_matching_custom_relay_hint(&self) {
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        if let RelayPolicy::Custom(urls) = &current.relay_policy {
            let hint = self.custom_relay_hint_for(urls);
            if hint != CustomRelayHint::default()
                && let Err(err) = self
                    .endpoint
                    .apply_relay_policy_with_hint(current.relay_policy.clone(), hint)
                    .await
            {
                warn!("启动恢复自建中继 QAD 端口与固定证书失败：{err}");
            }
        }
    }

    /// 绑定本机节点并拉取当前账号全部云端设备，合并入本地 SQLite 与同账号免 PIN 信任白名单。
    pub(super) async fn register_local_and_sync(&self) -> Result<usize, String> {
        let sess = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
            .ok_or_else(|| "请先登录自建服务器账号后再同步设备".to_owned())?;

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
        let local_name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let reg_req = RegisterDeviceRequest {
            endpoint_id: local_id.as_str().to_owned(),
            name: if local_name.trim().is_empty() {
                "nnDesk".to_owned()
            } else {
                local_name
            },
            os: device_os_to_api(current_device_os()).to_owned(),
            favorite: None,
            wol_mac: None,
            wol_broadcast: None,
            relay_url,
            direct_addrs,
        };
        self.api
            .register_device(&sess.server_url, &sess.token, &reg_req)
            .await?;

        let cloud_devices = self.api.list_devices(&sess.server_url, &sess.token).await?;
        self.merge_cloud_devices(&cloud_devices).await?;
        self.apply_effective_access_policy()?;
        Ok(cloud_devices.len())
    }

    /// 将服务端返回的设备列表合并入本地 SQLite 设备簿并更新直连地址、WoL 信息与在线态缓存。
    pub(super) async fn merge_cloud_devices(
        &self,
        cloud: &[ServerDeviceView],
    ) -> Result<(), String> {
        let now = Utc::now();
        let local_id = self.endpoint.local_endpoint_id();
        let existing = self
            .device_repo
            .list_devices()
            .await
            .map_err(|err| format!("读取本地设备簿失败：{err}"))?;
        let mut by_ep: HashMap<String, Device> = existing
            .into_iter()
            .map(|dev| (dev.endpoint_id.as_str().to_owned(), dev))
            .collect();

        let mut peer_hints = HashMap::new();
        let mut synced_endpoints = Vec::new();
        let mut remote_count = 0usize;
        for item in cloud {
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            if ep == local_id {
                continue;
            }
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

            let mut dev = match by_ep.remove(ep.as_str()) {
                Some(mut existing_dev) => {
                    let _ = existing_dev.rename(&item.name, now);
                    existing_dev.favorite = item.favorite;
                    existing_dev.os = api_to_device_os(&item.os);
                    existing_dev
                }
                None => {
                    match Device::new(&item.name, ep.clone(), api_to_device_os(&item.os), now) {
                        Ok(mut created) => {
                            created.favorite = item.favorite;
                            created
                        }
                        Err(_) => continue,
                    }
                }
            };
            if let Some(mac) = item.wol_mac.as_deref()
                && let Ok(parsed_mac) = nndesk_domain::MacAddress::parse(mac)
            {
                let mut wol = nndesk_domain::WakeOnLanConfig::new(parsed_mac);
                if let Some(broadcast) = item.wol_broadcast.as_deref().map(str::trim)
                    && !broadcast.is_empty()
                {
                    wol.broadcast_addr = broadcast.to_owned();
                }
                dev.wol = Some(wol);
            }
            if item.online {
                dev.mark_online(item.direct_addrs.clone(), now);
            } else {
                dev.mark_offline(now);
            }
            if let Err(err) = self.device_repo.save_device(&dev).await {
                warn!(endpoint = %ep.short_label(), "写入云端同步设备至本地 SQLite 失败：{err}");
            }
        }

        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.peer_hints = peer_hints;
        guard.synced_endpoints = synced_endpoints;
        guard.last_sync_count = remote_count;
        guard.last_synced_at = Some(Local::now().format("%H:%M:%S").to_string());
        Ok(())
    }

    /// 重启 30s 周期心跳与设备在线态拉取任务，先取消旧任务防重复并发。
    pub(super) async fn restart_heartbeat_task(self: &Arc<Self>) {
        let next_cancel = CancellationToken::new();
        {
            let mut guard = self.heartbeat_cancel.lock().await;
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
                        let maybe_sess = mgr
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .session
                            .clone();
                        let Some(sess) = maybe_sess else {
                            break;
                        };
                        let local_id = mgr.endpoint.local_endpoint_id();
                        let local_addr = mgr.endpoint.local_peer_address().ok();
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
                        if let Err(err) = mgr
                            .api
                            .heartbeat_device(&sess.server_url, &sess.token, &hb_req)
                            .await
                        {
                            debug!("自建服务器 30s 心跳上报失败：{err}");
                            continue;
                        }
                        if let Ok(devices) = mgr
                            .api
                            .list_devices(&sess.server_url, &sess.token)
                            .await
                        {
                            let _ = mgr.merge_cloud_devices(&devices).await;
                            let _ = mgr.apply_effective_access_policy();
                        }
                    }
                }
            }
        });
    }

    /// 将基础 `AccessPolicy` 与同账号免 PIN 信任节点（当登录且开启开关时）合成后写入被控端编排器。
    pub(super) fn apply_effective_access_policy(&self) -> Result<(), String> {
        let mut policy = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let local_id = self.endpoint.local_endpoint_id();
        let (signed_in, synced_eps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (guard.session.is_some(), guard.synced_endpoints.clone())
        };

        if signed_in && allow_same {
            let now = Utc::now();
            for ep in synced_eps {
                if ep == local_id {
                    continue;
                }
                if !policy
                    .trusted_peers
                    .iter()
                    .any(|tp| tp.peer_endpoint == ep && !tp.revoked)
                {
                    policy.trusted_peers.push(TrustRecord {
                        peer_endpoint: ep,
                        display_name: "同账号信任设备".to_owned(),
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

    /// 清理本地内存态、加密 Vault 会话、后台心跳与同账号信任白名单。
    pub(super) async fn clear_local_session(&self) -> Result<(), String> {
        self.shutdown().await;
        let _ = self.vault.delete_secret(ACCOUNT_SESSION_VAULT_KEY).await;
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.session = None;
            guard.last_synced_at = None;
            guard.last_sync_count = 0;
            guard.peer_hints.clear();
            guard.synced_endpoints.clear();
        }
        self.apply_effective_access_policy()
    }
}

/// 忽略首尾空白与尾部斜杠，判断自定义中继 URL 列表是否指向指定通告中继地址。
pub(super) fn urls_contain_relay(urls: &[String], advertised: &str) -> bool {
    let target = advertised.trim().trim_end_matches('/');
    if target.is_empty() {
        return false;
    }
    urls.iter().any(|entry| {
        entry
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(target)
    })
}
