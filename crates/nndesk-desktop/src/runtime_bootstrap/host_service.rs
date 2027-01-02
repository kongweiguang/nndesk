//! 被控端 `HostRuntimeService` 装配与服务接管补丁构造（`runtime::bootstrap` 子模块）。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crossbeam_channel::Sender;
use nndesk_application::{
    FileTransferService, HostSessionOrchestrator,
    ports::{
        audio::AudioEndpointPort,
        media::DisplayInfo,
        storage::AppSettings,
        system::{ClipboardPort, HostPowerControlPort},
        terminal::PersistentTerminalPort,
    },
};
use nndesk_infrastructure::{
    EncryptedSecretVault, HostServiceConfigPatch, SystemClipboardPort, SystemVirtualDisplayPort,
    create_sleep_inhibitor,
};
use nndesk_media::CaptureFactory;
use nndesk_transport::IrohTransportEndpoint;

use super::super::WindowCommand;
use super::{load_vault_service_secrets, resolve_startup_assist_auth_mode};
use crate::{
    desktop_prefs::DesktopPrefsManager,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    service_host_client::map_ui_auth_mode_to_dto,
};

/// 组装被控端宿主依赖并按委派状态启动 `HostRuntimeService`（同步注入 `window_cmd_tx` 以支持远程一键提权后无缝重启切入服务托管）。
pub(in crate::runtime) struct HostServiceStartParams {
    pub(in crate::runtime) config_root: std::path::PathBuf,
    pub(in crate::runtime) virtual_display: Arc<SystemVirtualDisplayPort>,
    pub(in crate::runtime) viewport_fit_controller:
        Arc<nndesk_infrastructure::HostViewportFitController>,
    pub(in crate::runtime) runtime_handle: tokio::runtime::Handle,
    pub(in crate::runtime) loopback_only: bool,
    pub(in crate::runtime) isolated_env: bool,
    pub(in crate::runtime) use_acceptance_capturer: bool,
    pub(in crate::runtime) is_service_delegated: bool,
    pub(in crate::runtime) preferred_virtual_audio: Option<String>,
    pub(in crate::runtime) endpoint: Arc<IrohTransportEndpoint>,
    pub(in crate::runtime) host_orchestrator: Arc<HostSessionOrchestrator>,
    pub(in crate::runtime) file_transfer: Arc<FileTransferService>,
    pub(in crate::runtime) clipboard: Arc<SystemClipboardPort>,
    pub(in crate::runtime) power_control: Arc<dyn HostPowerControlPort>,
    pub(in crate::runtime) audio_endpoint: Arc<dyn AudioEndpointPort>,
    pub(in crate::runtime) terminal_port: Arc<dyn PersistentTerminalPort>,
    pub(in crate::runtime) prefs: Arc<DesktopPrefsManager>,
    pub(in crate::runtime) vault: Arc<EncryptedSecretVault>,
    pub(in crate::runtime) cached_settings: Arc<Mutex<AppSettings>>,
    pub(in crate::runtime) displays: Vec<DisplayInfo>,
    pub(in crate::runtime) allow_file_transfer: Arc<AtomicBool>,
    pub(in crate::runtime) window_cmd_tx: Sender<WindowCommand>,
}

