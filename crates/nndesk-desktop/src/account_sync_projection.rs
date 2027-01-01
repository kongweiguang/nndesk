//! 账号与本地设备的只读可操作投影（`account_sync` 子模块）。
//!
//! @author kongweiguang

use std::collections::HashSet;

use nndesk_application::ports::{storage::DeviceRepository, transport::LanDiscovery};
use nndesk_domain::{Device, DeviceDiscoverySource, DeviceId, DeviceStatus, EndpointIdentity, SessionPhase};
use uuid::Uuid;

use super::{AccountIdentityState, AccountSyncManager};

impl AccountSyncManager {
    /// 按身份三态读取可操作设备投影；身份待确认时返回空列表，绝不回退本地或旧账号来源。
    /// - 账号态仅以 mDNS 补全匹配端点的在线与直连地址，不改写服务端名称/收藏/WoL；
    ///   同时合入用户显式星标收藏的外部本地设备（严格隔离于云端账号信任范围）；
    /// - 两种已确认身份态都会叠加本机已握手的活跃出站会话（桌面/单应用/轻量文件传输），消除在线态滞后。
    pub(crate) async fn load_actionable_devices(&self) -> Result<Vec<Device>, String> {
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        let scope = match self.account_identity_state() {
            AccountIdentityState::Confirmed { scope, .. } => Some(scope),
            AccountIdentityState::SignedOut { .. } => None,
            AccountIdentityState::PendingIdentity { .. } => return Ok(Vec::new()),
        };
        if let Some(scope) = scope {
            let mut devices = self
                .device_repo
                .list_account_devices(&scope)
                .await
                .map_err(|err| format!("读取账号设备列表失败：{err}"))?;
            let account_endpoints: HashSet<EndpointIdentity> =
                devices.iter().map(|d| d.endpoint_id.clone()).collect();
            if let Ok(local_devices) = self.device_repo.list_local_devices().await {
                for local in local_devices {
                    if local.favorite && !account_endpoints.contains(&local.endpoint_id) {
                        devices.push(local);
                    }
                }
            }
            if let Some(rt) = &runtime {
                if let Some(mdns) = &rt.lan_discovery {
                    let discovery: &dyn LanDiscovery = mdns.as_ref();
                    if let Ok(peers) = discovery.discovered_peers().await {
                        for peer in peers {
                            if let Some(dev) = devices
                                .iter_mut()
                                .find(|dev| dev.endpoint_id == peer.endpoint_id)
                            {
                                dev.mark_online(peer.addresses, peer.discovered_at);
                            }
                        }
                    }
                }
                overlay_active_outbound_sessions(rt, &mut devices);
            }
            sort_actionable_devices(&mut devices);
            return Ok(devices);
        }

        // 未登录时只读取显式本地/旧版本地来源，再与实时 mDNS 局域网节点合并；
        // 绝不把账号隔离的 `account_only` 设备泄漏到离线列表。
        let mut devices = self
            .device_repo
            .list_local_devices()
            .await
            .map_err(|err| format!("读取本地设备列表失败：{err}"))?;
        if let Some(rt) = &runtime {
            if let Some(mdns) = &rt.lan_discovery {
                let discovery: &dyn LanDiscovery = mdns.as_ref();
                if let Ok(peers) = discovery.discovered_peers().await {
                    for peer in peers {
                        let clean_lan_name = nndesk_application::clean_peer_display_name_for_os(
                            &peer.device_name,
                            peer.os,
                        );
                        if let Some(existing) = devices
                            .iter_mut()
                            .find(|dev| dev.endpoint_id == peer.endpoint_id)
                        {
                            existing.mark_online(peer.addresses, peer.discovered_at);
                            if nndesk_application::is_placeholder_device_name(&existing.name)
                                && !nndesk_application::is_placeholder_device_name(
                                    &peer.device_name,
                                )
                                && existing.name != clean_lan_name
                            {
                                existing.name = clean_lan_name;
                            }
                        } else if let Ok(mut discovered) = Device::new(
                            clean_lan_name,
                            peer.endpoint_id.clone(),
                            peer.os,
                            peer.discovered_at,
                        ) {
                            let identity = blake3::hash(peer.endpoint_id.as_str().as_bytes());
                            discovered.id = DeviceId(Uuid::from_bytes(
                                *identity
                                    .as_bytes()
                                    .first_chunk::<16>()
                                    .expect("BLAKE3 固定 32 字节"),
                            ));
                            discovered.discovery_source = DeviceDiscoverySource::LanMdns;
                            discovered.status = DeviceStatus::Online;
                            discovered.lan_addresses = peer.addresses;
                            discovered.last_seen_at = Some(peer.discovered_at);
                            devices.push(discovered);
                        }
                    }
                }
            }
            overlay_active_outbound_sessions(rt, &mut devices);
        }
        sort_actionable_devices(&mut devices);
        Ok(devices)
    }
}

/// 将本机已握手的活跃出站连接（桌面会话 `Streaming/Reconnecting`、单应用会话、轻量文件传输通道）
/// 叠加投影为对应设备在线状态，避免跨网远控连接进行中侧栏仍显示离线。
fn overlay_active_outbound_sessions(rt: &crate::runtime::DesktopRuntime, devices: &mut [Device]) {
    let mut active_endpoints: HashSet<EndpointIdentity> = HashSet::new();
    let mut active_device_ids: HashSet<DeviceId> = HashSet::new();

    {
        let sessions = rt
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for session in sessions.iter() {
            let snap = session.snapshot();
            let live = matches!(
                snap.phase,
                SessionPhase::Streaming | SessionPhase::Reconnecting { .. }
            ) || (!snap.phase.is_terminal() && session.active_transport().is_some());
            if live {
                active_endpoints.insert(snap.target_endpoint);
                if let Some(id) = session.device_id() {
                    active_device_ids.insert(id);
                }
            }
        }
    }

    {
        let transports = rt
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for (ep, entry) in transports.iter() {
            if !entry.cancel.is_cancelled() {
                active_endpoints.insert(ep.clone());
                active_device_ids.insert(entry.device_id);
            }
        }
    }

    {
        let standalone = rt
            .standalone_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for id in standalone.keys() {
            active_device_ids.insert(*id);
        }
    }

    for dev in devices.iter_mut() {
        if active_device_ids.contains(&dev.id) || active_endpoints.contains(&dev.endpoint_id) {
            dev.status = DeviceStatus::Online;
        }
    }
}

/// 设备列表统一排序：收藏置顶、在线优先、名称不区分大小写。
fn sort_actionable_devices(devices: &mut [Device]) {
    devices.sort_by(|lhs, rhs| {
        rhs.favorite
            .cmp(&lhs.favorite)
            .then_with(|| {
                (rhs.status == DeviceStatus::Online).cmp(&(lhs.status == DeviceStatus::Online))
            })
            .then_with(|| lhs.name.to_lowercase().cmp(&rhs.name.to_lowercase()))
    });
}
