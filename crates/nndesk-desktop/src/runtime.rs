//! NNDesk 桌面端唯一组合根（`DesktopRuntime`）：
//! 统一装配存储、加密身份、账号云同步、Iroh 传输、mDNS 局域网发现、硬件编解码探针、
//! 被控端宿主服务、主控端会话管理器、文件传输追踪器与 Plane 3 TCP 端口映射运行时。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use crossbeam_channel::{Receiver, Sender, unbounded};
use nndesk_application::{
    AppError, ApplicationTaskExecutor, AssistAuthMode as AppAssistAuthMode, AuthMethod,
    DefaultHostAuthVerifier, DeviceDirectoryService, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, PortForwardService, ShutdownDeadline, TokioTaskExecutor,
    ViewerConnectRequest,
    ports::{
        media::{DisplayInfo, VirtualDisplayPort, VirtualDisplaySpec},
        storage::{AppSettings, DeviceRepository, SecretVault, SettingsStore, ThemePreference},
        system::{ClipboardPort, HostPowerControlPort, PlatformPermissionPort, WakeOnLanPort},
        transport::{LanDiscovery, PeerAddress, PeerTransport, TransportEndpoint},
    },
    viewer::handshake::{execute_viewer_auth, execute_viewer_stream_negotiation},
};
use nndesk_domain::{
    AccessMode, Device, DeviceId, EndpointIdentity, PortMappingRule, QuickLaunchApp, SessionId,
    StreamProfile,
};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, LocalSealedKeyFileProvider, NodeIdentityStore,
    SqliteDeviceRepository, SystemClipboardPort, SystemVirtualDisplayPort, TomlSettingsStore,
    UdpWakeOnLanPort, UnattendedPasswordStore, create_host_power_control,
    create_permission_checker, virtual_display_state_path,
};
use nndesk_media::{
    CaptureFactory, CodecProbeReport, has_audio_capture_endpoint, probe_local_codecs,
    probe_virtual_mic_render_device,
};
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, LanDiscoveryConfig, MdnsLanDiscovery,
};
use nndesk_ui::{AssistAuthMode as UiAssistAuthMode, SessionLaunchRequest, UiAppBridge};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    account_sync::{AccountSyncInit, AccountSyncManager},
    desktop_prefs::DesktopPrefsManager,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    port_forward_runtime::PortForwardRuntime,
    shared_peer::{current_device_os, display_infos_to_descriptors, generate_pin_entropy},
    transfer_manager::TransferManager,
    ui_bridge::DesktopUiBridge,
    update_manager::UpdateManager,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};

const STARTUP_RELAY_WARMUP: Duration = Duration::from_secs(4);
const VIEWER_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const PIN_WATCHDOG_INTERVAL: Duration = Duration::from_secs(10);

/// 加密 Vault 中持久化无人值守挑战响应密钥的命名键（与 Argon2 校验哈希成对维护，重启自动恢复）。
pub const UNATTENDED_CHALLENGE_SECRET_VAULT_KEY: &str = "nndesk/unattended/challenge-secret/v1";

/// 桌面端组合根发往 GPUI 前台窗口线程的原生窗口动作指令。
pub enum WindowCommand {
    OpenSessionWindow {
        session: Arc<LiveViewerSession>,
    },
    FocusSessionWindow {
        session_id: SessionId,
    },
    CloseSessionWindow {
        session_id: SessionId,
    },
    FocusConsoleWindow,
    OpenFileTransferWindow {
        device_id: DeviceId,
    },
    OpenConsoleFileDrawer {
        device_id: Option<DeviceId>,
    },
    OpenConsolePortForwardDrawer {
        device_id: Option<DeviceId>,
    },
    RefreshAllThemes {
        preference: ThemePreference,
        reduce_motion: bool,
    },
    /// 在 GPUI 主线程同步操作系统光标显隐状态，防止后台线程 Drop 会话桥接时 Windows `ShowCursor` 跨线程失效。
    SyncSystemCursorVisibility,
    QuitApplication,
}

/// 将 UI 层远程协助鉴权模式枚举映射为应用层 `HostSessionOrchestrator` 使用的 `AssistAuthMode`。
pub fn map_ui_assist_auth_mode(mode: UiAssistAuthMode) -> AppAssistAuthMode {
    match mode {
        UiAssistAuthMode::PinOnly => AppAssistAuthMode::TempPinOnly,
        UiAssistAuthMode::UnattendedOnly => AppAssistAuthMode::UnattendedOnly,
        UiAssistAuthMode::Both => AppAssistAuthMode::Both,
    }
}

