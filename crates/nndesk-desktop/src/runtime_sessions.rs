//! 主控端会话注册表、具象 `IrohPeerTransport` 捕获端点包装器与会话启动编排（`DesktopRuntime` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use chrono::Utc;
use nndesk_application::{
    AppError, ApplicationTaskExecutor, BulkChannelKind, ControlMessage, ShutdownDeadline,
    ViewerConnectRequest,
    ports::{
        media::VirtualDisplayPort,
        system::ClipboardPort,
        transport::{
            BulkStream, IncomingVideoFrame, LanDiscovery, PeerAddress, PeerConnectionStats,
            PeerTransport, RelayPolicy, TransportEndpoint,
        },
    },
};
use nndesk_domain::{DeviceId, EndpointIdentity, QuickLaunchApp, SessionId};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};
use nndesk_transport::{EndpointConfig, IrohPeerTransport, IrohTransportEndpoint};
use nndesk_ui::SessionLaunchRequest;
use tracing::warn;
use uuid::Uuid;

use super::{
    CachedFileTransport, DesktopRuntime, VIEWER_CONNECT_TIMEOUT, WindowCommand,
    primary_local_display_spec, resolve_launch_auth_strategy,
};
use crate::{
    shared_peer::{SharedPeerTransport, current_device_os, generate_pin_entropy},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};

/// 本机自身票据回环连接包装器：持有独立临时客户端 `IrohTransportEndpoint`，避免同节点 `Connecting to ourself is not supported` 错误并在关闭时一并回收。
struct SelfLoopbackPeerTransport {
    inner: SharedPeerTransport,
    client_endpoint: Arc<IrohTransportEndpoint>,
}

#[async_trait::async_trait]
impl PeerTransport for SelfLoopbackPeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }
    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }
    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        self.inner.send_control(message).await
    }
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        self.inner.recv_control().await
    }
    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        self.inner.send_datagram(packet).await
    }
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        self.inner.recv_datagram().await
    }
    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.inner.send_video_frame(header, payload).await
    }
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        self.inner.recv_video_frame().await
    }
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        self.inner.open_bulk_stream(kind).await
    }
    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        self.inner.accept_bulk_stream().await
    }
    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        let res = self.inner.close(reason, deadline).await;
        let _ = self.client_endpoint.shutdown(deadline).await;
        res
    }
}

/// 包装 `IrohTransportEndpoint`，在 `ViewerSessionOrchestrator` 建链时透明捕获具象 `Arc<IrohPeerTransport>`，
/// 使 `viewer_pumps` 可直接订阅 `StreamReset` 断链事件实现 0ms IDR 自愈（并支持本机协助码自回环连接）。
struct ViewerEndpointAdapter {
    endpoint: Arc<IrohTransportEndpoint>,
    captured_peer: Arc<Mutex<Option<Arc<IrohPeerTransport>>>>,
}

#[async_trait::async_trait]
impl TransportEndpoint for ViewerEndpointAdapter {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.endpoint.local_endpoint_id()
    }

    async fn apply_relay_policy(&self, policy: RelayPolicy) -> Result<(), AppError> {
        self.endpoint.apply_relay_policy(policy).await
    }

    async fn connect(
        &self,
        mut target: PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        if target.endpoint_id == self.endpoint.local_endpoint_id() {
            if target.direct_addrs.is_empty()
                && let Ok(local_addr) = self.endpoint.local_peer_address()
            {
                target.direct_addrs = local_addr.direct_addrs;
            }
            let client_endpoint =
                Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
            let peer = match client_endpoint.connect_peer(target, deadline).await {
                Ok(p) => Arc::new(p),
                Err(err) => {
                    let _ = client_endpoint.shutdown(deadline).await;
                    return Err(err);
                }
            };
            *self.captured_peer.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&peer));
            return Ok(Box::new(SelfLoopbackPeerTransport {
                inner: SharedPeerTransport::new(peer),
                client_endpoint,
            }));
        }
        let peer = Arc::new(self.endpoint.connect_peer(target, deadline).await?);
        *self.captured_peer.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&peer));
        Ok(Box::new(SharedPeerTransport::new(peer)))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        self.endpoint.accept().await
    }

    async fn shutdown(&self, deadline: Instant) -> Result<(), AppError> {
        self.endpoint.shutdown(deadline).await
    }
}

