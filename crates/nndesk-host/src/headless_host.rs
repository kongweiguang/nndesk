//! 无头被控端完整运行组合根（`HeadlessHostRuntime`）：
//! 完整装配 `IrohTransportEndpoint`、`HostSessionOrchestrator`、`HostMediaRunner`、
//! `SqliteDeviceRepository`、`TomlSettingsStore`、`EncryptedSecretVault`、`NodeIdentityStore`、
//! `UnattendedPasswordStore`、`SystemClipboardPort` 与 `SystemVirtualDisplayPort`，
//! 启动时自动从加密 Vault 恢复无人值守挑战密钥、配置 `AssistAuthMode` 与真实平台能力矩阵，
//! 并在停止或异常退出时严格按 `ShutdownDeadline` 回收并强制调用 `virtual_display.restore_all()`。
//!
//! @author kongweiguang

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
    AppError, AssistAuthMode, DefaultHostAuthVerifier, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, ShutdownDeadline,
    ports::{
        media::{DisplayInfo, VirtualDisplayPort},
        storage::{AppSettings, SecretVault, SettingsStore},
        system::HostPowerControlPort,
        transport::{LanDiscovery, TransportEndpoint},
    },
};
use nndesk_domain::{EndpointIdentity, PrivacyScreenMode, SessionId};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, MasterKeyProvider, NodeIdentityStore,
    SqliteDeviceRepository, SystemClipboardPort, SystemControlAdapter, SystemVirtualDisplayPort,
    TomlSettingsStore, UnattendedPasswordStore, create_host_power_control,
    create_permission_checker,
};
use nndesk_media::{
    CaptureFactory, InputInjectorFactory, has_audio_capture_endpoint, probe_local_codecs,
    probe_virtual_mic_render_device,
};
use nndesk_protocol::HostPlatformCapabilities;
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
    },
};

const SESSION_RECLAIM_TIMEOUT: Duration = Duration::from_secs(3);

/// 加密 Vault 中持久化无人值守挑战响应密钥的命名键（与桌面端共用同一 Vault 契约，重启自动恢复）。
pub const UNATTENDED_CHALLENGE_SECRET_VAULT_KEY: &str = "nndesk/unattended/challenge-secret/v1";