/// 针对启动连接凭据推导首选与备选鉴权方式：
/// 6 位纯数字既可能是临时 PIN 也可能是固定无人值守密码，因此首选 `TemporaryPin` 并配置
/// `UnattendedPassword` 备选回退，不再硬判写死导致 6 位固定密码登录失败。
pub fn resolve_launch_auth_strategy(
    credential: Option<&str>,
) -> (AuthMethod, Option<AuthMethod>, Vec<u8>) {
    match credential.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) if secret.len() == 6 && secret.bytes().all(|b| b.is_ascii_digit()) => (
            AuthMethod::TemporaryPin,
            Some(AuthMethod::UnattendedPassword),
            secret.as_bytes().to_vec(),
        ),
        Some(password) => (
            AuthMethod::UnattendedPassword,
            None,
            password.as_bytes().to_vec(),
        ),
        None => (AuthMethod::TrustedPeerKey, None, b"trusted-peer".to_vec()),
    }
}

/// 依据服务端 `AuthChallenge.methods` 清单与用户输入凭据智能选择匹配鉴权方式：
/// - 当服务端仅开放 `UnattendedPassword`（如 `UnattendedOnly` 模式）且用户输入 6 位数字密码时，
///   直接命中 `UnattendedPassword` 而绝不强行发送 `TemporaryPin`；
/// - 两者同时开放时优先尝试 `TemporaryPin`，失败后再由会话回退至 `UnattendedPassword`。
pub fn select_auth_method_for_challenge(
    credential: Option<&str>,
    allowed_methods: &[AuthMethod],
) -> Option<AuthMethod> {
    match credential.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) if secret.len() == 6 && secret.bytes().all(|b| b.is_ascii_digit()) => {
            if allowed_methods.contains(&AuthMethod::TemporaryPin) {
                Some(AuthMethod::TemporaryPin)
            } else if allowed_methods.contains(&AuthMethod::UnattendedPassword) {
                Some(AuthMethod::UnattendedPassword)
            } else {
                None
            }
        }
        Some(_) => allowed_methods
            .contains(&AuthMethod::UnattendedPassword)
            .then_some(AuthMethod::UnattendedPassword),
        None => allowed_methods
            .contains(&AuthMethod::TrustedPeerKey)
            .then_some(AuthMethod::TrustedPeerKey),
    }
}

/// 从本机已探测显示器列表中提取主屏物理分辨率与刷新率，供超级屏「匹配本机分辨率」使用。
pub fn primary_local_display_spec(displays: &[DisplayInfo]) -> Option<VirtualDisplaySpec> {
    let primary = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())?;
    if primary.width == 0 || primary.height == 0 {
        return None;
    }
    Some(VirtualDisplaySpec {
        width: primary.width,
        height: primary.height,
        refresh_hz: primary.refresh_hz.max(30),
        make_primary: true,
    })
}

/// 未打开远程桌面窗口时按设备缓存的轻量级已鉴权文件传输/浏览 P2P 连接句柄。
struct CachedFileTransport {
    generation: u64,
    device_id: DeviceId,
    transport: Arc<dyn PeerTransport>,
    cancel: CancellationToken,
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
    current_pin: Arc<Mutex<String>>,
    pin_watchdog_cancel: CancellationToken,
    cached_settings: Arc<Mutex<AppSettings>>,
    viewer_sessions: Mutex<Vec<Arc<LiveViewerSession>>>,
    file_transports: Mutex<HashMap<EndpointIdentity, CachedFileTransport>>,
    file_transport_generation: AtomicU64,
    window_cmd_tx: Sender<WindowCommand>,
    window_cmd_rx: Mutex<Option<Receiver<WindowCommand>>>,
}

impl DesktopRuntime {
    /// 启动完整桌面组合根：加载数据目录、持久节点身份、扩展偏好、编解码探针、Iroh、mDNS、账号同步与被控服务。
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
            // 隔离环回测试运行态使用目录内本地受限密钥文件，避免污染宿主系统密钥环或在 macOS 触发跨二进制 Keychain ACL 弹窗阻塞。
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

        // 编解码与显示器探测在 Windows 上会以 MTA 初始化线程 COM，必须隔离在后台阻塞线程执行，
        // 绝不污染主线程 COM 套间（GPUI / Win32 OleInitialize 强制要求主线程为 STA）。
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