impl DesktopRuntime {
    /// 按 `SessionId` 精确查找活跃主控端会话（支持一次性远程协助无 `device_id` 场景零串台定位）。
    pub fn find_viewer_session_by_id(
        &self,
        session_id: SessionId,
    ) -> Option<Arc<LiveViewerSession>> {
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|s| s.session_id() == session_id && !s.snapshot().phase.is_terminal())
            .cloned()
    }

    /// 按对端 `EndpointIdentity` 字符串查找最新一条处于非终态且具备活跃传输的主控端会话句柄。
    pub fn find_viewer_session_by_endpoint(
        &self,
        endpoint: &str,
    ) -> Option<Arc<LiveViewerSession>> {
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|s| {
                let snap = s.snapshot();
                snap.target_endpoint.as_str() == endpoint
                    && !snap.phase.is_terminal()
                    && s.active_transport().is_some()
            })
            .cloned()
    }

    /// 按有效 `DeviceId`（含一次性远程协助映射的 `DeviceId(session_id.0)`）优先定位活跃主控会话。
    pub fn find_viewer_session_for_effective_device(
        &self,
        device_id: DeviceId,
    ) -> Option<Arc<LiveViewerSession>> {
        let ep_hint = self
            .cached_devices()
            .into_iter()
            .find(|d| d.id == device_id)
            .map(|d| d.endpoint_id.as_str().to_owned())
            .unwrap_or_default();
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|s| {
                let snap = s.snapshot();
                !snap.phase.is_terminal()
                    && s.active_transport().is_some()
                    && (s.effective_device_id() == device_id
                        || s.device_id() == Some(device_id)
                        || (!ep_hint.is_empty() && snap.target_endpoint.as_str() == ep_hint))
            })
            .cloned()
    }

    /// 返回匹配指定设备主键或对端 `EndpointIdentity` 的全部非终态活跃主控会话。
    pub fn active_sessions_for_device(
        &self,
        device_id: DeviceId,
        endpoint: &str,
    ) -> Vec<Arc<LiveViewerSession>> {
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|s| {
                let snap = s.snapshot();
                !snap.phase.is_terminal()
                    && (s.effective_device_id() == device_id
                        || s.device_id() == Some(device_id)
                        || (!endpoint.is_empty() && snap.target_endpoint.as_str() == endpoint))
            })
            .cloned()
            .collect()
    }

    /// 按会话主键从注册表摘除已关闭的主控端会话。
    pub fn remove_viewer_session(&self, session_id: SessionId) -> bool {
        let mut guard = self
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let before = guard.len();
        guard.retain(|s| s.session_id() != session_id);
        guard.len() != before
    }

    /// 返回当前注册表中登记的主控端会话数量。
    pub fn viewer_session_count(&self) -> usize {
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 立即唤醒全部非终态活跃主控会话窗口（主窗与独立副屏窗），用于端口映射徽章等跨窗状态 0ms 刷新。
    pub fn notify_all_session_windows(&self) {
        let sessions: Vec<Arc<LiveViewerSession>> = self
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|s| !s.snapshot().phase.is_terminal())
            .cloned()
            .collect();
        for session in sessions {
            session.notify_all_session_windows();
        }
    }

    /// 返回当前有效的 6 位临时访问 PIN；若到期或已消耗则即时自动续签。
    pub fn temporary_pin(&self) -> String {
        if let Ok(entropy) = generate_pin_entropy()
            && let Ok(pin) = self
                .host_orchestrator
                .ensure_fresh_temporary_pin(entropy, Utc::now())
        {
            let code = pin.code().to_owned();
            *self.current_pin.lock().unwrap_or_else(|p| p.into_inner()) = code.clone();
            return code;
        }
        self.current_pin
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 刷新 6 位临时访问 PIN。
    pub fn rotate_pin(&self) -> Result<String, AppError> {
        let pin = self
            .host_orchestrator
            .rotate_temporary_pin_with_policy(generate_pin_entropy()?, Utc::now())?;
        let code = pin.code().to_owned();
        *self.current_pin.lock().unwrap_or_else(|p| p.into_inner()) = code.clone();
        Ok(code)
    }

    /// 启动一条新的主控端实时会话并通知 GPUI 前台打开独立原生会话窗口。
    pub fn launch_viewer_session(
        self: &Arc<Self>,
        req: SessionLaunchRequest,
    ) -> Result<Arc<LiveViewerSession>, AppError> {
        self.launch_viewer_session_with_app(req, None)
    }

    /// 启动一条主控端实时会话，绑定 `PortForwardRuntime` 断线重连热替换钩子与 `IrohPeerTransport` 捕获槽。
    pub fn launch_viewer_session_with_app(
        self: &Arc<Self>,
        req: SessionLaunchRequest,
        launch_app: Option<QuickLaunchApp>,
    ) -> Result<Arc<LiveViewerSession>, AppError> {
        let mut ticket = self.directory.parse_connect_target(&req.target_input)?;
        if ticket.address.direct_addrs.is_empty()
            && ticket.address.relay_url.is_none()
            && let Some(hint) = self
                .account_sync
                .peer_address_hint(ticket.address.endpoint_id.as_str())
        {
            ticket.address.direct_addrs = hint.direct_addrs;
            ticket.address.relay_url = hint.relay_url;
        }
        if ticket.address.direct_addrs.is_empty()
            && let Some(mdns) = &self.lan_discovery
            && let Some(peer) = mdns
                .discovered_peers_at(Instant::now())
                .into_iter()
                .find(|p| p.endpoint_id == ticket.address.endpoint_id)
        {
            ticket.address.direct_addrs = peer.addresses;
        }
        let device_name = self.resolve_display_name(
            req.device_id,
            &ticket.address.endpoint_id,
            ticket.device_name,
        );
        let (auth_method, fallback_auth_method, credential_bytes) =
            resolve_launch_auth_strategy(req.credential.as_deref());

        let settings = self.cached_settings();
        let connect_req = ViewerConnectRequest {
            target: ticket.address,
            device_id: req.device_id,
            access_mode: req.access_mode,
            profile: req.profile,
            auth_method,
            credential: credential_bytes,
            capabilities: self.codec_report.viewer_capabilities(),
            client_name: settings.device_name,
            client_os: current_device_os(),
        };

        let captured_peer = Arc::new(Mutex::new(None));
        let endpoint_port: Arc<dyn TransportEndpoint> = Arc::new(ViewerEndpointAdapter {
            endpoint: Arc::clone(&self.endpoint),
            captured_peer: Arc::clone(&captured_peer),
        });
        let clip_port: Option<Arc<dyn ClipboardPort>> = Some(self.clipboard.clone());
        let session = LiveViewerSession::create(ViewerSessionInit {
            device_name,
            runtime: self.runtime_handle.clone(),
            endpoint: endpoint_port,
            request: connect_req,
            file_transfer: Arc::clone(&self.file_transfer),
            clipboard: clip_port,
            diagnostics_dir: self.layout.root().to_path_buf(),
            prefer_hardware_decoder: true,
            enable_audio_playback: true,
        })?;
        session.set_iroh_transport_slot(captured_peer);
        session.set_preferred_display_id(req.preferred_display_id);
        session.set_fallback_auth_method(fallback_auth_method);
        session.set_launch_app_on_connect(launch_app);
        session.set_local_display_spec(primary_local_display_spec(&self.displays));
        let prefs_for_mapping = Arc::clone(&self.prefs);
        session.set_mac_key_mapping_reader(Arc::new(move || {
            prefs_for_mapping.ui_preferences().mac_key_mapping
        }));
        let pf_runtime = Arc::clone(&self.port_forward_runtime);
        let sess_weak = Arc::downgrade(&session);
        session.set_on_transport_ready(Arc::new(move |sid, dev_id, transport| {
            if pf_runtime.rebind_transport_for_session(sid, dev_id, transport) > 0
                && let Some(s) = sess_weak.upgrade()
            {
                s.notify_all_session_windows();
            }
        }));

        {
            let mut guard = self
                .viewer_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.retain(|s| !s.snapshot().phase.is_terminal());
            guard.push(Arc::clone(&session));
        }

        let session_for_connect = Arc::clone(&session);
        self.runtime_handle.spawn(async move {
            let deadline = ShutdownDeadline::from_timeout(VIEWER_CONNECT_TIMEOUT);
            if let Err(err) = session_for_connect.connect_and_start(deadline).await {
                warn!("主控端会话建链失败：{err}");
            }
        });

        let _ = self.window_cmd_tx.send(WindowCommand::OpenSessionWindow {
            session: Arc::clone(&session),
        });
        Ok(session)
    }

    /// 依次按内存设备簿缓存、票据名称、短节点 ID 推导会话窗口展示标题（零 `block_on`）。
    fn resolve_display_name(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: &EndpointIdentity,
        ticket_name: Option<String>,
    ) -> String {
        if let Some(id) = device_id
            && let Some(dev) = self.cached_devices().into_iter().find(|d| d.id == id)
        {
            return dev.name;
        }
        ticket_name.unwrap_or_else(|| endpoint_id.short_label())
    }

    /// 记录指定端口映射规则的归属设备 ID。
    pub fn set_port_forward_rule_owner(&self, rule_id: Uuid, device_id: DeviceId) {
        self.port_forward_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(rule_id, device_id);
    }

    /// 查询指定端口映射规则的归属设备 ID。
    pub fn port_forward_rule_owner(&self, rule_id: Uuid) -> Option<DeviceId> {
        self.port_forward_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&rule_id)
            .copied()
    }

    /// 移除指定端口映射规则的归属记录。
    pub fn remove_port_forward_rule_owner(&self, rule_id: Uuid) {
        self.port_forward_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&rule_id);
    }

    /// 按统一绝对 `ShutdownDeadline` 有界回收所有主控会话、缓存通道、终端池、端口映射、被控宿主服务与传输层。
    pub async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.pin_watchdog_cancel.cancel();
        let _ = self.update_manager.cancel_download();
        self.account_sync.shutdown().await;
        self.port_forward_runtime.shutdown_all().await;
        self.prefs.reset_sleep_state();
        let _ = self.terminal_port.kill_all_sessions();
        let _ = self.audio_endpoint.restore_original_default_mic();
        let cached_files: Vec<CachedFileTransport> = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in cached_files {
            entry.cancel.cancel();
            let _ = entry
                .transport
                .close("app exit", deadline.as_instant())
                .await;
        }
        let sessions = std::mem::take(
            &mut *self
                .viewer_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for session in sessions {
            let _ = session.disconnect_and_stop("app exit", deadline).await;
        }
        let _ = self.host_service.shutdown(deadline).await;
        if let Some(mdns) = &self.lan_discovery {
            let _ = mdns.stop_advertising().await;
        }
        let _ = self.endpoint.shutdown(deadline.as_instant()).await;
        let _ = self.virtual_display.restore_all();
        self.executor.shutdown(deadline).await
    }
}