/// 按当前操作系统与启用模块构建真实宿主机平台能力声明，杜绝向主控端虚报不支持的系统控制能力。
pub fn detect_host_platform_capabilities(
    supports_virtual_display: bool,
    supports_system_audio: bool,
    supports_clipboard: bool,
) -> HostPlatformCapabilities {
    #[cfg(target_os = "windows")]
    {
        HostPlatformCapabilities {
            supports_privacy_screen: true,
            supports_lock_input: true,
            supports_host_mute: true,
            supports_virtual_display,
            supports_ctrl_alt_del: true,
            supports_system_audio,
            supports_clipboard,
            supports_mic_passthrough: probe_virtual_mic_render_device().is_some(),
            supports_display_mode_switch: true,
            supports_display_scale_switch: true,
            supports_quick_launch: true,
            missing_permissions: Vec::new(),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = supports_virtual_display;
        HostPlatformCapabilities {
            supports_privacy_screen: false,
            supports_lock_input: false,
            supports_host_mute: true,
            supports_virtual_display: false,
            supports_ctrl_alt_del: false,
            supports_system_audio,
            supports_clipboard,
            supports_mic_passthrough: probe_virtual_mic_render_device().is_some(),
            ..HostPlatformCapabilities::default()
        }
    }
    #[cfg(target_os = "linux")]
    {
        let _ = supports_virtual_display;
        HostPlatformCapabilities {
            supports_privacy_screen: false,
            supports_lock_input: false,
            supports_host_mute: true,
            supports_virtual_display: false,
            supports_ctrl_alt_del: false,
            supports_system_audio,
            supports_clipboard,
            supports_mic_passthrough: probe_virtual_mic_render_device().is_some(),
            ..HostPlatformCapabilities::default()
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (supports_virtual_display, supports_system_audio);
        HostPlatformCapabilities {
            supports_clipboard,
            ..HostPlatformCapabilities::default()
        }
    }
}

/// 根据显式覆盖、访问策略与 Vault 无人值守密钥加载结果推导生效的 `AssistAuthMode`。
pub fn resolve_assist_auth_mode(
    explicit: Option<AssistAuthMode>,
    allow_unattended: bool,
    has_unattended_secret: bool,
) -> AssistAuthMode {
    if let Some(mode) = explicit {
        return mode;
    }
    if allow_unattended && has_unattended_secret {
        AssistAuthMode::Both
    } else {
        AssistAuthMode::TempPinOnly
    }
}

/// 无头被控端运行装配选项，允许测试注入隔离主密钥、模拟虚拟屏与无副作用采集/输入后端。
#[derive(Clone)]
pub struct HeadlessHostConfig {
    pub layout: DataDirLayout,
    pub loopback_only: bool,
    pub prefer_hardware_encoder: bool,
    pub prefer_vram_zero_copy: bool,
    pub enable_audio_capture: bool,
    pub allow_file_transfer: bool,
    pub assist_auth_mode: Option<AssistAuthMode>,
    pub platform_capabilities_override: Option<HostPlatformCapabilities>,
    pub displays_override: Option<Vec<DisplayInfo>>,
    pub master_key_provider: Option<Arc<dyn MasterKeyProvider>>,
    pub virtual_display: Option<Arc<dyn VirtualDisplayPort>>,
    pub clipboard: Option<Arc<SystemClipboardPort>>,
    pub system_control: Option<SystemControlAdapter>,
    pub power_control_override: Option<Arc<dyn HostPowerControlPort>>,
    pub capturer_factory: Option<CapturerFactoryFn>,
    pub injector_factory: Option<InjectorFactoryFn>,
}

impl HeadlessHostConfig {
    /// 构造标准生产环境无头被控端装配选项（Windows 默认优先启用 VRAM 零拷贝编码管线）。
    pub fn production(layout: DataDirLayout, loopback_only: bool) -> Self {
        Self {
            layout,
            loopback_only,
            prefer_hardware_encoder: true,
            prefer_vram_zero_copy: cfg!(windows),
            enable_audio_capture: true,
            allow_file_transfer: true,
            assist_auth_mode: None,
            platform_capabilities_override: None,
            displays_override: None,
            master_key_provider: None,
            virtual_display: None,
            clipboard: None,
            system_control: None,
            power_control_override: None,
            capturer_factory: None,
            injector_factory: None,
        }
    }
}

/// 生产级无头被控端运行实例，支持并发多会话入站管理、无人值守 Vault 恢复、热轮换 PIN 与有界停机全量恢复物理屏。
pub struct HeadlessHostRuntime {
    layout: DataDirLayout,
    device_repo: Arc<SqliteDeviceRepository>,
    settings_store: Arc<TomlSettingsStore>,
    vault: Arc<EncryptedSecretVault>,
    identity_store: NodeIdentityStore,
    password_store: UnattendedPasswordStore,
    virtual_display: Arc<dyn VirtualDisplayPort>,
    system_control: Arc<dyn HostPowerControlPort>,
    endpoint: Arc<IrohTransportEndpoint>,
    lan_discovery: Option<Arc<MdnsLanDiscovery>>,
    orchestrator: Arc<HostSessionOrchestrator>,
    pump_deps: SessionPumpDeps,
    initial_pin: String,
    unattended_secret_loaded: bool,
    cancel: CancellationToken,
    accept_task: AsyncMutex<Option<JoinHandle<()>>>,
    active_sessions: Arc<AsyncMutex<HashMap<SessionId, RunningHostSession>>>,
    shutdown_completed: AtomicBool,
}

impl HeadlessHostRuntime {
    /// 完整初始化并启动无头被控端服务（持久化设备簿、加密身份与无人值守密钥、Iroh 传输端点、mDNS、编排器与入站监听）。
    pub async fn start(
        runtime: &tokio::runtime::Handle,
        config: HeadlessHostConfig,
    ) -> Result<Arc<Self>, AppError> {
        let device_repo = Arc::new(SqliteDeviceRepository::open(
            config.layout.devices_db_path(),
        )?);
        let settings_store = Arc::new(TomlSettingsStore::from_layout(&config.layout));
        let settings: AppSettings = settings_store.load().await?;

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

        // 从加密 Vault 恢复无人值守挑战响应密钥并注入编排器（与桌面端共用同一命名键）。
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
                warn!("加载加密 Vault 无人值守挑战密钥失败，将继续以当前策略运行：{err}");
                false
            }
        };

        let effective_auth_mode = resolve_assist_auth_mode(
            config.assist_auth_mode,
            settings.access_policy.allow_unattended,
            unattended_secret_loaded,
        );
        orchestrator.set_assist_auth_mode(effective_auth_mode);

        let platform_capabilities = config.platform_capabilities_override.unwrap_or_else(|| {
            let mut caps = system_control.capabilities();
            caps.supports_virtual_display = caps.supports_virtual_display && has_virtual_display;
            caps.supports_system_audio =
                config.enable_audio_capture && has_audio_capture_endpoint();
            caps.supports_clipboard = clipboard.is_some();
            caps.supports_mic_passthrough = probe_virtual_mic_render_device().is_some();
            if caps.missing_permissions.is_empty() {
                caps.missing_permissions = create_permission_checker()
                    .check_permissions()
                    .missing_permissions;
            }
            caps
        });
        orchestrator.set_platform_capabilities(platform_capabilities.clone());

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

        // 后台定时巡检临时 PIN 有效期与单次消耗状态，到期前自动按 `PinRotationPolicy` 续签，避免 30 分钟后永久不可连。
        let pin_orch = Arc::clone(&host.orchestrator);
        let pin_cancel = host.cancel.clone();
        runtime.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = pin_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        if let Ok(entropy) = generate_pin_entropy() {
                            let _ = pin_orch.ensure_fresh_temporary_pin(entropy, Utc::now());
                        }
                    }
                }
            }
        });

        let ticket_summary = format_peer_ticket_summary(&host.endpoint);
        info!(
            endpoint_id = %host.local_endpoint_id().short_label(),
            ticket_summary = %ticket_summary,
            assist_auth_mode = ?effective_auth_mode,
            unattended_secret_loaded = host.unattended_secret_loaded,
            displays = displays.len(),
            hw_encoder = codec_report.has_hardware_encoder(),
            vram_zero_copy = config.prefer_vram_zero_copy,
            supports_privacy_screen = platform_capabilities.supports_privacy_screen,
            supports_lock_input = platform_capabilities.supports_lock_input,
            supports_virtual_display = platform_capabilities.supports_virtual_display,
            root = %host.layout.root().display(),
            "NNDesk 无头被控端主机已就绪并开始监听入站连接"
        );
        Ok(host)
    }

    /// 返回本机持久化 Ed25519 对应的 `EndpointIdentity`。
    pub fn local_endpoint_id(&self) -> EndpointIdentity {
        self.endpoint.local_endpoint_id()
    }

    /// 返回当前数据根目录布局。
    pub fn layout(&self) -> &DataDirLayout {
        &self.layout
    }

    /// 返回启动时签发的临时协助 PIN。
    pub fn initial_pin(&self) -> &str {
        &self.initial_pin
    }

    /// 返回启动时是否成功从加密 Vault 加载了无人值守挑战密钥。
    pub fn unattended_secret_loaded(&self) -> bool {
        self.unattended_secret_loaded
    }

    /// 返回当前编排器生效的远程协助鉴权模式。
    pub fn assist_auth_mode(&self) -> AssistAuthMode {
        self.orchestrator.assist_auth_mode()
    }

    /// 返回当前编排器对外宣告的宿主机平台能力矩阵。
    pub fn platform_capabilities(&self) -> HostPlatformCapabilities {
        self.orchestrator.platform_capabilities()
    }

    /// 返回底层 Iroh 传输端点句柄（供测试解析直连地址与观测状态）。
    pub fn endpoint(&self) -> &Arc<IrohTransportEndpoint> {
        &self.endpoint
    }

    /// 返回设备簿 SQLite 仓储句柄。
    pub fn device_repo(&self) -> &Arc<SqliteDeviceRepository> {
        &self.device_repo
    }

    /// 返回设置存储句柄。
    pub fn settings_store(&self) -> &Arc<TomlSettingsStore> {
        &self.settings_store
    }

    /// 返回加密保险库句柄。
    pub fn vault(&self) -> &Arc<EncryptedSecretVault> {
        &self.vault
    }

    /// 返回节点身份管理器引用。
    pub fn identity_store(&self) -> &NodeIdentityStore {
        &self.identity_store
    }

    /// 返回无人值守密码管理器引用。
    pub fn password_store(&self) -> &UnattendedPasswordStore {
        &self.password_store
    }

    /// 返回虚拟显示器端口句柄。
    pub fn virtual_display(&self) -> &Arc<dyn VirtualDisplayPort> {
        &self.virtual_display
    }

    /// 返回被控端会话编排器句柄。
    pub fn orchestrator(&self) -> &Arc<HostSessionOrchestrator> {
        &self.orchestrator
    }

    /// 返回当前正在推流的活跃入站会话数。
    pub async fn active_session_count(&self) -> usize {
        self.active_sessions.lock().await.len()
    }

    /// 持续监听入站 `nndesk/1` 连接，并在独立任务内完成握手与四平面推流。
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

    /// 处理单条入站连接的鉴权握手，成功后拉起四平面任务泵并在退出时自动回收。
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
                let previous = {
                    let mut guard = self.active_sessions.lock().await;
                    guard.insert(sid, running)
                };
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

    /// 摘除并有界回收单个已退出入站会话的媒体与后台任务资源。
    async fn reclaim_session(&self, session_id: SessionId) {
        let removed = {
            let mut guard = self.active_sessions.lock().await;
            guard.remove(&session_id)
        };
        if let Some(session) = removed {
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
        }
    }

    /// 清理已不在编排器活跃表或已取消的会话条目。
    async fn reap_stale_sessions(&self) {
        let live_ids: HashSet<SessionId> = self
            .orchestrator
            .active_sessions()
            .into_iter()
            .map(|rec| rec.session_id)
            .collect();
        let stale: Vec<RunningHostSession> = {
            let mut guard = self.active_sessions.lock().await;
            let stale_ids: Vec<SessionId> = guard
                .iter()
                .filter(|(sid, sess)| !live_ids.contains(sid) || sess.is_cancelled())
                .map(|(sid, _)| *sid)
                .collect();
            stale_ids
                .into_iter()
                .filter_map(|sid| guard.remove(&sid))
                .collect()
        };
        for session in stale {
            session
                .shutdown(ShutdownDeadline::from_timeout(SESSION_RECLAIM_TIMEOUT))
                .await;
        }
    }

    /// 按统一绝对截止时间关闭所有会话、mDNS、Iroh 端点，并无条件强制执行 `virtual_display.restore_all()`。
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
        for session in sessions {
            session.shutdown(deadline).await;
        }

        let orch_res = self.orchestrator.shutdown_all(deadline).await;
        if let Some(mdns) = &self.lan_discovery {
            let _ = mdns.stop_advertising().await;
        }
        let ep_res = self.endpoint.shutdown(deadline.as_instant()).await;

        // 兜底强制还原所有虚拟显示器拓扑（单会话触碰过的隐私屏/键鼠锁/音频/显示设置已在上方 `session.shutdown` 中按脏位精准恢复）。
        let vdisp_res = self.virtual_display.restore_all();
        self.shutdown_completed.store(true, Ordering::SeqCst);

        orch_res.and(ep_res).and(vdisp_res)
    }
}

