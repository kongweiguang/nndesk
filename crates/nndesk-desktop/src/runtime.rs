//! NNDesk 桌面端唯一组合根（`DesktopRuntime`）：
//! 统一装配存储、加密身份、账号云同步、Iroh 传输、mDNS 局域网发现、硬件编解码探针、
//! 被控端宿主服务、主控端单连接多屏会话管理器、文件传输追踪器、端口映射与持久化 PTY 池。
//!
//! @author kongweiguang

#[path = "runtime_lightweight.rs"]
mod lightweight;
#[path = "runtime_sessions.rs"]
mod sessions;
#[path = "runtime_types.rs"]
mod types;

pub use types::{
    WindowCommand, map_ui_assist_auth_mode, primary_local_display_spec,
    resolve_launch_auth_strategy, select_auth_method_for_challenge,
};

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use crossbeam_channel::{Receiver, Sender, unbounded};
use nndesk_application::{
    AppError, AssistAuthMode as AppAssistAuthMode, DefaultHostAuthVerifier, DeviceDirectoryService,
    FileTransferService, HostSessionConfig, HostSessionOrchestrator, InstalledAppDescriptor,
    PortForwardService, TokioTaskExecutor,
    ports::{
        audio::AudioEndpointPort,
        media::{DisplayInfo, VirtualDisplayPort},
        storage::{AppSettings, DeviceRepository, SecretVault, SettingsStore, ThemePreference},
        system::{ClipboardPort, HostPowerControlPort, PlatformPermissionPort, WakeOnLanPort},
        terminal::PersistentTerminalPort,
        transport::{LanDiscovery, PeerTransport},
    },
};
use nndesk_domain::{Device, DeviceId, EndpointIdentity, PortMappingRule};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, LocalSealedKeyFileProvider, NodeIdentityStore,
    SqliteDeviceRepository, SystemClipboardPort, SystemVirtualDisplayPort, TomlSettingsStore,
    UdpWakeOnLanPort, UnattendedPasswordStore, create_audio_endpoint_port,
    create_host_power_control, create_permission_checker, create_persistent_terminal_port,
    create_sleep_inhibitor, virtual_display_state_path,
};
use nndesk_media::{
    CaptureFactory, CodecProbeReport, has_audio_capture_endpoint, has_audio_playback_endpoint,
    probe_local_codecs, probe_virtual_mic_render_device,
};
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, LanDiscoveryConfig, MdnsLanDiscovery,
};
use nndesk_ui::UiAppBridge;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    account_sync::{AccountSyncInit, AccountSyncManager},
    desktop_prefs::DesktopPrefsManager,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    port_forward_runtime::PortForwardRuntime,
    shared_peer::{current_device_os, display_infos_to_descriptors, generate_pin_entropy},
    transfer_manager::TransferManager,
    ui_bridge::DesktopUiBridge,
    update_manager::UpdateManager,
    viewer_session::LiveViewerSession,
};

const STARTUP_RELAY_WARMUP: Duration = Duration::from_secs(4);
pub(crate) const VIEWER_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const PIN_WATCHDOG_INTERVAL: Duration = Duration::from_secs(10);

/// 加密 Vault 中持久化无人值守挑战响应密钥的命名键。
pub const UNATTENDED_CHALLENGE_SECRET_VAULT_KEY: &str = "nndesk/unattended/challenge-secret/v1";

/// 未打开远程桌面窗口时按设备缓存的免视频轻量 Plane 0+3 连接句柄。
pub(crate) struct CachedFileTransport {
    pub(crate) generation: u64,
    pub(crate) device_id: DeviceId,
    pub(crate) transport: Arc<dyn PeerTransport>,
    pub(crate) cancel: CancellationToken,
    pub(crate) installed_apps_cache: Arc<Mutex<Vec<InstalledAppDescriptor>>>,
    pub(crate) installed_apps_waiters:
        Arc<Mutex<Vec<tokio::sync::oneshot::Sender<Vec<InstalledAppDescriptor>>>>>,
}

