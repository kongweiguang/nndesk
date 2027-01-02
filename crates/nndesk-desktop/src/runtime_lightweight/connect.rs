//! 免视频流轻量 Plane 0+3 会话按需建链、鉴权协商与控制流接收泵（`runtime::lightweight` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ControlMessage, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        storage::DeviceRepository,
        transport::{PeerAddress, PeerTransport, TransportEndpoint},
    },
    viewer::handshake::{execute_viewer_auth, execute_viewer_stream_negotiation},
};
use nndesk_domain::{AccessMode, DeviceId, EndpointIdentity, StreamProfile};
use tokio_util::sync::CancellationToken;

use super::super::{CachedFileTransport, DesktopRuntime};
use crate::shared_peer::{current_device_os, now_unix_us};

impl DesktopRuntime {
    /// 获取目标设备（或一次性协助会话）的 Plane 3 传输句柄：
    /// 1. **会话优先**：若存在匹配 `effective_device_id` / `device_id` 的活跃 `LiveViewerSession`，直接复用其 `SessionMultiplexer`；
    /// 2. **缓存复用**：若已有存活的免视频轻量 Plane 0+3 连接则直接返回；
    /// 3. **按需建链**：拨号建立 `decodable_codecs = []` 的免视频流轻量 Plane 0+3 QUIC 会话，并同步热替换关联的端口映射句柄。
    pub async fn get_or_connect_file_transport(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<(EndpointIdentity, Arc<dyn PeerTransport>, bool), String> {
        let _connection_guard = self.app_resources.connect_device(device_id).await;
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id)
            && let Some(transport) = session.active_transport()
        {
            return Ok((session.snapshot().target_endpoint, transport, false));
        }

        let device = match self
            .device_repo
            .get_device(device_id)
            .await
            .map_err(|err| err.to_string())?
        {
            Some(dev) => dev,
            None if let Some(dev) = self.resolve_device_record(device_id) => dev,
            None => self
                .directory
                .list_merged_devices()
                .await
                .map_err(|err| format!("查询目标设备失败：{err}"))?
                .into_iter()
                .find(|dev| dev.id == device_id)
                .ok_or_else(|| {
                    "未找到目标设备或当前一次性远程协助会话已断开，请重新建立连接".to_owned()
                })?,
        };
        let endpoint_id = device.endpoint_id.clone();

        if let Some(session) = self
            .active_sessions_for_device(device_id, endpoint_id.as_str())
            .into_iter()
            .rev()
            .find(|s| s.active_transport().is_some())
            && let Some(transport) = session.active_transport()
        {
            return Ok((endpoint_id, transport, false));
        }

        if self.is_local_self_endpoint(&endpoint_id) {
            return Err(
                "目标设备指向本机自身节点，请先通过本机协助码建立回环桌面会话后再打开文件传输、端口映射或远程终端"
                    .to_owned(),
            );
        }

        if let Some(cached) = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&endpoint_id)
            .filter(|entry| !entry.cancel.is_cancelled())
            .map(|entry| Arc::clone(&entry.transport))
        {
            return Ok((endpoint_id, cached, true));
        }

