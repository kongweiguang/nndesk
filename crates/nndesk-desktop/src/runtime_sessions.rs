//! 主控端会话注册表、具象 `IrohPeerTransport` 捕获端点包装器与会话启动编排（`DesktopRuntime` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, ApplicationTaskExecutor, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        media::VirtualDisplayPort,
        storage::DeviceRepository,
        system::ClipboardPort,
        transport::{LanDiscovery, PeerAddress, PeerTransport, RelayPolicy, TransportEndpoint},
    },
};
use nndesk_domain::{DeviceId, EndpointIdentity, QuickLaunchApp, SessionId};
use nndesk_transport::{IrohPeerTransport, IrohTransportEndpoint, PeerConnectOptions};
use nndesk_ui::SessionLaunchRequest;
use tracing::warn;

use super::{
    CachedFileTransport, DesktopRuntime, VIEWER_CONNECT_TIMEOUT, WindowCommand,
    primary_local_display_spec, resolve_launch_auth_strategy,
};
use crate::{
    shared_peer::{
        SelfLoopbackPeerTransport, SharedPeerTransport, current_device_os, generate_pin_entropy,
    },
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};

/// 包装 `IrohTransportEndpoint`，在 `ViewerSessionOrchestrator` 建链时透明捕获具象 `Arc<IrohPeerTransport>`，
/// 使 `viewer_pumps` 可直接订阅 `StreamReset` 断链事件实现 0ms IDR 自愈（并支持本机协助码自回环连接）。
struct ViewerEndpointAdapter {
    endpoint: Arc<IrohTransportEndpoint>,
    captured_peer: Arc<Mutex<Option<Arc<IrohPeerTransport>>>>,
    force_relay: Arc<AtomicBool>,
    active_transport_forced_relay: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl TransportEndpoint for ViewerEndpointAdapter {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.endpoint.local_endpoint_id()
    }

    fn local_direct_addrs(&self) -> Vec<String> {
        self.endpoint.local_direct_addrs()
    }

    async fn apply_relay_policy(&self, policy: RelayPolicy) -> Result<(), AppError> {
        self.endpoint.apply_relay_policy(policy).await
    }

