//! 无头被控端完整运行组合根（`HeadlessHostRuntime`）。
//!
//! @author kongweiguang

#[path = "headless_host_config.rs"]
mod config;

pub use config::{HeadlessHostConfig, detect_host_platform_capabilities, resolve_assist_auth_mode};
use config::{format_peer_ticket_summary, spawn_maintenance_tasks};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AudioEndpointPort, DefaultHostAuthVerifier, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, ShutdownDeadline,
    ports::{
        media::{DisplayInfo, VirtualDisplayPort},
        storage::{AppSettings, SecretVault, SettingsStore},
        system::{HostPowerControlPort, SleepInhibitPort},
        transport::{LanDiscovery, TransportEndpoint},
    },
};
use nndesk_domain::{PrivacyScreenMode, SessionId};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, NodeIdentityStore, SqliteDeviceRepository,
    SystemClipboardPort, SystemVirtualDisplayPort, TomlSettingsStore, UnattendedPasswordStore,
    create_host_power_control, create_permission_checker,
};
use nndesk_media::{
    CaptureFactory, InputInjectorFactory, has_audio_capture_endpoint, has_audio_playback_endpoint,
    probe_local_codecs, probe_virtual_mic_render_device,
};
use nndesk_transport::{
    EndpointConfig, IrohPeerTransport, IrohTransportEndpoint, LanDiscoveryConfig, MdnsLanDiscovery,
};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    session_pumps::{
        CapturerFactoryFn, InjectorFactoryFn, RunningHostSession, SessionPumpDeps,
        spawn_session_pumps,
    },
    shared_peer::{
        SharedPeerTransport, current_device_os, display_infos_to_descriptors, generate_pin_entropy,
        resolve_effective_device_name,
    },
    terminal_ipc::RemoteTerminalBackend,
};

const SESSION_RECLAIM_TIMEOUT: Duration = Duration::from_secs(3);

/// 加密 Vault 中持久化无人值守挑战响应密钥的命名键。
pub const UNATTENDED_CHALLENGE_SECRET_VAULT_KEY: &str = "nndesk/unattended/challenge-secret/v1";

/// 生产级无头被控端运行实例。
pub struct HeadlessHostRuntime {
    pub(crate) layout: DataDirLayout,
    pub(crate) device_repo: Arc<SqliteDeviceRepository>,
    pub(crate) settings_store: Arc<TomlSettingsStore>,
    pub(crate) vault: Arc<EncryptedSecretVault>,
    pub(crate) identity_store: NodeIdentityStore,
    pub(crate) password_store: UnattendedPasswordStore,
    pub(crate) virtual_display: Arc<dyn VirtualDisplayPort>,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub(super) sleep_inhibitor: Option<Arc<dyn SleepInhibitPort>>,
    system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) endpoint: Arc<IrohTransportEndpoint>,
    lan_discovery: Option<Arc<MdnsLanDiscovery>>,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pump_deps: SessionPumpDeps,
    pub(crate) initial_pin: String,
    pub(crate) unattended_secret_loaded: bool,
    pub(super) cancel: CancellationToken,
    accept_task: AsyncMutex<Option<JoinHandle<()>>>,
    pub(crate) active_sessions: Arc<AsyncMutex<HashMap<SessionId, RunningHostSession>>>,
    shutdown_completed: AtomicBool,
}

