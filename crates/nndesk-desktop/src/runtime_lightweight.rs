//! 免视频流轻量 Plane 0+3 会话池与按设备/会话隔离的传输解析（`DesktopRuntime` 子模块）：
//! - 优先按 `effective_device_id`（含一次性远程协助 `DeviceId(session_id.0)`）命中已打开会话的底层 `PeerTransport`；
//! - 未开启远程桌面窗口时自动按需建立 `decodable_codecs = []` 的纯 Plane 0+3 轻量 QUIC 会话（不拉起被控端 DXGI 屏幕采集与视频编码器），
//!   同时服务于独立文件传输、免桌面端口映射与独立远程持久化终端！
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, ControlMessage, InstalledAppDescriptor, ShutdownDeadline,
    ViewerConnectRequest,
    ports::{
        storage::DeviceRepository,
        transport::{PeerAddress, PeerTransport, TransportEndpoint},
    },
    viewer::handshake::{execute_viewer_auth, execute_viewer_stream_negotiation},
};
use nndesk_domain::{AccessMode, Device, DeviceId, EndpointIdentity, StreamProfile};
use tokio_util::sync::CancellationToken;

use super::{CachedFileTransport, DesktopRuntime, WindowCommand};
use crate::shared_peer::{current_device_os, now_unix_us};

impl DesktopRuntime {
    /// 读取内存缓存的最新合并设备列表（GPUI 主线程 0ms 无阻塞读取）。
    pub fn cached_devices(&self) -> Vec<Device> {
        self.cached_devices
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 用最新合并设备列表原子刷新内存缓存并通知主控制台视图增量重绘。
    pub fn set_cached_devices(&self, devices: Vec<Device>) {
        *self
            .cached_devices
            .write()
            .unwrap_or_else(|p| p.into_inner()) = devices;
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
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
            if let Ok(fresh) = rt.directory.list_merged_devices().await {
                let changed = {
                    let prev = rt.cached_devices.read().unwrap_or_else(|p| p.into_inner());
                    *prev != fresh
                };
                *rt.cached_devices.write().unwrap_or_else(|p| p.into_inner()) = fresh;
                if changed {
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
                session.device_name.clone(),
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
            return session.device_name.clone();
        }
        self.resolve_device_record(device_id)
            .map(|dev| dev.name)
            .unwrap_or_else(|| "远端设备".to_owned())
    }

    /// 驱逐并回收指定节点的缓存轻量 Plane 0+3 连接。
    pub fn evict_file_transport(&self, endpoint_id: &EndpointIdentity) {
        let removed = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(endpoint_id);
        if let Some(entry) = removed {
            entry.cancel.cancel();
            let transport = entry.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = transport
                    .close("evict lightweight transport", deadline.as_instant())
                    .await;
            });
        }
    }