        let mut peer_addr = PeerAddress::from_endpoint(endpoint_id.clone());
        peer_addr.direct_addrs = device.lan_addresses.clone();
        let cloud_hint = self.account_sync.peer_address_hint(endpoint_id.as_str());
        let mdns_lan_addrs = self
            .lan_discovery
            .as_ref()
            .and_then(|mdns| {
                mdns.discovered_peers_at(Instant::now())
                    .into_iter()
                    .find(|p| p.endpoint_id == endpoint_id)
            })
            .map(|p| p.addresses)
            .unwrap_or_default();
        crate::shared_peer::enrich_peer_address_with_hints(
            &mut peer_addr,
            cloud_hint.as_ref(),
            &mdns_lan_addrs,
        );

        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(12));
        let endpoint_port: Arc<dyn TransportEndpoint> = self.endpoint.clone();
        let transport: Arc<dyn PeerTransport> = Arc::from(
            endpoint_port
                .connect(peer_addr.clone(), deadline.as_instant())
                .await
                .map_err(|err| format!("建立轻量 Plane 0+3 会话失败：{err}"))?,
        );

        let settings = self.cached_settings();
        let mut light_profile = StreamProfile::balanced();
        light_profile.target_fps = 30;
        light_profile.audio_enabled = false;
        light_profile.clipboard_sync = false;
        let mut headless_caps = self.codec_report().viewer_capabilities();
        // 关键：清空 `supported_codecs` 显式告知被控端此会话为免视频流纯工具通道（仅启用 Plane 0 控制与 Plane 3 批量流）！
        headless_caps.supported_codecs.clear();

        let auth = self
            .resolve_peer_auth_credentials(
                &endpoint_id,
                None,
                self.is_same_account_synced_endpoint(&endpoint_id),
            )
            .await;
        let mut connect_req = ViewerConnectRequest {
            target: peer_addr,
            device_id: Some(device_id),
            access_mode: AccessMode::FullControl,
            profile: light_profile,
            auth_method: auth.primary_method,
            credential: auth.primary_credential,
            capabilities: headless_caps,
            client_name: settings.device_name,
            client_os: current_device_os(),
        };

        let handshake = async {
            let granted = match execute_viewer_auth(&transport, &connect_req, deadline).await {
                Ok(granted) => granted,
                Err(AppError::AuthFailed(first_err)) => {
                    if auth.used_saved_password {
                        let _ = self
                            .peer_credentials
                            .delete_unattended_password(&endpoint_id)
                            .await;
                        let _ = self
                            .window_cmd_tx
                            .send(crate::runtime::WindowCommand::RefreshConsoleSnapshots);
                        return Err(AppError::AuthFailed(
                            "已保存的无人值守密码被拒绝并已自动清除，请重新输入密码连接".to_owned(),
                        ));
                    }
                    if let (Some(alt_method), Some(alt_cred)) =
                        (auth.fallback_method, auth.fallback_credential)
                        && !deadline.is_expired()
                    {
                        connect_req.auth_method = alt_method;
                        connect_req.credential = alt_cred;
                        match execute_viewer_auth(&transport, &connect_req, deadline).await {
                            Ok(granted) => granted,
                            Err(AppError::AuthFailed(second_err)) => {
                                if auth.fallback_uses_saved_password {
                                    let _ = self
                                        .peer_credentials
                                        .delete_unattended_password(&endpoint_id)
                                        .await;
                                    let _ = self.window_cmd_tx.send(
                                        crate::runtime::WindowCommand::RefreshConsoleSnapshots,
                                    );
                                }
                                return Err(AppError::AuthFailed(second_err));
                            }
                            Err(err) => return Err(err),
                        }
                    } else {
                        return Err(AppError::AuthFailed(first_err));
                    }
                }
                Err(err) => return Err(err),
            };
            if granted != AccessMode::FullControl {
                return Err(AppError::PermissionDenied(
                    "对端仅授予观看权限，无法开启文件传输、端口映射或远程终端".to_owned(),
                ));
            }
            transport
                .send_control(&ControlMessage::PeerCapabilitiesExt {
                    feature_bits: nndesk_application::FEAT_APPS_CATALOG_V2
                        | nndesk_protocol::FEAT_APP_ICONS
                        | nndesk_protocol::FEAT_STANDALONE_APP_CATALOG
                        | nndesk_protocol::FEAT_TRANSFER_RESOLVED_PATH,
                    hw_encode: false,
                    capture_backend: String::new(),
                })
                .await?;
            execute_viewer_stream_negotiation(&transport, &connect_req, deadline).await
        }
        .await;

        let bootstrap = match handshake {
            Ok(b) => b,
            Err(err) => {
                let _ = transport
                    .close(
                        "lightweight session handshake failed",
                        deadline.as_instant(),
                    )
                    .await;
                return Err(format!(
                    "轻量会话通道鉴权失败（若尚未配对信任请先建立一次远控连接）：{err}"
                ));
            }
        };
        if let Some(real_host_name) = bootstrap.remote_host_name {
            self.heal_peer_device_name(endpoint_id.clone(), bootstrap.remote_os, real_host_name);
        }

        self.port_forward_runtime.rebind_transport_for_session(
            nndesk_domain::SessionId(device_id.0),
            Some(device_id),
            Arc::clone(&transport),
        );

        let cancel = CancellationToken::new();
        let catalog = Arc::new(crate::app_catalog::AppCatalog::new(
            bootstrap
                .remote_capabilities_ext
                .map(|info| info.feature_bits),
        ));
        let my_generation = self
            .file_transport_generation
            .fetch_add(1, Ordering::AcqRel);
        let previous = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                endpoint_id.clone(),
                CachedFileTransport {
                    generation: my_generation,
                    device_id,
                    transport: Arc::clone(&transport),
                    cancel: cancel.clone(),
                    catalog: Arc::clone(&catalog),
                },
            );
        if let Some(old) = previous {
            old.cancel.cancel();
            let old_transport = old.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = old_transport
                    .close("replaced lightweight transport", deadline.as_instant())
                    .await;
            });
        }
        let _ = self
            .window_cmd_tx
            .send(crate::runtime::WindowCommand::RefreshConsoleSnapshots);

        let drain_cancel = cancel;
        let drain_transport = Arc::clone(&transport);
        let rt_weak = Arc::downgrade(self);
        let ep_for_drain = endpoint_id.clone();
        self.runtime_handle.spawn(async move {
            loop {
                tokio::select! {
                    _ = drain_cancel.cancelled() => break,
                    res = drain_transport.recv_video_frame() => {
                        if !matches!(res, Ok(Some(_))) {
                            break;
                        }
                    }
                    res = drain_transport.recv_control() => match res {
                        Ok(Some(ControlMessage::InstalledAppsList { apps })) => catalog.publish(apps),
                        Ok(Some(ControlMessage::AppsCatalogV2 { apps })) => catalog.publish(apps),
                        Ok(Some(ControlMessage::StandaloneApps { request_id, apps, error })) => catalog.publish_standalone(request_id, apps, error),
                        Ok(Some(ControlMessage::AppIconsResponse { icons })) => catalog.publish_icons(icons),
                        Ok(Some(ControlMessage::PeerCapabilitiesExt { feature_bits, .. })) => {
                            catalog.capabilities.send_replace(Some(feature_bits));
                        }
                        Ok(Some(ControlMessage::HostInfo {
                            host_os,
                            host_name,
                            ..
                        })) => {
                            if let Some(rt) = rt_weak.upgrade() {
                                rt.heal_peer_device_name(
                                    ep_for_drain.clone(),
                                    Some(host_os),
                                    host_name,
                                );
                            }
                        }
                        Ok(Some(ControlMessage::Ping { seq, client_ts_us })) => {
                            let _ = drain_transport
                                .send_control(&ControlMessage::Pong {
                                    seq,
                                    client_ts_us,
                                    host_rx_us: now_unix_us(),
                                })
                                .await;
                        }
                        Ok(Some(_)) => {}
                        _ => break,
                    },
                }
            }
            drain_cancel.cancel();
            if let Some(rt) = rt_weak.upgrade() {
                let mut guard = rt.file_transports.lock().unwrap_or_else(|p| p.into_inner());
                if guard
                    .get(&ep_for_drain)
                    .is_some_and(|entry| entry.generation == my_generation)
                {
                    guard.remove(&ep_for_drain);
                    let _ = rt
                        .window_cmd_tx
                        .send(crate::runtime::WindowCommand::RefreshConsoleSnapshots);
                }
            }
        });

        Ok((endpoint_id, transport, true))
    }
}
