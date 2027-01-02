//! `DesktopRuntime` 启动装配实现：串联基础持久化、系统服务委派探测、媒体能力探针、
//! 传输与目录服务、宿主服务、账号云同步及后台守卫任务。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64},
    },
    time::Instant,
};

use chrono::Utc;
use crossbeam_channel::bounded;
use nndesk_net::IrohTransportEndpoint;
use nndesk_platform::{
    DataDirLayout, SqliteDeviceRepository, SystemClipboardPort, SystemVirtualDisplayPort,
    TomlSettingsStore, UdpWakeOnLanPort, create_audio_endpoint_port, create_permission_checker,
    create_persistent_terminal_port, virtual_display_state_path,
};
use nndesk_proto::EndpointIdentity;
use nndesk_session_core::{
    AppError, DefaultHostAuthVerifier, DeviceDirectoryService, HostSessionConfig,
    HostSessionOrchestrator, TokioTaskExecutor,
    ports::{
        media::VirtualDisplayPort, storage::DeviceRepository, system::WakeOnLanPort,
        transport::LanDiscovery,
    },
};
use nndesk_ui::HostServiceStatusSnapshot;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::{
    DesktopRuntime,
    bootstrap::{
        self, HostServiceStartParams, ServiceHostBootstrapArgs, build_and_start_host_service,
        build_startup_endpoint_config, connect_service_host_and_select_seed, init_lan_discovery,
        init_transfer_and_port_forward, probe_drivers_and_apply_host_capabilities,
        spawn_temporary_pin_watchdog,
    },
    map_ui_assist_auth_mode,
    start_support::{
        LoadedStartupFoundation, load_startup_foundation, probe_local_media_and_displays,
    },
    types,
};
use crate::{
    account_sync::{AccountSyncInit, AccountSyncManager},
    service_host_client::ServiceHostClient,
    shared_peer::{current_device_os, display_infos_to_descriptors, generate_pin_entropy},
    update_manager::UpdateManager,
};

impl DesktopRuntime {
    /// 启动完整桌面组合根：加载身份、设置、音频端点崩溃自愈、虚拟屏自愈、编解码探针、Iroh、mDNS 与被控服务。
    pub async fn start(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
    ) -> Result<Arc<Self>, AppError> {
        let isolated_env = loopback_only
            || std::env::var_os(nndesk_platform::CONFIG_ROOT_ENV_VAR)
                .is_some_and(|v| !v.is_empty());
        Self::start_with_isolation(runtime_handle, layout, loopback_only, isolated_env).await
    }

    /// 显式区分「是否仅绑定环回网卡 (`loopback_only`)」与「是否与宿主机 OS Keyring / Windows 服务 /
    /// 云端账号及更新维护隔离 (`isolated_env`)」，杜绝非环回集成测试挂载并污染开发者真实凭据与后台服务。
    pub async fn start_with_isolation(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
        isolated_env: bool,
    ) -> Result<Arc<Self>, AppError> {
        Self::start_with_options(runtime_handle, layout, loopback_only, isolated_env, None).await
    }

    /// 启动测试用桌面组合根并注入预构造的委派服务客户端；
    /// 让依赖内部弱引用的运行期装配与测试委派注入从根源上互不冲突。
    pub async fn start_with_service_host(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
        service_host: Option<Arc<ServiceHostClient>>,
    ) -> Result<Arc<Self>, AppError> {
        let isolated_env = loopback_only
            || std::env::var_os(nndesk_platform::CONFIG_ROOT_ENV_VAR)
                .is_some_and(|v| !v.is_empty());
        Self::start_with_options(
            runtime_handle,
            layout,
            loopback_only,
            isolated_env,
            service_host,
        )
        .await
    }