impl HeadlessHostRuntime {
    /// 完整初始化并启动无头被控端服务。
    pub async fn start(
        runtime: &tokio::runtime::Handle,
        config: HeadlessHostConfig,
    ) -> Result<Arc<Self>, AppError> {
        let device_repo = Arc::new(SqliteDeviceRepository::open(
            config.layout.devices_db_path(),
        )?);
        let settings_store = Arc::new(TomlSettingsStore::from_layout(&config.layout));
        let mut settings: AppSettings = settings_store.load().await?;
        settings.device_name = resolve_effective_device_name(&settings.device_name);

        let vault = match config.master_key_provider {
            Some(provider) => Arc::new(EncryptedSecretVault::new(
                config.layout.vault_path(),
                provider,
            )),
            None => Arc::new(EncryptedSecretVault::with_keyring_and_fallback(
                &config.layout,
            )),
        };
        let vault_port: Arc<dyn SecretVault> = vault.clone();
        let identity_store = NodeIdentityStore::new(Arc::clone(&vault_port));
        let password_store = UnattendedPasswordStore::new(Arc::clone(&vault_port));
        let seed = identity_store.load_or_create_seed().await?;

        let has_virtual_display = config.virtual_display.is_some() || cfg!(target_os = "windows");
        let virtual_display: Arc<dyn VirtualDisplayPort> =
            config.virtual_display.unwrap_or_else(|| {
                Arc::new(SystemVirtualDisplayPort::with_state_file(
                    nndesk_infrastructure::virtual_display_state_path(config.layout.root()),
                ))
            });
        let clipboard: Option<Arc<SystemClipboardPort>> = Some(
            config
                .clipboard
                .unwrap_or_else(|| Arc::new(SystemClipboardPort::system())),
        );
        let system_control: Arc<dyn HostPowerControlPort> = match config.power_control_override {
            Some(port) => port,
            None => match config.system_control {
                Some(adapter) => Arc::new(adapter),
                None => create_host_power_control(),
            },
        };

        let codec_report = probe_local_codecs();
        let displays_override = config.displays_override.clone();
        let displays: Vec<DisplayInfo> = match config.displays_override {
            Some(overridden) => overridden,
            None => CaptureFactory::enumerate_displays().unwrap_or_default(),
        };
        let display_descriptors = display_infos_to_descriptors(&displays);

        let ep_config = if config.loopback_only {
            EndpointConfig::loopback().with_secret_key(*seed)
        } else {
            EndpointConfig::default()
                .with_secret_key(*seed)
                .with_relay_policy(settings.relay_policy.clone())
                .with_mdns(false)
                .with_online_timeout(Duration::from_secs(4))
        };
        let endpoint = Arc::new(IrohTransportEndpoint::bind(ep_config).await?);

        let lan_discovery = if !config.loopback_only {
            match MdnsLanDiscovery::attach_to_transport(&endpoint, LanDiscoveryConfig::default())
                .await
            {
                Ok(mdns) => {
                    if settings.enable_lan_discovery {
                        let _ = mdns
                            .start_advertising(&settings.device_name, current_device_os())
                            .await;
                    }
                    Some(mdns)
                }
                Err(err) => {
                    warn!("无头被控端 mDNS 发现初始化失败，已降级继续运行：{err}");
                    None
                }
            }
        } else {
            None
        };

        let host_config = HostSessionConfig {
            host_name: settings.device_name.clone(),
            host_os: current_device_os(),
            capabilities: codec_report.host_capabilities(),
            displays: display_descriptors,
            default_profile: settings.default_profile.clone(),
        };
        let orchestrator = Arc::new(HostSessionOrchestrator::new(
            settings.access_policy.clone(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            Some(Arc::clone(&virtual_display)),
        )?);

        let unattended_secret_loaded = match vault
            .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
            .await
        {
            Ok(Some(raw_secret)) if !raw_secret.is_empty() => {
                orchestrator.set_unattended_secret(Some(raw_secret));
                true
            }
            Ok(_) => false,
            Err(err) => {
                warn!("加载加密 Vault 无人值守挑战密钥失败：{err}");
                false
            }
        };

        let effective_auth_mode = resolve_assist_auth_mode(
            config.assist_auth_mode,
            settings.access_policy.allow_unattended,
            unattended_secret_loaded,
        );
        orchestrator.set_assist_auth_mode(effective_auth_mode);

        let terminal_enabled = !matches!(
            config.terminal_backend,
            RemoteTerminalBackend::Disabled { .. }
        );
        let platform_capabilities = config.platform_capabilities_override.unwrap_or_else(|| {
            let mut caps = system_control.capabilities();
            caps.supports_virtual_display = caps.supports_virtual_display && has_virtual_display;
            caps.supports_system_audio =
                config.enable_audio_capture && has_audio_capture_endpoint();
            caps.supports_clipboard = clipboard.is_some();
            caps.supports_mic_passthrough =
                probe_virtual_mic_render_device().is_some() || has_audio_playback_endpoint();
            caps.supports_remote_terminal = terminal_enabled;
            if caps.missing_permissions.is_empty() {
                caps.missing_permissions = create_permission_checker()
                    .check_permissions()
                    .missing_permissions;
            }
            caps
        });
        orchestrator.set_platform_capabilities(platform_capabilities);

        let initial_pin = orchestrator
            .rotate_temporary_pin_with_policy(generate_pin_entropy()?, Utc::now())?
            .code()
            .to_owned();

        let file_transfer = Arc::new(FileTransferService::new());
        let capturer_factory: CapturerFactoryFn = config.capturer_factory.unwrap_or_else(|| {
            Arc::new(|display_id, pool| {
                CaptureFactory::create(Some(display_id), pool).map(|(_, cap)| cap)
            })
        });
        let injector_factory: InjectorFactoryFn = config
            .injector_factory
            .unwrap_or_else(|| Arc::new(InputInjectorFactory::create));

        let pump_deps = SessionPumpDeps {
            orchestrator: Arc::clone(&orchestrator),
            file_transfer,
            clipboard,
            system_control: Arc::clone(&system_control),
            audio_endpoint: config.audio_endpoint.clone(),
            terminal_backend: config.terminal_backend,
            default_profile: settings.default_profile.clone(),
            displays: displays.clone(),
            displays_override,
            download_dir: config.layout.root().join("downloads"),
            allow_file_transfer: config.allow_file_transfer,
            prefer_hardware_encoder: config.prefer_hardware_encoder,
            prefer_vram_zero_copy: config.prefer_vram_zero_copy,
            enable_audio_capture: config.enable_audio_capture,
            capturer_factory,
            injector_factory,
        };

        let host = Arc::new(Self {
            layout: config.layout,
            device_repo,
            settings_store,
            vault,
            identity_store,
            password_store,
            virtual_display,
            audio_endpoint: config.audio_endpoint,
            sleep_inhibitor: config.sleep_inhibitor,
            system_control,
            endpoint,
            lan_discovery,
            orchestrator,
            pump_deps,
            initial_pin,
            unattended_secret_loaded,
            cancel: CancellationToken::new(),
            accept_task: AsyncMutex::new(None),
            active_sessions: Arc::new(AsyncMutex::new(HashMap::new())),
            shutdown_completed: AtomicBool::new(false),
        });

        let host_for_loop = Arc::clone(&host);
        let accept_handle = runtime.spawn(async move {
            host_for_loop.run_accept_loop().await;
        });
        *host.accept_task.lock().await = Some(accept_handle);
        spawn_maintenance_tasks(runtime, &host, config.follow_input_desktop);

        let ticket_summary = format_peer_ticket_summary(&host.endpoint);
        info!(
            endpoint_id = %host.local_endpoint_id().short_label(),
            ticket_summary = %ticket_summary,
            assist_auth_mode = ?effective_auth_mode,
            displays = displays.len(),
            hw_encoder = codec_report.has_hardware_encoder(),
            root = %host.layout.root().display(),
            "NNDesk 无头被控端主机已就绪并开始监听入站连接"
        );
        Ok(host)
    }

    async fn run_accept_loop(self: Arc<Self>) {
        loop {
            let peer = tokio::select! {
                _ = self.cancel.cancelled() => break,
                accepted = self.endpoint.accept_peer() => match accepted {
                    Ok(peer) => Arc::new(peer),
                    Err(err) => {
                        if self.cancel.is_cancelled() || self.endpoint.is_closed() {
                            break;
                        }
                        warn!("无头被控端接受入站连接失败：{err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                }
            };

            let host = Arc::clone(&self);
            tokio::spawn(async move {
                host.handle_accepted_peer(peer).await;
            });
        }
    }

    async fn handle_accepted_peer(self: Arc<Self>, peer: Arc<IrohPeerTransport>) {
        self.reap_stale_sessions().await;
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(10));
        let shared = Box::new(SharedPeerTransport::new(Arc::clone(&peer)));
        let record = match self
            .orchestrator
            .handle_incoming_peer(shared, Utc::now(), deadline)
            .await
        {
            Ok(record) => record,
            Err(err) => {
                debug!("无头被控端入站握手或鉴权未通过：{err}");
                return;
            }
        };

        self.reap_stale_sessions().await;
        match spawn_session_pumps(&self.pump_deps, &self.cancel, record.clone(), peer).await {
            Ok(running) => {
                let sid = running.session_id();
                let session_cancel = running.cancel_token();
                let (previous, count) = {
                    let mut guard = self.active_sessions.lock().await;
                    let prev = guard.insert(sid, running);
                    (prev, guard.len())
                };
                self.sync_sleep_inhibition(count);
                if let Some(old) = previous {
                    old.shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                        .await;
                }
                let host_reap = Arc::clone(&self);
                tokio::spawn(async move {
                    session_cancel.cancelled().await;
                    host_reap.reclaim_session(sid).await;
                });
            }
            Err(err) => {
                warn!(session_id = %record.session_id, "启动无头被控端会话媒体管线失败：{err}");
                let _ = self
                    .orchestrator
                    .disconnect_session(
                        record.session_id,
                        "media pipeline start failed",
                        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
                    )
                    .await;
            }
        }
    }

    async fn reclaim_session(&self, session_id: SessionId) {
        let (removed, count) = {
            let mut guard = self.active_sessions.lock().await;
            let r = guard.remove(&session_id);
            (r, guard.len())
        };
        self.sync_sleep_inhibition(count);
        if let Some(session) = removed {
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
        }
    }

    async fn reap_stale_sessions(&self) {
        let live_ids: HashSet<SessionId> = self
            .orchestrator
            .active_sessions()
            .into_iter()
            .map(|rec| rec.session_id)
            .collect();
        let (stale, count): (Vec<RunningHostSession>, usize) = {
            let mut guard = self.active_sessions.lock().await;
            let stale_ids: Vec<SessionId> = guard
                .iter()
                .filter(|(sid, sess)| !live_ids.contains(sid) || sess.is_cancelled())
                .map(|(sid, _)| *sid)
                .collect();
            let drained = stale_ids
                .into_iter()
                .filter_map(|sid| guard.remove(&sid))
                .collect();
            (drained, guard.len())
        };
        self.sync_sleep_inhibition(count);
        for session in stale {
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
        }
    }

    pub async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.cancel.cancel();
        if let Some(handle) = self.accept_task.lock().await.take() {
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }

        let sessions: Vec<RunningHostSession> = {
            let mut guard = self.active_sessions.lock().await;
            guard.drain().map(|(_, sess)| sess).collect()
        };
        self.sync_sleep_inhibition(0);
        for session in sessions {
            session.shutdown(deadline).await;
        }

        let orch_res = self.orchestrator.shutdown_all(deadline).await;
        if let Some(mdns) = &self.lan_discovery {
            let _ = mdns.stop_advertising().await;
        }
        let ep_res = self.endpoint.shutdown(deadline.as_instant()).await;
        if let Some(ref audio_ep) = self.audio_endpoint {
            let _ = audio_ep.restore_original_default_mic();
        }
        let vdisp_res = self.virtual_display.restore_all();
        self.shutdown_completed.store(true, Ordering::SeqCst);

        orch_res.and(ep_res).and(vdisp_res)
    }
}

impl Drop for HeadlessHostRuntime {
    fn drop(&mut self) {
        if !self.shutdown_completed.load(Ordering::SeqCst) {
            if let Some(ref inh) = self.sleep_inhibitor {
                let _ = inh.set_inhibited(false, "host runtime dropped");
            }
            if let Some(ref audio_ep) = self.audio_endpoint {
                let _ = audio_ep.restore_original_default_mic();
            }
            let _ = self.virtual_display.restore_all();
            let _ = self.system_control.set_input_locked(false);
            let _ = self.system_control.set_privacy_mode(PrivacyScreenMode::Off);
            let _ = self.system_control.restore_display_settings();
        }
    }
}