impl Drop for HeadlessHostRuntime {
    /// 异常提前释放或 panic 展开时兜底执行 `virtual_display.restore_all()` 与解除系统键鼠锁/隐私屏/显示设置，防止物理屏留黑或输入锁死。
    fn drop(&mut self) {
        if !self.shutdown_completed.load(Ordering::SeqCst) {
            let _ = self.virtual_display.restore_all();
            let _ = self.system_control.set_input_locked(false);
            let _ = self.system_control.set_privacy_mode(PrivacyScreenMode::Off);
            let _ = self.system_control.restore_display_settings();
        }
    }
}

/// 生成供启动日志输出的脱敏连接票据摘要（含节点短标识、中继节点与直连地址数量，绝不泄露凭据）。
fn format_peer_ticket_summary(endpoint: &IrohTransportEndpoint) -> String {
    match endpoint.local_peer_address() {
        Ok(addr) => {
            let relay = addr.relay_url.as_deref().unwrap_or("none");
            format!(
                "node={} relay={} direct_addrs={}",
                addr.endpoint_id.short_label(),
                relay,
                addr.direct_addrs.len()
            )
        }
        Err(err) => format!(
            "node={} addr_unavailable=({err})",
            endpoint.local_endpoint_id().short_label()
        ),
    }
}
