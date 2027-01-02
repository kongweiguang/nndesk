//! 无头被控端组合根异步初始化与启动编排（`headless_host` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, RwLock as StdRwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64},
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, DefaultHostAuthVerifier, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator,
    ports::{
        media::{DisplayInfo, VirtualDisplayPort},
        storage::{AppSettings, SecretVault, SettingsStore},
    },
};
use nndesk_infrastructure::{
    EncryptedSecretVault, NodeIdentityStore, OwnerKind, SqliteDeviceRepository,
    SystemClipboardPort, SystemVirtualDisplayPort, TomlSettingsStore, UnattendedPasswordStore,
    create_permission_checker,
};
use nndesk_media::{
    CaptureFactory, InputInjectorFactory, has_audio_capture_endpoint,
    has_audio_playback_endpoint, has_paired_virtual_mic_endpoint,
};
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, LanDiscoveryConfig, MdnsLanDiscovery,
    VideoDisplayBackpressureHub,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::{
    HeadlessHostConfig, HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
    config::{format_peer_ticket_summary, spawn_maintenance_tasks},
    ensure_physical_input_executor_installed, initialize_lan_advertising,
    resolve_assist_auth_mode,
};
use crate::{
    cloud_sync::HostCloudSyncManager,
    host_file_security::{
        detect_has_elevated_input_privilege,
        detect_is_system_service_process,
    },
    host_prefs::{HostRuntimePrefs, map_dto_auth_mode},
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn, SessionPumpDeps},
    shared_peer::{
        current_device_os, display_infos_to_descriptors, generate_pin_entropy,
        resolve_effective_device_name,
    },
    terminal_ipc::RemoteTerminalBackend,
};