    /// 记录成功拨号实际使用的选项，避免以易变的当前路径推断策略。
    async fn connect(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        let force_relay = self.force_relay.load(Ordering::Acquire);
        if target.endpoint_id == self.endpoint.local_endpoint_id() && !force_relay {
            let (loopback_transport, peer) =
                SelfLoopbackPeerTransport::connect_to_local(&self.endpoint, target, deadline)
                    .await?;
            *self.captured_peer.lock().unwrap_or_else(|p| p.into_inner()) = Some(peer);
            self.active_transport_forced_relay
                .store(false, Ordering::Release);
            return Ok(Box::new(loopback_transport));
        }
        let peer = Arc::new(
            self.endpoint
                .connect_peer_with_options(target, PeerConnectOptions::new(force_relay), deadline)
                .await?,
        );
        *self.captured_peer.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&peer));
        self.active_transport_forced_relay
            .store(force_relay, Ordering::Release);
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

    /// 返回当前有效的 6 位临时访问 PIN；委派模式直接 0ms 读取系统服务缓存快照，单进程模式自动续签。
    pub fn temporary_pin(&self) -> String {
        if let Some(ref svc) = self.service_host {
            return svc.temporary_pin();
        }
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
        self.launch_viewer_session_with_options(req, None, false)
    }

    /// 启动一条主控端实时会话，绑定 `PortForwardRuntime` 断线重连热替换钩子与 `IrohPeerTransport` 捕获槽。
    pub fn launch_viewer_session_with_app(
        self: &Arc<Self>,
        req: SessionLaunchRequest,
        launch_app: Option<QuickLaunchApp>,
    ) -> Result<Arc<LiveViewerSession>, AppError> {
        self.launch_viewer_session_with_options(req, launch_app, false)
    }

    /// 启动一条主控端实时会话并按需在 `AuthResult { accepted: true }` 后记住无人值守密码。
    pub fn launch_viewer_session_with_options(
        self: &Arc<Self>,
        req: SessionLaunchRequest,
        launch_app: Option<QuickLaunchApp>,
        remember_password: bool,
    ) -> Result<Arc<LiveViewerSession>, AppError> {
        let mut ticket = self.directory.parse_connect_target(&req.target_input)?;
        if let Some(ref svc) = self.service_host
            && ticket.address.endpoint_id == svc.endpoint_id()
        {
            let svc_addr = svc.peer_address();
            crate::shared_peer::enrich_peer_address_with_hints(
                &mut ticket.address,
                Some(&svc_addr),
                &svc_addr.direct_addrs,
            );
        }
        if let Some(saved_dev) = self.cached_devices().into_iter().find(|d| {
            req.device_id.is_some_and(|id| d.id == id)
                || d.endpoint_id == ticket.address.endpoint_id
        }) {
            ticket.address.direct_addrs.extend(saved_dev.lan_addresses);
        }
        let cloud_hint = self
            .account_sync
            .peer_address_hint(ticket.address.endpoint_id.as_str());
        let mdns_lan_addrs = self
            .lan_discovery
            .as_ref()
            .and_then(|mdns| {
                mdns.discovered_peers_at(Instant::now())
                    .into_iter()
                    .find(|p| p.endpoint_id == ticket.address.endpoint_id)
            })
            .map(|p| p.addresses)
            .unwrap_or_default();
        crate::shared_peer::enrich_peer_address_with_hints(
            &mut ticket.address,
            cloud_hint.as_ref(),
            &mdns_lan_addrs,
        );
        let device_name = self.resolve_display_name(
            req.device_id,
            &ticket.address.endpoint_id,
            ticket.device_name,
        );
        let (auth_method, fallback_auth_method, credential_bytes) =
            resolve_launch_auth_strategy(req.credential.as_deref());
        let explicit_password_for_vault = if remember_password {
            req.credential.as_deref()
        } else {
            None
        };

        let settings = self.cached_settings();
        let ui_prefs = self.prefs.ui_preferences();
        let codec_report = self.codec_report();
        let device_hw_pref = self.prefs.resolve_session_prefer_hardware_codec(
            req.device_id,
            Some(&ticket.address.endpoint_id),
        );
        let prefer_hw_decoder = crate::session_device_prefs::effective_prefer_hardware_codec(
            ui_prefs.hardware_codec_enabled,
            nndesk_media::is_hardware_codec_allowed(),
            device_hw_pref,
        ) && codec_report.has_hardware_decoder();
        let initial_audio_volume = self
            .prefs
            .resolve_session_audio_volume(req.device_id, Some(&ticket.address.endpoint_id));
        let target_endpoint_id = ticket.address.endpoint_id.clone();
        let is_same_account_synced = self.is_same_account_synced_endpoint(&target_endpoint_id);
        let is_unsaved_or_lan = req.device_id.is_none()
            || self.cached_devices().iter().any(|d| {
                req.device_id.is_some_and(|id| d.id == id)
                    && d.discovery_source == nndesk_domain::DeviceDiscoverySource::LanMdns
            });
        let initial_profile = if is_unsaved_or_lan {
            self.prefs
                .resolve_session_desired_profile(Some(&target_endpoint_id))
                .or_else(|| {
                    req.device_id
                        .is_none()
                        .then(|| self.prefs.resolve_last_desired_profile())
                        .flatten()
                })
                .unwrap_or(req.profile)
        } else {
            req.profile
        };
        let connect_req = ViewerConnectRequest {
            target: ticket.address,
            device_id: req.device_id,
            access_mode: req.access_mode,
            profile: initial_profile,
            auth_method,
            credential: credential_bytes,
            capabilities: codec_report.viewer_capabilities(),
            client_name: settings.device_name,
            client_os: current_device_os(),
        };

        let captured_peer = Arc::new(Mutex::new(None));
        let force_relay_flag = Arc::new(AtomicBool::new(false));
        let active_transport_forced_relay = Arc::new(AtomicBool::new(false));
        let endpoint_port: Arc<dyn TransportEndpoint> = Arc::new(ViewerEndpointAdapter {
            endpoint: Arc::clone(&self.endpoint),
            captured_peer: Arc::clone(&captured_peer),
            force_relay: Arc::clone(&force_relay_flag),
            active_transport_forced_relay: active_transport_forced_relay.clone(),
        });
        let clip_port: Option<Arc<dyn ClipboardPort>> = Some(self.clipboard.clone());
        let session = LiveViewerSession::create_with_dial_policy(
            ViewerSessionInit {
                device_name,
                runtime: self.runtime_handle.clone(),
                endpoint: endpoint_port,
                request: connect_req,
                file_transfer: Arc::clone(&self.file_transfer),
                clipboard: clip_port,
                diagnostics_dir: self.layout.root().to_path_buf(),
                prefer_hardware_decoder: prefer_hw_decoder,
                enable_audio_playback: true,
            },
            force_relay_flag,
            active_transport_forced_relay,
        )?;
        session.set_audio_volume(initial_audio_volume);
        session.set_iroh_transport_slot(captured_peer);
        session.set_peer_credentials(Arc::clone(&self.peer_credentials));
        session.set_window_cmd_tx(self.window_cmd_tx.clone());
        session.configure_remember_password(
            explicit_password_for_vault.is_some(),
            explicit_password_for_vault,
        );
        session.set_system_clipboard(Some(Arc::clone(&self.clipboard)));
        session.set_preferred_display_id(req.preferred_display_id);
        session.set_fallback_auth_method(fallback_auth_method);
        session.set_same_account_synced(is_same_account_synced);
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
        let rt_for_name = Arc::clone(self);
        session.set_on_remote_host_name(Arc::new(move |ep, os, real_name| {
            rt_for_name.heal_peer_device_name(ep, os, real_name);
        }));
        let rt_for_profile = Arc::downgrade(self);
        let prefs_for_profile = Arc::clone(&self.prefs);
        let repo_for_profile = Arc::clone(&self.device_repo);
        let runtime_handle_for_profile = self.runtime_handle.clone();
        let endpoint_for_profile = target_endpoint_id;
        // 按会话合并并串行化画质配置写入，避免快速拖动滑块产生乱序覆写；
        // 使用单列原子 `update_device_default_profile`，未入库节点（未收藏 LanMdns / 快速协助）落盘至 `session_device_prefs.json`。
        let pending_profile: Arc<Mutex<Option<nndesk_domain::StreamProfile>>> =
            Arc::new(Mutex::new(None));
        let profile_writer_active = Arc::new(AtomicBool::new(false));
        session.set_on_desired_profile_changed(Arc::new(move |device_id, profile| {
            *pending_profile.lock().unwrap_or_else(|p| p.into_inner()) = Some(profile);
            if profile_writer_active.swap(true, Ordering::AcqRel) {
                return;
            }
            let pending = Arc::clone(&pending_profile);
            let active = Arc::clone(&profile_writer_active);
            let repo = Arc::clone(&repo_for_profile);
            let prefs = Arc::clone(&prefs_for_profile);
            let rt_weak = rt_for_profile.clone();
            let endpoint = endpoint_for_profile.clone();
            runtime_handle_for_profile.spawn(async move {
                loop {
                    let next_profile = pending.lock().unwrap_or_else(|p| p.into_inner()).take();
                    let Some(profile) = next_profile else {
                        active.store(false, Ordering::Release);
                        // 二次检查防止并发生产者刚好在置 false 前写入被遗漏。
                        if pending.lock().unwrap_or_else(|p| p.into_inner()).is_some()
                            && !active.swap(true, Ordering::AcqRel)
                        {
                            continue;
                        }
                        break;
                    };
                    match repo
                        .update_device_default_profile(&endpoint, &profile)
                        .await
                    {
                        Ok(true) => {
                            if let Some(rt) = rt_weak.upgrade() {
                                rt.bump_devices_data_version();
                                let _ = rt.refresh_devices_cache_from_source().await;
                            }
                        }
                        Ok(false) => {
                            let prefs_for_write = Arc::clone(&prefs);
                            let ep_for_write = endpoint.clone();
                            let profile_for_fallback = profile.clone();
                            let write_last = device_id.is_none();
                            let _ = tokio::task::spawn_blocking(move || {
                                if let Err(err) = prefs_for_write.save_session_desired_profile(
                                    Some(&ep_for_write),
                                    profile_for_fallback.clone(),
                                ) {
                                    warn!("保存未入库节点期望画质配置失败：{err}");
                                }
                                if write_last
                                    && let Err(err) = prefs_for_write
                                        .save_last_desired_profile(profile_for_fallback)
                                {
                                    warn!("保存临时会话全局期望画质配置失败：{err}");
                                }
                            })
                            .await;
                        }
                        Err(err) => {
                            warn!("原子更新设备默认画质配置失败：{err}");
                        }
                    }
                }
            });
        }));
        let relay_endpoint = Arc::clone(&self.endpoint);
        session.set_home_relay_provider(Arc::new(move || {
            relay_endpoint.relay_connection_snapshot().home_relay_url
        }));
        session.set_peer_address_refresher(self.build_peer_address_refresher());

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

    /// 按统一绝对 `ShutdownDeadline` 有界回收所有主控会话、缓存通道、终端池、端口映射、被控宿主服务与传输层。
    /// 退出前先有界排空待写设置队列，确保末尾设置同步仍可借助 `service_host` 完成下发。
    pub async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let drain_budget = deadline.remaining().min(Duration::from_secs(3));
        if tokio::time::timeout(drain_budget, self.wait_for_settings_saves_idle())
            .await
            .is_err()
        {
            warn!("停机时排空设置保存队列超时，可能存在未落盘设置");
        }
        self.pin_watchdog_cancel.cancel();
        if let Some(ref svc) = self.service_host {
            svc.shutdown();
        }
        self.update_manager.shutdown();
        self.account_sync.shutdown().await;
        self.port_forward_runtime.shutdown_all().await;
        self.prefs.reset_sleep_state();
        let _ = self.terminal_port.kill_all_sessions();
        let _ = self.audio_endpoint.restore_original_default_mic();
        let standalone: Vec<_> = self
            .standalone_sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        for session in &standalone {
            session.cancel();
        }
        for session in standalone {
            session.shutdown(deadline.as_instant()).await;
        }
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