        let file_transfer = Arc::new(FileTransferService::new());
        let transfer_manager = TransferManager::new(Arc::clone(&file_transfer));
        let port_forward = Arc::new(PortForwardService::new());
        for persisted in prefs.persisted_port_forward_rules() {
            // 冷启动时尚未建立远端会话，恢复规则定义但将运行态设为未监听，等待用户或会话按需启用。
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
        platform_caps.supports_mic_passthrough = probe_virtual_mic_render_device().is_some();
        platform_caps.supports_clipboard = true;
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
        // 用户显式保存过协助鉴权策略时严格服从；否则若已配置无人值守密码与策略，默认开放 Both。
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

        let (window_cmd_tx, window_cmd_rx) = unbounded();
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
            viewer_sessions: Mutex::new(Vec::new()),
            file_transports: Mutex::new(HashMap::new()),
            file_transport_generation: AtomicU64::new(1),
            window_cmd_tx,
            window_cmd_rx: Mutex::new(Some(window_cmd_rx)),
        }))
    }

    /// 取出原生窗口命令接收端（由 GPUI 窗口编排层独占消费）。
    pub fn take_window_command_receiver(&self) -> Option<Receiver<WindowCommand>> {
        self.window_cmd_rx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 克隆原生窗口命令发送端，供会话桥接与 UI 桥接触发聚焦、关闭与主题同步。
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

    /// 通知全部已打开的 GPUI 窗口（主控台与所有远程会话窗）立即同步最新浅/深/跟随系统主题。
    pub fn notify_theme_changed(&self, preference: ThemePreference, reduce_motion: bool) {
        let _ = self.window_cmd_tx.send(WindowCommand::RefreshAllThemes {
            preference,
            reduce_motion,
        });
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
                    && (s.device_id() == Some(device_id)
                        || (!endpoint.is_empty() && snap.target_endpoint.as_str() == endpoint))
            })
            .cloned()
            .collect()
    }

    /// 按会话主键从注册表摘除已关闭的主控端会话，避免窗口关闭后常驻僵尸引用与末帧缓冲。
    pub fn remove_viewer_session(&self, session_id: SessionId) -> bool {
        let mut guard = self
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let before = guard.len();
        guard.retain(|s| s.session_id() != session_id);
        guard.len() != before
    }

    /// 返回当前注册表中登记的主控端会话数量，供资源回收测试观测。
    pub fn viewer_session_count(&self) -> usize {
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 返回当前有效的 6 位临时访问 PIN；若已到期或已被单次会话消耗，则按策略即时自动续签并返回新 PIN。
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

    /// 刷新 6 位临时访问 PIN 并按当前 `PinRotationPolicy` 同步更新 `HostSessionOrchestrator`。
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

    /// 启动一条主控端实时会话，可选附带鉴权成功后立即在被控端拉起的快速启动应用。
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
        // 当目标仅含裸 EndpointId 且局域网 mDNS 缓存中存在对应节点时，自动补充局域网直连地址加速建链。
        if ticket.address.direct_addrs.is_empty()
            && let Some(mdns) = &self.lan_discovery
            && let Some(peer) = mdns
                .discovered_peers_at(std::time::Instant::now())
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

        let endpoint_port: Arc<dyn TransportEndpoint> = self.endpoint.clone();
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
        session.set_preferred_display_id(req.preferred_display_id);
        session.set_fallback_auth_method(fallback_auth_method);
        session.set_launch_app_on_connect(launch_app);
        session.set_local_display_spec(primary_local_display_spec(&self.displays));
        let prefs_for_mapping = Arc::clone(&self.prefs);
        session.set_mac_key_mapping_reader(Arc::new(move || {
            prefs_for_mapping.ui_preferences().mac_key_mapping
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

    /// 查找指定设备主键对应的设备记录（优先持久化设备簿，未命中时回退局域网 mDNS 合并列表）。
    pub fn resolve_device_record(&self, device_id: DeviceId) -> Option<Device> {
        if let Ok(Some(dev)) = self
            .runtime_handle
            .block_on(self.device_repo.get_device(device_id))
        {
            return Some(dev);
        }
        self.runtime_handle
            .block_on(self.directory.list_merged_devices())
            .ok()?
            .into_iter()
            .find(|dev| dev.id == device_id)
    }

    /// 按设备主键解析展示名称，用于独立文件传输窗口标题。
    pub fn resolve_device_display_name(&self, device_id: DeviceId) -> String {
        self.resolve_device_record(device_id)
            .map(|dev| dev.name)
            .unwrap_or_else(|| "远端设备".to_owned())
    }

    /// 驱逐并回收指定节点的缓存轻量文件传输连接（当对端重启或通道失效时触发重连）。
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
                    .close("evict file transport", deadline.as_instant())
                    .await;
            });
        }
    }

    /// 按设备主键驱逐并有界关闭对应的独立缓存文件传输连接（绝不干扰活跃远程桌面会话持有的主传输通道）。
    pub fn evict_file_transport_for_device(&self, device_id: DeviceId) {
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
                    .close("file transfer window closed", deadline.as_instant())
                    .await;
            });
        }
    }

    /// 返回当前缓存的独立轻量文件传输连接数量，供窗口关闭清理与并发替换测试观测。
    pub fn cached_file_transport_count(&self) -> usize {
        self.file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 获取目标设备的 Plane 3 文件传输/浏览传输句柄：优先复用活跃远程桌面会话连接，
    /// 否则建立并缓存轻量级已鉴权 P2P 传输通道，支持不打开桌面窗口独立浏览与收发文件。
    pub async fn get_or_connect_file_transport(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<(EndpointIdentity, Arc<dyn PeerTransport>, bool), String> {
        let device = match self.device_repo.get_device(device_id).await {
            Ok(Some(dev)) => dev,
            _ => self
                .directory
                .list_merged_devices()
                .await
                .map_err(|err| format!("查询目标设备失败：{err}"))?
                .into_iter()
                .find(|dev| dev.id == device_id)
                .ok_or_else(|| "未找到目标设备记录，请刷新设备列表后重试".to_owned())?,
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
                .discovered_peers_at(std::time::Instant::now())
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
                .map_err(|err| format!("连接远端文件传输通道失败：{err}"))?,
        );

        let settings = self.cached_settings();
        let mut light_profile = StreamProfile::balanced();
        light_profile.target_fps = 30;
        light_profile.audio_enabled = false;
        light_profile.clipboard_sync = false;
        let connect_req = ViewerConnectRequest {
            target: peer_addr,
            device_id: Some(device_id),
            access_mode: AccessMode::FullControl,
            profile: light_profile,
            auth_method: AuthMethod::TrustedPeerKey,
            credential: b"trusted-peer".to_vec(),
            capabilities: self.codec_report.viewer_capabilities(),
            client_name: settings.device_name,
            client_os: current_device_os(),
        };

        let handshake = async {
            let granted = execute_viewer_auth(&transport, &connect_req, deadline).await?;
            if granted != AccessMode::FullControl {
                return Err(AppError::PermissionDenied(
                    "对端仅授予观看权限，无法进行文件浏览与传输".to_owned(),
                ));
            }
            let _ = execute_viewer_stream_negotiation(&transport, &connect_req, deadline).await?;
            Ok::<_, AppError>(())
        }
        .await;

        if let Err(err) = handshake {
            let _ = transport
                .close("file transport handshake failed", deadline.as_instant())
                .await;
            return Err(format!(
                "文件传输通道鉴权失败（若未信任请先建立远控连接）：{err}"
            ));
        }

        let cancel = CancellationToken::new();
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
                },
            );
        if let Some(old) = previous {
            old.cancel.cancel();
            let old_transport = old.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = old_transport
                    .close("replaced file transport", deadline.as_instant())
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
                    res = drain_transport.recv_control() => {
                        if !matches!(res, Ok(Some(_))) {
                            break;
                        }
                    }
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

    /// 按统一绝对 `ShutdownDeadline` 有界回收所有主控会话、缓存文件通道、账号心跳、端口映射、被控宿主服务、mDNS、Iroh 与虚拟屏。
    pub async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.pin_watchdog_cancel.cancel();
        let _ = self.update_manager.cancel_download();
        self.account_sync.shutdown().await;
        self.port_forward_runtime.shutdown_all().await;
        self.prefs.reset_sleep_state();
        let cached_files: Vec<CachedFileTransport> = {
            let mut guard = self
                .file_transports
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in cached_files {
            entry.cancel.cancel();
            let _ = entry
                .transport
                .close("app exit", deadline.as_instant())
                .await;
        }
        let sessions = {
            let mut guard = self
                .viewer_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *guard)
        };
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

    /// 依次按设备簿记录、票据名称、短节点 ID 推导会话窗口展示标题。
    fn resolve_display_name(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: &EndpointIdentity,
        ticket_name: Option<String>,
    ) -> String {
        if let Some(id) = device_id
            && let Ok(Some(dev)) = self
                .runtime_handle
                .block_on(self.device_repo.get_device(id))
        {
            return dev.name;
        }
        ticket_name.unwrap_or_else(|| endpoint_id.short_label())
    }
}