/// 根据 `HostServiceStartParams` 构建 `HostRuntimeDeps` 并启动内嵌或静默被控服务，在非委派生产态绑定文件拖放落点解析器。
pub(in crate::runtime) fn build_and_start_host_service(
    params: HostServiceStartParams,
) -> Arc<HostRuntimeService> {
    let sys_clip = Arc::clone(&params.clipboard);
    if !params.isolated_env {
        nndesk_infrastructure::bind_privacy_virtual_display_port(Some(Arc::clone(
            &params.virtual_display,
        )));
    }
    let clip_port: Option<Arc<dyn ClipboardPort>> = Some(params.clipboard);
    let prefs_for_adopt = Arc::clone(&params.prefs);
    let vault_for_adopt = Arc::clone(&params.vault);
    let settings_for_adopt = Arc::clone(&params.cached_settings);
    let allow_ft_for_adopt = Arc::clone(&params.allow_file_transfer);

    // 复用调用方已装配的唯一电源控制适配器，避免临时 `SystemControlAdapter::system()`
    // 覆盖全局 `Ctrl+Alt+P` 紧急退出回调指向被丢弃实例。
    let mut host_deps = HostRuntimeDeps::production_with_power_control(
        params.endpoint,
        params.host_orchestrator,
        params.file_transfer,
        clip_port,
        params.displays.clone(),
        params.prefs.resolve_download_dir(),
        params.power_control,
    );
    host_deps.audio_endpoint = (!params.loopback_only).then_some(params.audio_endpoint);
    host_deps.terminal_port = Some(params.terminal_port);
    host_deps.sleep_inhibitor = (!params.loopback_only).then(create_sleep_inhibitor);
    let prefs_for_dir = params.prefs;
    host_deps.download_dir_resolver = Arc::new(move || prefs_for_dir.resolve_download_dir());
    host_deps.allow_file_transfer = params.allow_file_transfer;
    host_deps.apply_acceptance_capturer_fallback(params.use_acceptance_capturer);
    let tx_for_service = params.window_cmd_tx.clone();
    let tx_host_state = params.window_cmd_tx;
    host_deps.on_sessions_changed = Some(Arc::new(move || {
        let _ = tx_host_state.send(WindowCommand::SyncIncomingHostState);
    }));

    let host_service = if params.is_service_delegated {
        HostRuntimeService::start_inactive(host_deps)
    } else {
        let svc = HostRuntimeService::start(&params.runtime_handle, host_deps);
        svc.set_preferred_virtual_mic(params.preferred_virtual_audio);
        svc
    };
    host_service.set_config_root(params.config_root);
    let initial_custom_relay_cap = params
        .cached_settings
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .custom_relay_cap_bitrate_kbps;
    host_service.set_custom_relay_cap_bitrate_kbps(initial_custom_relay_cap);
    host_service.set_system_virtual_display(params.virtual_display);
    host_service.set_viewport_fit_controller(params.viewport_fit_controller);
    host_service.set_system_clipboard(sys_clip);
    host_service.set_window_command_sender(tx_for_service);
    host_service.set_service_adopt_patch_builder(Arc::new(move || {
        let prefs = Arc::clone(&prefs_for_adopt);
        let vault = Arc::clone(&vault_for_adopt);
        let cached_settings = Arc::clone(&settings_for_adopt);
        let allow_ft = Arc::clone(&allow_ft_for_adopt);
        Box::pin(async move {
            let ui_prefs = prefs.ui_preferences();
            // 服务接管补丁必须读取已确认落盘基线而非 GUI 乐观缓存，
            // 防止尚未提交或即将失败的草稿把自定义中继上限/设备名/策略提前泄漏给系统服务。
            let confirmed =
                super::super::types::last_confirmed_settings_for_cache(&cached_settings);
            let loaded_secrets = load_vault_service_secrets(vault.as_ref()).await;
            let startup_auth_mode = resolve_startup_assist_auth_mode(
                prefs.has_explicit_assist_auth_mode(),
                ui_prefs.assist_auth_mode,
                confirmed.access_policy.allow_unattended,
                loaded_secrets.unattended_secret.is_some(),
            );

            HostServiceConfigPatch {
                device_name: Some(confirmed.device_name),
                relay_policy: Some(confirmed.relay_policy),
                custom_relay_cap_bitrate_kbps: Some(confirmed.custom_relay_cap_bitrate_kbps),
                access_policy: Some(confirmed.access_policy),
                enable_lan_discovery: Some(confirmed.enable_lan_discovery),
                assist_auth_mode: Some(map_ui_auth_mode_to_dto(startup_auth_mode)),
                allow_file_transfer: Some(allow_ft.load(Ordering::Relaxed)),
                allow_same_account: Some(ui_prefs.allow_same_account_control),
                unattended_secret_b64: loaded_secrets.unattended_secret_patch,
                account_session_json: loaded_secrets.account_session_patch,
                preferred_virtual_display: nndesk_infrastructure::PatchValue::from_clearable(
                    ui_prefs.preferred_virtual_display_driver.clone(),
                ),
                preferred_virtual_audio: nndesk_infrastructure::PatchValue::from_clearable(
                    ui_prefs.preferred_virtual_audio_driver.clone(),
                ),
                hardware_codec_enabled: Some(ui_prefs.hardware_codec_enabled),
                keep_virtual_displays_on_disconnect: Some(
                    ui_prefs.keep_virtual_displays_on_disconnect,
                ),
                config_revision: None,
            }
        })
    }));

    if !params.isolated_env && !params.is_service_delegated {
        let fallback_displays = params.displays;
        host_service.set_drop_target_resolver(Arc::new(
            move |display_id, x_norm, y_norm, fallback_dir| {
                let live_displays = CaptureFactory::enumerate_displays()
                    .ok()
                    .filter(|list| !list.is_empty())
                    .unwrap_or_else(|| fallback_displays.clone());
                if let Some((screen_x, screen_y)) =
                    nndesk_infrastructure::normalized_drop_to_screen_point(
                        &live_displays,
                        display_id,
                        x_norm,
                        y_norm,
                    )
                {
                    nndesk_infrastructure::resolve_drop_target_dir_at_point(
                        screen_x,
                        screen_y,
                        fallback_dir,
                    )
                } else {
                    nndesk_infrastructure::resolve_system_default_drop_dir(fallback_dir)
                }
            },
        ));
    }
    host_service
}