    /// 装配数据与服务运行时；被控活动展示由窗口与托盘按当前会话快照临时同步，不再加载独立悬浮窗偏好。
    async fn start_with_options(
        runtime_handle: tokio::runtime::Handle,
        layout: DataDirLayout,
        loopback_only: bool,
        isolated_env: bool,
        override_service_host: Option<Arc<ServiceHostClient>>,
    ) -> Result<Arc<Self>, AppError> {
        crate::host_service::ensure_physical_input_executor_installed()?;
        let executor = Arc::new(TokioTaskExecutor::new(runtime_handle.clone()));
        let device_repo = Arc::new(SqliteDeviceRepository::open(layout.devices_db_path())?);
        let settings_store = Arc::new(TomlSettingsStore::from_layout(&layout));
        let LoadedStartupFoundation {
            settings,
            vault,
            identity_store,
            password_store,
            prefs,
        } = load_startup_foundation(&layout, &settings_store, isolated_env).await?;
        let host_seed = identity_store.load_or_create_seed().await?;
        let ui_prefs = prefs.ui_preferences();
        const WINDOW_CMD_CHANNEL_CAPACITY: usize = 1024;
        let (window_cmd_tx, window_cmd_rx) = bounded(WINDOW_CMD_CHANNEL_CAPACITY);

        let loaded_secrets = bootstrap::load_vault_service_secrets(vault.as_ref()).await;
        let has_saved_account_session = loaded_secrets.account_session_json.is_some();
        let startup_relay_hint = if isolated_env {
            nndesk_net::CustomRelayHint::default()
        } else {
            crate::account_sync::extract_startup_custom_relay_hint(
                loaded_secrets.account_session_json.as_deref(),
                &settings.relay_policy,
            )
        };

        let (detected_service_host, endpoint_seed) =
            connect_service_host_and_select_seed(ServiceHostBootstrapArgs {
                runtime_handle: &runtime_handle,
                isolated_env,
                vault: &vault,
                host_seed,
                settings: &settings,
                ui_prefs: &ui_prefs,
                has_explicit_assist_auth_mode: prefs.has_explicit_assist_auth_mode(),
                has_unattended_secret: loaded_secrets.unattended_secret.is_some(),
                unattended_secret_patch: loaded_secrets.unattended_secret_patch,
                account_session_patch: loaded_secrets.account_session_patch,
                window_cmd_tx: &window_cmd_tx,
            })
            .await?;
        let service_host = override_service_host.or(detected_service_host);

        let permission_checker = create_permission_checker();
        let (power_control, viewport_fit_controller) =
            crate::host_file_security::create_desktop_power_and_viewport_control(
                layout.root(),
                isolated_env,
            );
        let clipboard = Arc::new(SystemClipboardPort::system());
        let wol = Arc::new(UdpWakeOnLanPort::new());
        let virtual_display = Arc::new(SystemVirtualDisplayPort::with_state_file(
            virtual_display_state_path(layout.root()),
        ));
        virtual_display.set_preferred_driver(ui_prefs.preferred_virtual_display_driver.clone());
        if let Err(err) = virtual_display.startup_self_heal() {
            warn!("启动自检还原历史虚拟显示器状态失败：{err}");
        }
        let audio_endpoint = create_audio_endpoint_port(layout.root());
        if !loopback_only && let Err(err) = audio_endpoint.recover_stale_endpoint_on_startup() {
            warn!("启动自检还原历史默认麦克风端点失败：{err}");
        }
        let terminal_port = create_persistent_terminal_port();

        let (codec_report, initial_hw_codec_status, displays, use_acceptance_capturer) =
            probe_local_media_and_displays(&layout, isolated_env, ui_prefs.hardware_codec_enabled)
                .await?;
        let display_descriptors = display_infos_to_descriptors(&displays);
        info!(
            hw_encoder = codec_report.has_hardware_encoder(),
            hw_decoder = codec_report.has_hardware_decoder(),
            displays = displays.len(),
            "本机编解码器与显示器能力探测完成"
        );

        let ep_config = build_startup_endpoint_config(
            loopback_only,
            *endpoint_seed,
            settings.relay_policy.clone(),
            startup_relay_hint,
            service_host.is_some(),
        );
        let endpoint = Arc::new(IrohTransportEndpoint::bind(ep_config).await?);

        let lan_discovery = init_lan_discovery(
            loopback_only || (isolated_env && !settings.enable_lan_discovery),
            &settings,
            service_host.is_some(),
            &endpoint,
        )
        .await;

        let lan_port: Option<Arc<dyn LanDiscovery>> = lan_discovery
            .as_ref()
            .map(|mdns| Arc::clone(mdns) as Arc<dyn LanDiscovery>);
        let repo_port: Arc<dyn DeviceRepository> = device_repo.clone();
        let wol_port: Option<Arc<dyn WakeOnLanPort>> = Some(wol.clone());
        let directory = Arc::new(DeviceDirectoryService::new(repo_port, lan_port, wol_port));
        // P0-05：有已保存账号会话时启动缓存必须为空，等待 `restore_saved_session` 完成账号范围加载；
        // 未登录时也只读取本地来源，绝不把全局设备表或旧账号残留行投影到启动界面。
        let raw_initial_devices = if has_saved_account_session {
            Vec::new()
        } else {
            device_repo.list_local_devices().await.unwrap_or_default()
        };

        let bootstrap::TransferAndPortForwardServices {
            file_transfer,
            transfer_manager,
            port_forward,
            pf_owners,
            port_forward_runtime,
        } = init_transfer_and_port_forward(&prefs, &window_cmd_tx);

        let host_config = HostSessionConfig {
            host_name: settings.device_name.clone(),
            host_os: current_device_os(),
            capabilities: codec_report.host_capabilities(),
            displays: display_descriptors,
            default_profile: settings.default_profile.clone(),
        };
        let vdisp_port: Arc<dyn VirtualDisplayPort> = virtual_display.clone();
        let host_orchestrator = Arc::new(
            HostSessionOrchestrator::new(
                settings.access_policy.clone(),
                host_config,
                Arc::new(DefaultHostAuthVerifier),
                Some(vdisp_port),
            )?
            .with_clock(Arc::new(Utc::now))
            .with_interactive_desktop(bootstrap::interactive_app_desktop),
        );
        let (initial_peripheral_drivers, initial_driver_report) =
            probe_drivers_and_apply_host_capabilities(
                &ui_prefs,
                &power_control,
                &permission_checker,
                &host_orchestrator,
            )
            .await;

        let mut has_unattended_secret = false;
        if let Some(secret) = loaded_secrets.unattended_secret {
            host_orchestrator.set_unattended_secret(Some(secret.to_vec()));
            has_unattended_secret = true;
        }
        let derived_ui_auth_mode = bootstrap::resolve_startup_assist_auth_mode(
            prefs.has_explicit_assist_auth_mode(),
            ui_prefs.assist_auth_mode,
            settings.access_policy.allow_unattended,
            has_unattended_secret,
        );
        prefs.set_startup_derived_auth_mode(derived_ui_auth_mode);
        let effective_auth_mode = map_ui_assist_auth_mode(derived_ui_auth_mode);
        host_orchestrator.set_assist_auth_mode(effective_auth_mode);
        host_orchestrator
            .set_keep_virtual_displays_on_disconnect(ui_prefs.keep_virtual_displays_on_disconnect);
        let initial_pin = host_orchestrator
            .rotate_temporary_pin_with_policy(generate_pin_entropy()?, Utc::now())?;

        let allow_file_transfer = Arc::new(AtomicBool::new(ui_prefs.allow_assist_file_transfer));
        let cached_settings = Arc::new(Mutex::new(settings.clone()));
        types::ensure_confirmed_settings_baseline_for_cache(&cached_settings);
        let host_service = build_and_start_host_service(HostServiceStartParams {
            config_root: layout.root().to_path_buf(),
            virtual_display: Arc::clone(&virtual_display),
            viewport_fit_controller,
            runtime_handle: runtime_handle.clone(),
            loopback_only,
            isolated_env,
            use_acceptance_capturer,
            is_service_delegated: service_host.is_some(),
            preferred_virtual_audio: ui_prefs.preferred_virtual_audio_driver.clone(),
            endpoint: Arc::clone(&endpoint),
            host_orchestrator: Arc::clone(&host_orchestrator),
            file_transfer: Arc::clone(&file_transfer),
            clipboard: Arc::clone(&clipboard),
            power_control: Arc::clone(&power_control),
            audio_endpoint: Arc::clone(&audio_endpoint),
            terminal_port: Arc::clone(&terminal_port),
            prefs: Arc::clone(&prefs),
            vault: Arc::clone(&vault),
            cached_settings: Arc::clone(&cached_settings),
            displays: displays.clone(),
            allow_file_transfer: Arc::clone(&allow_file_transfer),
            window_cmd_tx: window_cmd_tx.clone(),
        });

        let settings_save_lock = Arc::new(tokio::sync::Mutex::new(()));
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
            service_host: service_host.clone(),
        })
        .map_err(AppError::Internal)?;
        account_sync.attach_settings_save_lock(Arc::clone(&settings_save_lock));

        if service_host.is_none() {
            let sync_for_hook = Arc::clone(&account_sync);
            host_service.set_pre_handshake_hook(Arc::new(move |peer_ep| {
                let sync = Arc::clone(&sync_for_hook);
                Box::pin(async move {
                    sync.refresh_trust_for_incoming_peer(&peer_ep).await;
                })
            }));
        }

        // 无论是否处于 `isolated_env`，`self.vault` 均已按当前 `layout` 严格隔离：
        // - 空临时目录中无账号记录时 `restore_saved_session` 立即返回零网络副作用；
        // - 显式登录写入当前 `layout` 加密 Vault 的会话（含测试环回服与自定义 `NNDESK_CONFIG_DIR`）重启后必须正常恢复。
        let sync_restore = Arc::clone(&account_sync);
        runtime_handle.spawn(async move {
            sync_restore.restore_saved_session().await;
        });

        let current_pin = Arc::new(Mutex::new(initial_pin.code().to_owned()));
        let pin_watchdog_cancel = CancellationToken::new();
        if service_host.is_none() {
            spawn_temporary_pin_watchdog(
                &runtime_handle,
                Arc::clone(&host_orchestrator),
                Arc::clone(&current_pin),
                pin_watchdog_cancel.clone(),
            );
        }

        let update_manager = UpdateManager::new(
            layout.root().join("updates"),
            runtime_handle.clone(),
            window_cmd_tx.clone(),
        );
        update_manager.run_startup_maintenance(!isolated_env);

        let initial_host_service_status = if isolated_env {
            HostServiceStatusSnapshot::default()
        } else {
            crate::ui_bridge::probe_host_service_snapshot(service_host.is_some())
        };

        let vault_for_creds = Arc::clone(&vault);
        let rt = Arc::new(Self {
            layout,
            runtime_handle,
            executor,
            isolated_env,
            codec_report: RwLock::new(codec_report),
            hardware_codec_status: Mutex::new(initial_hw_codec_status),
            displays,
            device_repo,
            settings_store,
            vault,
            peer_credentials: Arc::new(crate::peer_credentials::PeerCredentialStore::new(
                vault_for_creds as Arc<dyn nndesk_session_core::ports::storage::SecretVault>,
            )),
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
            service_host,
            account_sync,
            update_manager,
            allow_file_transfer,
            current_pin,
            pin_watchdog_cancel,
            cached_settings,
            settings_save_lock,
            settings_save_queue: Arc::new(Mutex::new(VecDeque::new())),
            unattended_password_lock: Arc::new(tokio::sync::Mutex::new(())),
            cached_driver_report: Mutex::new(initial_driver_report),
            cached_peripheral_drivers: Mutex::new(initial_peripheral_drivers),
            cached_host_service_status: Mutex::new(initial_host_service_status),
            host_service_status_refreshed_at: Mutex::new(Instant::now()),
            cached_devices: RwLock::new(types::AccountDeviceCacheSnapshot::default()),
            devices_data_version: AtomicU64::new(0),
            app_edit_lock: tokio::sync::Mutex::new(()),
            app_resources: Default::default(),
            devices_refreshed_at: Mutex::new(Instant::now()),
            port_forward_owners: Mutex::new(pf_owners),
            active_terminal_devices: Mutex::new(HashSet::new()),
            active_transfer_devices: Mutex::new(HashSet::new()),
            viewer_sessions: Mutex::new(Vec::new()),
            standalone_sessions: Mutex::new(HashMap::new()),
            file_transports: Mutex::new(HashMap::new()),
            file_transport_generation: AtomicU64::new(1),
            window_cmd_tx,
            window_cmd_rx: Mutex::new(Some(window_cmd_rx)),
        });
        rt.account_sync.attach_desktop_runtime(&rt);
        rt.set_cached_devices(raw_initial_devices);
        let cred_store = Arc::clone(&rt.peer_credentials);
        let initial_eps: Vec<EndpointIdentity> = rt
            .cached_devices()
            .into_iter()
            .map(|d| d.endpoint_id)
            .collect();
        if !initial_eps.is_empty() {
            rt.runtime_handle.spawn(async move {
                cred_store
                    .refresh_presence_for_endpoints(&initial_eps)
                    .await;
            });
        }
        Ok(rt)
    }
}