/// 桌面端唯一组合根：持有全部六层真实适配实例、共享执行器与活跃主控会话注册表。
pub struct DesktopRuntime {
    pub layout: DataDirLayout,
    pub runtime_handle: tokio::runtime::Handle,
    pub executor: Arc<TokioTaskExecutor>,
    pub codec_report: CodecProbeReport,
    pub displays: Vec<DisplayInfo>,
    pub device_repo: Arc<SqliteDeviceRepository>,
    pub settings_store: Arc<TomlSettingsStore>,
    pub vault: Arc<EncryptedSecretVault>,
    pub identity_store: NodeIdentityStore,
    pub password_store: UnattendedPasswordStore,
    pub prefs: Arc<DesktopPrefsManager>,
    pub permission_checker: Arc<dyn PlatformPermissionPort>,
    pub power_control: Arc<dyn HostPowerControlPort>,
    pub clipboard: Arc<SystemClipboardPort>,
    pub wol: Arc<UdpWakeOnLanPort>,
    pub virtual_display: Arc<SystemVirtualDisplayPort>,
    pub audio_endpoint: Arc<dyn AudioEndpointPort>,
    pub terminal_port: Arc<dyn PersistentTerminalPort>,
    pub endpoint: Arc<IrohTransportEndpoint>,
    pub lan_discovery: Option<Arc<MdnsLanDiscovery>>,
    pub directory: Arc<DeviceDirectoryService>,
    pub file_transfer: Arc<FileTransferService>,
    pub transfer_manager: Arc<TransferManager>,
    pub port_forward: Arc<PortForwardService>,
    pub port_forward_runtime: Arc<PortForwardRuntime>,
    pub host_orchestrator: Arc<HostSessionOrchestrator>,
    pub host_service: Arc<HostRuntimeService>,
    pub account_sync: Arc<AccountSyncManager>,
    pub update_manager: Arc<UpdateManager>,
    allow_file_transfer: Arc<AtomicBool>,
    pub(crate) current_pin: Arc<Mutex<String>>,
    pub(crate) pin_watchdog_cancel: CancellationToken,
    cached_settings: Arc<Mutex<AppSettings>>,
    pub(crate) cached_devices: RwLock<Vec<Device>>,
    pub(crate) devices_refreshed_at: Mutex<Instant>,
    pub(crate) port_forward_owners: Mutex<HashMap<Uuid, DeviceId>>,
    pub(crate) viewer_sessions: Mutex<Vec<Arc<LiveViewerSession>>>,
    pub(crate) file_transports: Mutex<HashMap<EndpointIdentity, CachedFileTransport>>,
    pub(crate) file_transport_generation: AtomicU64,
    pub(crate) window_cmd_tx: Sender<WindowCommand>,
    window_cmd_rx: Mutex<Option<Receiver<WindowCommand>>>,
}