    /// 按设备主键驱逐对应的独立缓存轻量 Plane 0+3 连接（若该设备仍有活跃端口映射隧道在监听则保留连接不断流）。
    pub fn evict_file_transport_for_device(&self, device_id: DeviceId) {
        if self
            .port_forward_runtime
            .active_count_for_session(nndesk_domain::SessionId(device_id.0), Some(device_id))
            > 0
        {
            return;
        }
        let removed: Vec<CachedFileTransport> = {
            let mut guard = self
                .file_transports
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let matched_keys: Vec<EndpointIdentity> = guard
                .iter()
                .filter(|(_, entry)| entry.device_id == device_id)
                .map(|(ep, _)| ep.clone())
                .collect();
            matched_keys
                .into_iter()
                .filter_map(|ep| guard.remove(&ep))
                .collect()
        };
        for entry in removed {
            entry.cancel.cancel();
            let transport = entry.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = transport
                    .close("lightweight transport evicted", deadline.as_instant())
                    .await;
            });
        }
    }

    /// 返回当前缓存的独立轻量 Plane 0+3 连接数量。
    pub fn cached_file_transport_count(&self) -> usize {
        self.file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 零阻塞读取指定设备在轻量 Plane 0+3 缓存连接中已获取的远端已安装应用列表。
    pub fn cached_lightweight_installed_apps(
        &self,
        device_id: DeviceId,
    ) -> Vec<InstalledAppDescriptor> {
        let guard = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard
            .values()
            .find(|entry| entry.device_id == device_id && !entry.cancel.is_cancelled())
            .map(|entry| {
                entry
                    .installed_apps_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            })
            .unwrap_or_default()
    }

    /// 未开启远程桌面窗口时通过免视频轻量 Plane 0+3 会话查询目标设备已安装应用列表。
    pub async fn query_installed_apps_via_lightweight(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        let (endpoint_id, transport, _) =
            self.get_or_connect_file_transport(device_id)
                .await
                .map_err(|_| {
                    "请先建立一次该设备的远程桌面连接以完成配对信任并扫描已安装应用，或在下方手动填写应用路径"
                        .to_owned()
                })?;
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id) {
            let waiter = session.register_installed_apps_waiter();
            transport
                .send_control(&ControlMessage::ListInstalledApps)
                .await
                .map_err(|err| format!("请求远端已安装应用列表失败：{err}"))?;
            return match tokio::time::timeout(Duration::from_secs(5), waiter).await {
                Ok(Ok(apps)) => Ok(apps),
                _ => {
                    let cached = session.cached_installed_apps();
                    if !cached.is_empty() {
                        Ok(cached)
                    } else {
                        Err("等待被控端返回已安装应用列表超时，请手动输入应用路径".to_owned())
                    }
                }
            };
        }

        let (tx, rx) = tokio::sync::oneshot::channel();
        let cache_ref = {
            let guard = self
                .file_transports
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let entry = guard
                .get(&endpoint_id)
                .filter(|e| !e.cancel.is_cancelled())
                .ok_or_else(|| "轻量会话连接已断开，请重试或手动填写应用路径".to_owned())?;
            entry
                .installed_apps_waiters
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(tx);
            Arc::clone(&entry.installed_apps_cache)
        };
        transport
            .send_control(&ControlMessage::ListInstalledApps)
            .await
            .map_err(|err| format!("请求远端已安装应用列表失败：{err}"))?;
        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(apps)) => Ok(apps),
            _ => {
                let cached = cache_ref.lock().unwrap_or_else(|p| p.into_inner()).clone();
                if !cached.is_empty() {
                    Ok(cached)
                } else {
                    Err("等待被控端返回已安装应用列表超时，请手动输入应用路径".to_owned())
                }
            }
        }
    }

    /// 获取目标设备（或一次性协助会话）的 Plane 3 传输句柄：
    /// 1. **会话优先**：若存在匹配 `effective_device_id` / `device_id` 的活跃 `LiveViewerSession`，直接复用其 `SessionMultiplexer`；
    /// 2. **缓存复用**：若已有存活的免视频轻量 Plane 0+3 连接则直接返回；
    /// 3. **按需建链**：拨号建立 `decodable_codecs = []` 的免视频流轻量 Plane 0+3 QUIC 会话，并同步热替换关联的端口映射句柄。
    pub async fn get_or_connect_file_transport(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<(EndpointIdentity, Arc<dyn PeerTransport>, bool), String> {
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id)
            && let Some(transport) = session.active_transport()
        {
            return Ok((session.snapshot().target_endpoint, transport, false));
        }

        let device = match self.device_repo.get_device(device_id).await {
            Ok(Some(dev)) => dev,
            _ => self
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

        if endpoint_id == self.endpoint.local_endpoint_id() {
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
        if peer_addr.direct_addrs.is_empty()
            && peer_addr.relay_url.is_none()
            && let Some(hint) = self.account_sync.peer_address_hint(endpoint_id.as_str())
        {
            peer_addr.direct_addrs = hint.direct_addrs;
            peer_addr.relay_url = hint.relay_url;
        }
        if peer_addr.direct_addrs.is_empty()
            && let Some(mdns) = &self.lan_discovery
            && let Some(peer) = mdns
                .discovered_peers_at(Instant::now())
                .into_iter()
                .find(|p| p.endpoint_id == endpoint_id)
        {
            peer_addr.direct_addrs = peer.addresses;
        }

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
        let mut headless_caps = self.codec_report.viewer_capabilities();
        // 关键：清空 `supported_codecs` 显式告知被控端此会话为免视频流纯工具通道（仅启用 Plane 0 控制与 Plane 3 批量流）！
        headless_caps.supported_codecs.clear();

        let connect_req = ViewerConnectRequest {
            target: peer_addr,
            device_id: Some(device_id),
            access_mode: AccessMode::FullControl,
            profile: light_profile,
            auth_method: AuthMethod::TrustedPeerKey,
            credential: b"trusted-peer".to_vec(),
            capabilities: headless_caps,
            client_name: settings.device_name,
            client_os: current_device_os(),
        };

        let handshake = async {
            let granted = execute_viewer_auth(&transport, &connect_req, deadline).await?;
            if granted != AccessMode::FullControl {
                return Err(AppError::PermissionDenied(
                    "对端仅授予观看权限，无法开启文件传输、端口映射或远程终端".to_owned(),
                ));
            }
            let _ = execute_viewer_stream_negotiation(&transport, &connect_req, deadline).await?;
            Ok::<_, AppError>(())
        }
        .await;

        if let Err(err) = handshake {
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

        self.port_forward_runtime.rebind_transport_for_session(
            nndesk_domain::SessionId(device_id.0),
            Some(device_id),
            Arc::clone(&transport),
        );

        let cancel = CancellationToken::new();
        let installed_apps_cache = Arc::new(Mutex::new(Vec::new()));
        let installed_apps_waiters: Arc<
            Mutex<Vec<tokio::sync::oneshot::Sender<Vec<InstalledAppDescriptor>>>>,
        > = Arc::new(Mutex::new(Vec::new()));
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
                    installed_apps_cache: Arc::clone(&installed_apps_cache),
                    installed_apps_waiters: Arc::clone(&installed_apps_waiters),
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
                        Ok(Some(ControlMessage::InstalledAppsList { apps })) => {
                            *installed_apps_cache.lock().unwrap_or_else(|p| p.into_inner()) =
                                apps.clone();
                            let waiters: Vec<_> = installed_apps_waiters
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .drain(..)
                                .collect();
                            for waiter in waiters {
                                let _ = waiter.send(apps.clone());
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
                }
            }
        });

        Ok((endpoint_id, transport, true))
    }
}