impl HeadlessHostRuntime {
    /// 完整初始化并启动无头被控端服务。
    pub async fn start(
        runtime: &tokio::runtime::Handle,
        config: HeadlessHostConfig,
    ) -> Result<Arc<Self>, AppError> {
        ensure_physical_input_executor_installed()?;
        let device_repo = Arc::new(SqliteDeviceRepository::open(
            config.layout.devices_db_path(),
        )?);
        let settings_store = Arc::new(TomlSettingsStore::from_layout(&config.layout));
        let mut settings: AppSettings = settings_store.load().await?;
        let effective_name = resolve_effective_device_name(&settings.device_name);
        if settings.revision > 0 && settings.device_name != effective_name {
            let expected_rev = settings.revision;
            settings.device_name = effective_name.clone();
            if let Ok(saved) = settings_store
                .save_if_revision_matches(&settings, expected_rev)
                .await
            {
                settings = saved;
            }
        } else {
            settings.device_name = effective_name;
        }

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

        let persisted_prefs = HostRuntimePrefs::load_from_root(config.layout.root());
        let has_virtual_display = config.virtual_display.is_some()
            || config.system_virtual_display.is_some()
            || cfg!(any(target_os = "windows", target_os = "macos"));
        let (virtual_display, system_virtual_display): (
            Arc<dyn VirtualDisplayPort>,
            Option<Arc<SystemVirtualDisplayPort>>,
        ) = match (config.virtual_display, config.system_virtual_display) {
            (Some(vdisp), maybe_sys) => (vdisp, maybe_sys),
            (None, Some(sys_vdisp)) => {
                let trait_vdisp: Arc<dyn VirtualDisplayPort> = sys_vdisp.clone();
                (trait_vdisp, Some(sys_vdisp))
            }
            (None, None) => {
                let sys_vdisp = Arc::new(SystemVirtualDisplayPort::with_state_file(
                    nndesk_infrastructure::virtual_display_state_path(config.layout.root()),
                ));
                if !config.loopback_only
                    && let Err(err) = sys_vdisp.startup_self_heal()
                {
                    warn!("无头被控端启动自检还原历史虚拟显示器状态失败：{err}");
                }
                let trait_vdisp: Arc<dyn VirtualDisplayPort> = sys_vdisp.clone();
                (trait_vdisp, Some(sys_vdisp))
            }
        };
        if let Some(ref sys_vdisp) = system_virtual_display {
            sys_vdisp.set_preferred_driver(persisted_prefs.preferred_virtual_display.clone());
        }
        if !config.loopback_only {
            nndesk_infrastructure::configure_global_state_watchdog_dir(
                config.layout.root().to_path_buf(),
            );
            if let Some(ref sys_vdisp) = system_virtual_display {
                nndesk_infrastructure::bind_privacy_virtual_display_port(Some(Arc::clone(
                    sys_vdisp,
                )));
            }
        }
        let clipboard: Option<Arc<SystemClipboardPort>> = Some(
            config
                .clipboard
                .unwrap_or_else(|| Arc::new(SystemClipboardPort::system())),
        );
        let is_system_service = config.follow_input_desktop || detect_is_system_service_process();
        let owner_kind = if is_system_service {
            OwnerKind::HostService
        } else {
            OwnerKind::UserWorker
        };
        let (system_control, viewport_fit) = super::startup_deps::resolve_startup_system_control(
            config.layout.root(),
            owner_kind,
            config.loopback_only,
            config.power_control_override,
            config.system_control,
        );
        let hardware_codec_user_enabled = persisted_prefs.hardware_codec_enabled;
        let configured_prefer_hw = config.prefer_hardware_encoder;
        let effective_hw_pref = configured_prefer_hw && hardware_codec_user_enabled;
        let codec_outcome = super::startup_deps::probe_startup_codecs(
            config.layout.root(),
            config.loopback_only,
            hardware_codec_user_enabled,
            configured_prefer_hw,
        )
        .await?;
        let codec_report = codec_outcome.report.clone();
        let resolved_prefer_hw = effective_hw_pref
            && (codec_report.has_hardware_encoder() || config.encoder_override.is_some());
        let displays_override = config.displays_override.clone();
        let displays: Vec<DisplayInfo> = match config.displays_override {
            Some(overridden) => overridden,
            None => CaptureFactory::enumerate_displays().unwrap_or_default(),
        };
        let display_descriptors = display_infos_to_descriptors(&displays);

        let startup_relay_hint = if config.loopback_only {
            nndesk_transport::CustomRelayHint::default()
        } else {
            let saved_session_raw = vault
                .load_secret(crate::cloud_sync::HOST_ACCOUNT_SESSION_VAULT_KEY)
                .await
                .ok()
                .flatten();
            crate::cloud_sync::extract_startup_custom_relay_hint(
                saved_session_raw.as_deref(),
                &settings.relay_policy,
            )
        };

        let mut ep_config = if config.loopback_only {
            EndpointConfig::loopback().with_secret_key(*seed)
        } else {
            EndpointConfig::default()
                .with_secret_key(*seed)
                .with_relay_policy(settings.relay_policy.clone())
                .with_custom_relay_hint(startup_relay_hint)
                .with_mdns(false)
                // 系统服务控制面管道需在 ~1s 内就绪供桌面端接管，中继在后台持续异步重连，不在此长时间阻塞。
                .with_online_timeout(Duration::from_secs(1))
        };
        ep_config.accept_standalone_app =
            cfg!(windows) && crate::session_vclip_bridge::is_windows_interactive_desktop_session();
        let endpoint = Arc::new(IrohTransportEndpoint::bind(ep_config).await?);

        let lan_discovery = if !config.loopback_only {
            match MdnsLanDiscovery::attach_to_transport(&endpoint, LanDiscoveryConfig::default())
                .await
            {
                Ok(mdns) => {
                    if let Err(err) = initialize_lan_advertising(mdns.as_ref(), &settings).await {
                        warn!("无头被控端 mDNS 广播初始化失败：{err}");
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
        let orchestrator = Arc::new(
            HostSessionOrchestrator::new(
                settings.access_policy.clone(),
                host_config,
                Arc::new(DefaultHostAuthVerifier),
                Some(Arc::clone(&virtual_display)),
            )?
            .with_interactive_desktop(crate::host_net_diag::standalone_app_authorized)
            .with_clock(Arc::new(Utc::now)),
        );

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
            config
                .assist_auth_mode
                .or_else(|| persisted_prefs.assist_auth_mode.map(map_dto_auth_mode)),
            settings.access_policy.allow_unattended,
            unattended_secret_loaded,
        );
        orchestrator.set_assist_auth_mode(effective_auth_mode);
        orchestrator.set_keep_virtual_displays_on_disconnect(
            persisted_prefs.keep_virtual_displays_on_disconnect,
        );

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
            caps.supports_mic_passthrough = has_paired_virtual_mic_endpoint();
            caps.supports_voice_intercom = has_audio_playback_endpoint();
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

        let preferred_virtual_mic = Arc::new(StdRwLock::new(
            persisted_prefs.preferred_virtual_audio.clone(),
        ));
        let effective_allow_file_transfer =
            config.allow_file_transfer && persisted_prefs.allow_file_transfer;
        let custom_relay_cap_bitrate_kbps =
            Arc::new(AtomicU32::new(settings.custom_relay_cap_bitrate_kbps));
        let endpoint_for_cap = Arc::clone(&endpoint);
        let custom_cap_for_provider = Arc::clone(&custom_relay_cap_bitrate_kbps);
        let relay_cap_policy_provider: Arc<
            dyn Fn() -> nndesk_transport::RelayCapPolicy + Send + Sync,
        > = Arc::new(move || {
            nndesk_transport::resolve_relay_cap_policy(
                &endpoint_for_cap.relay_policy(),
                custom_cap_for_provider.load(std::sync::atomic::Ordering::Acquire),
            )
        });
        let has_elevated_input_privilege = config
            .input_elevation_privilege_override
            .unwrap_or_else(detect_has_elevated_input_privilege);
        let pump_deps = SessionPumpDeps {
            config_root: Some(config.layout.root().to_path_buf()),
            is_system_service,
            has_elevated_input_privilege,
            viewport_fit,
            orchestrator: Arc::clone(&orchestrator),
            file_transfer,
            clipboard,
            system_control: Arc::clone(&system_control),
            audio_endpoint: config.audio_endpoint.clone(),
            preferred_virtual_mic: Arc::clone(&preferred_virtual_mic),
            terminal_backend: config.terminal_backend,
            default_profile: settings.default_profile.clone(),
            displays: displays.clone(),
            displays_override,
            download_dir: config.layout.root().join("downloads"),
            allow_file_transfer: effective_allow_file_transfer,
            prefer_hardware_encoder: resolved_prefer_hw,
            // 保留原始配置偏好；入站会话构建 effective_deps 时再与运行期 hw_enabled 动态叠加，
            // 避免启动期临时软件回退永久锁死同进程后续重测恢复的显存零拷贝能力。
            prefer_vram_zero_copy: config.prefer_vram_zero_copy,
            enable_audio_capture: config.enable_audio_capture,
            capturer_factory,
            injector_factory,
            encoder_override: config.encoder_override.clone(),
            relay_cap_policy_provider,
        };

        let cloud_sync = match HostCloudSyncManager::new(
            runtime.clone(),
            Arc::clone(&vault),
            Arc::clone(&endpoint),
            Arc::clone(&orchestrator),
            settings.access_policy.clone(),
            persisted_prefs.allow_same_account,
            settings.device_name.clone(),
        ) {
            Ok(mgr) => Some(mgr),
            Err(err) => {
                warn!("初始化无头被控端云端同步管理器失败，降级为纯局域网/票据模式：{err}");
                None
            }
        };

        let allow_file_transfer = Arc::new(AtomicBool::new(effective_allow_file_transfer));
        let prefer_hardware_encoder = Arc::new(AtomicBool::new(resolved_prefer_hw));
        let initial_hardware_codec = crate::control_ipc::codec::host_hardware_codec_dto(
            &codec_outcome.guard_state,
            hardware_codec_user_enabled,
            configured_prefer_hw,
            codec_outcome.freshly_tripped_fault,
        );
        let host = Arc::new(Self {
            layout: config.layout,
            device_repo,
            settings_store,
            vault,
            identity_store,
            password_store,
            virtual_display,
            headless_display: crate::headless_display_guard::HeadlessDisplayGuard::new(
                system_virtual_display.clone(),
            ),
            video_backpressure_hub: VideoDisplayBackpressureHub::new(),
            system_virtual_display,
            audio_endpoint: config.audio_endpoint,
            sleep_inhibitor: config.sleep_inhibitor,
            system_control,
            endpoint,
            lan_discovery,
            orchestrator,
            cloud_sync: cloud_sync.clone(),
            loopback_only: config.loopback_only,
            allow_file_transfer,
            custom_relay_cap_bitrate_kbps,
            prefer_hardware_encoder,
            codec_pref_generation: AtomicU64::new(0),
            configured_prefer_hardware_encoder: configured_prefer_hw,
            hardware_codec_status: Arc::new(StdRwLock::new(initial_hardware_codec)),
            config_tx_lock: Arc::new(AsyncMutex::new(())),
            codec_mutation_lock: Arc::new(AsyncMutex::new(())),
            codec_probe_inflight: AtomicU64::new(0),
            codec_probe_settled: tokio::sync::Notify::new(),
            codec_probe_override: config.codec_probe_override.clone(),
            preferred_virtual_mic,
            runtime_prefs: std::sync::Mutex::new(persisted_prefs),
            pump_deps,
            initial_pin,
            unattended_secret_loaded,
            cancel: CancellationToken::new(),
            accept_task: AsyncMutex::new(None),
            active_sessions: Arc::new(AsyncMutex::new(HashMap::new())),
            desktop_media_gate: Arc::new(AsyncMutex::new(())),
            accepted_tasks: std::sync::Mutex::new(Vec::new()),
            reclaim_tasks: std::sync::Mutex::new(Vec::new()),
            shutdown_completed: AtomicBool::new(false),
        });
        // 统一启动发布路径：保证首份快照与后续热切换共享同一事实源（含准入快照、能力声明与 DTO 缓存）。
        crate::control_ipc::codec::publish_hardware_codec_outcome(&host, codec_outcome);

        if !config.loopback_only
            && let Some(mgr) = cloud_sync
        {
            runtime.spawn(async move {
                mgr.restore_saved_session().await;
            });
        }

        let host_weak = Arc::downgrade(&host);
        let endpoint_for_loop = Arc::clone(&host.endpoint);
        let cancel_for_loop = host.cancel.clone();
        let accept_handle = runtime.spawn(async move {
            HeadlessHostRuntime::run_accept_loop(host_weak, endpoint_for_loop, cancel_for_loop)
                .await;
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
}