impl DesktopRuntime {
    /// 启动完整桌面组合根：加载身份、设置、音频端点崩溃自愈、虚拟屏自愈、编解码探针、Iroh、mDNS 与被控服务。
    pub async fn start(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
    ) -> Result<Arc<Self>, AppError> {
        let executor = Arc::new(TokioTaskExecutor::new(runtime_handle.clone()));
        let device_repo = Arc::new(SqliteDeviceRepository::open(layout.devices_db_path())?);
        let settings_store = Arc::new(TomlSettingsStore::from_layout(&layout));
        let settings = settings_store.load().await?;
        let vault = if loopback_only {
            let local_provider = Arc::new(LocalSealedKeyFileProvider::new(
                layout.local_vault_key_path(),
            ));
            Arc::new(EncryptedSecretVault::new(
                layout.vault_path(),
                local_provider,
            ))
        } else {
            Arc::new(EncryptedSecretVault::with_keyring_and_fallback(&layout))
        };
        let vault_port: Arc<dyn SecretVault> = vault.clone();
        let identity_store = NodeIdentityStore::new(Arc::clone(&vault_port));
        let password_store = UnattendedPasswordStore::new(Arc::clone(&vault_port));
        let seed = identity_store.load_or_create_seed().await?;
        let prefs = Arc::new(DesktopPrefsManager::load_with_isolation(
            layout.root(),
            loopback_only,
        ));
        let ui_prefs = prefs.ui_preferences();

        let permission_checker = create_permission_checker();
        let power_control = create_host_power_control();
        let clipboard = Arc::new(SystemClipboardPort::system());
        let wol = Arc::new(UdpWakeOnLanPort::new());
        let virtual_display = Arc::new(SystemVirtualDisplayPort::with_state_file(
            virtual_display_state_path(layout.root()),
        ));
        if let Err(err) = virtual_display.restore_all() {
            warn!("启动自检还原历史虚拟显示器状态失败：{err}");
        }
        let audio_endpoint = create_audio_endpoint_port(layout.root());
        if !loopback_only && let Err(err) = audio_endpoint.recover_stale_endpoint_on_startup() {
            warn!("启动自检还原历史默认麦克风端点失败：{err}");
        }
        let terminal_port = create_persistent_terminal_port();

        let (codec_report, displays) = tokio::task::spawn_blocking(|| {
            let report = probe_local_codecs();
            let displays = CaptureFactory::enumerate_displays().unwrap_or_default();
            (report, displays)
        })
        .await
        .map_err(|err| AppError::Internal(format!("后台探测本机媒体能力失败：{err}")))?;
        let display_descriptors = display_infos_to_descriptors(&displays);
        info!(
            hw_encoder = codec_report.has_hardware_encoder(),
            hw_decoder = codec_report.has_hardware_decoder(),
            displays = displays.len(),
            "本机编解码器与显示器能力探测完成"
        );

        let ep_config = if loopback_only {
            EndpointConfig::loopback().with_secret_key(*seed)
        } else {
            EndpointConfig::default()
                .with_secret_key(*seed)
                .with_relay_policy(settings.relay_policy.clone())
                .with_mdns(false)
                .with_online_timeout(STARTUP_RELAY_WARMUP)
        };
        let endpoint = Arc::new(IrohTransportEndpoint::bind(ep_config).await?);

        let lan_discovery = if !loopback_only {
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
                    warn!("局域网 mDNS 发现初始化失败，已降级继续运行：{err}");
                    None
                }
            }
        } else {
            None
        };

        let lan_port: Option<Arc<dyn LanDiscovery>> = lan_discovery
            .as_ref()
            .map(|mdns| Arc::clone(mdns) as Arc<dyn LanDiscovery>);
        let repo_port: Arc<dyn DeviceRepository> = device_repo.clone();
        let wol_port: Option<Arc<dyn WakeOnLanPort>> = Some(wol.clone());
        let directory = Arc::new(DeviceDirectoryService::new(repo_port, lan_port, wol_port));
        let initial_devices = directory.list_merged_devices().await.unwrap_or_default();

        let (window_cmd_tx, window_cmd_rx) = unbounded();
        let file_transfer = Arc::new(FileTransferService::new());
        let transfer_manager = TransferManager::new(Arc::clone(&file_transfer));
        {
            let tx_transfer = window_cmd_tx.clone();
            let last_notified = Mutex::new(Instant::now() - Duration::from_millis(200));
            transfer_manager.set_on_progress_change(Arc::new(move || {
                let mut guard = last_notified.lock().unwrap_or_else(|p| p.into_inner());
                if guard.elapsed() >= Duration::from_millis(80) {
                    *guard = Instant::now();
                    let _ = tx_transfer.send(WindowCommand::RefreshTransferSnapshots);
                }
            }));
        }

        let port_forward = Arc::new(PortForwardService::new());
        let mut pf_owners = HashMap::new();
        for persisted in prefs.persisted_port_forward_rules() {
            if let Some(dev_id) = persisted.device_id {
                pf_owners.insert(persisted.rule.id, dev_id);
            }
            let restored = PortMappingRule {
                enabled: false,
                ..persisted.rule
            };
            if let Err(err) = port_forward.upsert_rule(restored) {
                warn!("恢复持久化端口映射规则失败，已跳过：{err}");
            }
        }
        let port_forward_runtime = Arc::new(PortForwardRuntime::new());

        let host_config = HostSessionConfig {
            host_name: settings.device_name.clone(),
            host_os: current_device_os(),
            capabilities: codec_report.host_capabilities(),
            displays: display_descriptors,
            default_profile: settings.default_profile.clone(),
        };
        let vdisp_port: Arc<dyn VirtualDisplayPort> = virtual_display.clone();
        let host_orchestrator = Arc::new(HostSessionOrchestrator::new(
            settings.access_policy.clone(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            Some(vdisp_port),
        )?);
        let mut platform_caps = power_control.capabilities();
        platform_caps.supports_system_audio = has_audio_capture_endpoint();
        // 支持虚拟声卡直通与无虚拟声卡时的物理扬声器语音对讲兜底回传。
        platform_caps.supports_mic_passthrough =
            probe_virtual_mic_render_device().is_some() || has_audio_playback_endpoint();
        platform_caps.supports_clipboard = true;
        platform_caps.supports_remote_terminal = true;
        if platform_caps.missing_permissions.is_empty() {
            platform_caps.missing_permissions =
                permission_checker.check_permissions().missing_permissions;
        }
        host_orchestrator.set_platform_capabilities(platform_caps);

        let mut has_unattended_secret = false;
        if let Ok(Some(raw_secret)) = vault
            .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
            .await
        {
            let secret = zeroize::Zeroizing::new(raw_secret);
            if !secret.is_empty() {
                host_orchestrator.set_unattended_secret(Some(secret.to_vec()));
                has_unattended_secret = true;
            }
        }
        let effective_auth_mode = if prefs.has_explicit_ui_preferences() {
            map_ui_assist_auth_mode(ui_prefs.assist_auth_mode)
        } else if settings.access_policy.allow_unattended && has_unattended_secret {
            AppAssistAuthMode::Both
        } else {
            AppAssistAuthMode::TempPinOnly
        };
        host_orchestrator.set_assist_auth_mode(effective_auth_mode);
        let initial_pin = host_orchestrator
            .rotate_temporary_pin_with_policy(generate_pin_entropy()?, Utc::now())?;

        let allow_file_transfer = Arc::new(AtomicBool::new(ui_prefs.allow_assist_file_transfer));
        let clip_port: Option<Arc<dyn ClipboardPort>> = Some(clipboard.clone());
        let mut host_deps = HostRuntimeDeps::production(
            Arc::clone(&endpoint),
            Arc::clone(&host_orchestrator),
            Arc::clone(&file_transfer),
            clip_port,
            displays.clone(),
            prefs.resolve_download_dir(),
        );
        host_deps.system_control = Arc::clone(&power_control);
        host_deps.audio_endpoint = (!loopback_only).then(|| Arc::clone(&audio_endpoint));
        host_deps.terminal_port = Some(Arc::clone(&terminal_port));
        host_deps.sleep_inhibitor = (!loopback_only).then(create_sleep_inhibitor);
        let prefs_for_dir = Arc::clone(&prefs);
        host_deps.download_dir_resolver = Arc::new(move || prefs_for_dir.resolve_download_dir());
        host_deps.allow_file_transfer = Arc::clone(&allow_file_transfer);
        let host_service = HostRuntimeService::start(&runtime_handle, host_deps);

        let cached_settings = Arc::new(Mutex::new(settings.clone()));
        let account_sync = AccountSyncManager::new(AccountSyncInit {
            runtime_handle: runtime_handle.clone(),
            vault: Arc::clone(&vault),
            device_repo: Arc::clone(&device_repo),
            settings_store: Arc::clone(&settings_store),
            cached_settings: Arc::clone(&cached_settings),
            endpoint: Arc::clone(&endpoint),
            host_orchestrator: Arc::clone(&host_orchestrator),
            initial_policy: settings.access_policy.clone(),
            allow_same_account: ui_prefs.allow_same_account_control,
            device_name: settings.device_name.clone(),
        })
        .map_err(AppError::Internal)?;

        let sync_restore = Arc::clone(&account_sync);
        runtime_handle.spawn(async move {
            sync_restore.restore_saved_session().await;
        });

        let current_pin = Arc::new(Mutex::new(initial_pin.code().to_owned()));
        let pin_watchdog_cancel = CancellationToken::new();
        {
            let pin_orch = Arc::clone(&host_orchestrator);
            let pin_cache = Arc::clone(&current_pin);
            let cancel = pin_watchdog_cancel.clone();
            runtime_handle.spawn(async move {
                let mut interval = tokio::time::interval(PIN_WATCHDOG_INTERVAL);
                interval.tick().await;
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = interval.tick() => {
                            if let Ok(entropy) = generate_pin_entropy()
                                && let Ok(pin) = pin_orch.ensure_fresh_temporary_pin(entropy, Utc::now())
                            {
                                *pin_cache.lock().unwrap_or_else(|p| p.into_inner()) =
                                    pin.code().to_owned();
                            }
                        }
                    }
                }
            });
        }

        let update_manager = UpdateManager::new(
            layout.root().join("updates"),
            runtime_handle.clone(),
            window_cmd_tx.clone(),
        );
        update_manager.run_startup_maintenance(!loopback_only);

        Ok(Arc::new(Self {
            layout,
            runtime_handle,
            executor,
            codec_report,
            displays,
            device_repo,
            settings_store,
            vault,
            identity_store,
            password_store,
            prefs,
            permission_checker,
            power_control,
            clipboard,
            wol,
            virtual_display,
            audio_endpoint,
            terminal_port,
            endpoint,
            lan_discovery,
            directory,
            file_transfer,
            transfer_manager,
            port_forward,
            port_forward_runtime,
            host_orchestrator,
            host_service,
            account_sync,
            update_manager,
            allow_file_transfer,
            current_pin,
            pin_watchdog_cancel,
            cached_settings,
            cached_devices: RwLock::new(initial_devices),
            devices_refreshed_at: Mutex::new(Instant::now()),
            port_forward_owners: Mutex::new(pf_owners),
            viewer_sessions: Mutex::new(Vec::new()),
            file_transports: Mutex::new(HashMap::new()),
            file_transport_generation: AtomicU64::new(1),
            window_cmd_tx,
            window_cmd_rx: Mutex::new(Some(window_cmd_rx)),
        }))
    }

    /// 取出原生窗口命令接收端。
    pub fn take_window_command_receiver(&self) -> Option<Receiver<WindowCommand>> {
        self.window_cmd_rx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 克隆原生窗口命令发送端。
    pub fn window_command_sender(&self) -> Sender<WindowCommand> {
        self.window_cmd_tx.clone()
    }

    /// 构造注入 `MainConsoleView` 的真实 `UiAppBridge` 句柄。
    pub fn ui_bridge(self: &Arc<Self>) -> Arc<dyn UiAppBridge> {
        DesktopUiBridge::new(Arc::clone(self))
    }

    /// 返回当前已缓存的最新应用设置快照。
    pub fn cached_settings(&self) -> AppSettings {
        self.cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 原子更新内存缓存的应用设置快照。
    pub fn update_cached_settings(&self, settings: AppSettings) {
        *self
            .cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = settings;
    }

    /// 动态更新被控端远程协助文件传输开关。
    pub fn set_allow_file_transfer(&self, allow: bool) {
        self.allow_file_transfer.store(allow, Ordering::Relaxed);
    }

    /// 通知全部已打开的 GPUI 窗口立即同步最新浅/深/跟随系统主题。
    pub fn notify_theme_changed(&self, preference: ThemePreference, reduce_motion: bool) {
        let _ = self.window_cmd_tx.send(WindowCommand::RefreshAllThemes {
            preference,
            reduce_motion,
        });
    }
}
