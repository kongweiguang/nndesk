//! NNDesk 桌面端唯一组合根（`DesktopRuntime`）：
//! 统一装配存储、加密身份、账号云同步、Iroh 传输、mDNS 局域网发现、硬件编解码探针、
//! 被控端宿主服务、主控端单连接多屏会话管理器、文件传输追踪器、端口映射与持久化 PTY 池。
//!
//! @author kongweiguang

#[path = "../runtime_bootstrap/mod.rs"]
mod bootstrap;
#[path = "../runtime_hw_codec.rs"]
mod hw_codec;
#[path = "../runtime_lightweight/mod.rs"]
mod lightweight;
#[path = "../service_host_codec.rs"]
pub mod service_host_codec;
#[path = "../runtime_session_address.rs"]
mod session_address;
#[path = "../runtime_sessions/mod.rs"]
mod sessions;
mod start;
mod start_support;
#[path = "../runtime_types/mod.rs"]
mod types;

pub use bootstrap::{LoadedVaultServiceSecrets, load_vault_service_secrets};
pub(crate) use types::PendingSettingsSave;
pub use types::{
    WindowCommand, initialize_lan_advertising, map_ui_assist_auth_mode, primary_local_display_spec,
    resolve_launch_auth_strategy, select_auth_method_for_challenge, should_advertise_lan,
    sync_lan_advertising,
};

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use nndesk_application::{
    DeviceDirectoryService, FileTransferService, HostSessionOrchestrator, PortForwardService,
    TokioTaskExecutor,
    ports::{
        audio::AudioEndpointPort,
        media::DisplayInfo,
        storage::AppSettings,
        system::{HostPowerControlPort, PlatformPermissionPort},
        terminal::PersistentTerminalPort,
        transport::PeerTransport,
    },
};
use nndesk_domain::{DeviceId, EndpointIdentity};
use nndesk_infrastructure::{
    DataDirLayout, DriverHealthReport, EncryptedSecretVault, NodeIdentityStore,
    SqliteDeviceRepository, SystemClipboardPort, SystemVirtualDisplayPort, TomlSettingsStore,
    UdpWakeOnLanPort, UnattendedPasswordStore,
};
use nndesk_media::CodecProbeReport;
use nndesk_transport::{IrohTransportEndpoint, MdnsLanDiscovery};
use nndesk_ui::{HardwareCodecStatusSnapshot, HostServiceStatusSnapshot, PeripheralDriverSnapshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    account_sync::AccountSyncManager, desktop_prefs::DesktopPrefsManager,
    host_service::HostRuntimeService, port_forward_runtime::PortForwardRuntime,
    service_host_client::ServiceHostClient, transfer_manager::TransferManager,
    update_manager::UpdateManager, viewer_session::LiveViewerSession,
};

pub(crate) const VIEWER_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
pub(super) const PIN_WATCHDOG_INTERVAL: Duration = Duration::from_secs(10);

/// 读取操作系统当前区域设置标签（优先 `sys-locale`，缺失或为空白时回退 POSIX `LC_ALL` / `LANG`）。
///
/// 仅返回裁剪后的原始标签，不在此耦合 UI 文案表，由 `nndesk_ui::i18n` 统一解析并回退语言包。
pub fn detect_system_locale_tag() -> Option<String> {
    sys_locale::get_locale()
        .into_iter()
        .chain(std::env::var("LC_ALL").ok())
        .chain(std::env::var("LANG").ok())
        .map(|raw| raw.trim().to_owned())
        .find(|tag| !tag.is_empty())
}

/// 加密 Vault 中持久化无人值守挑战响应密钥的命名键。
pub const UNATTENDED_CHALLENGE_SECRET_VAULT_KEY: &str = "nndesk/unattended/challenge-secret/v1";
/// 系统服务委派模式下桌面端作为独立主控端使用的持久化 Ed25519 种子键名（避免与系统服务复用同一 `EndpointId`）。
pub const VIEWER_IDENTITY_SEED_VAULT_KEY: &str = "nndesk/identity/viewer-ed25519-seed/v1";

/// 未打开远程桌面窗口时按设备缓存的免视频轻量 Plane 0+3 连接句柄。
pub(crate) struct CachedFileTransport {
    pub(crate) generation: u64,
    pub(crate) device_id: DeviceId,
    pub(crate) transport: Arc<dyn PeerTransport>,
    pub(crate) cancel: CancellationToken,
    pub(crate) catalog: Arc<crate::app_catalog::AppCatalog>,
}

/// 桌面端唯一组合根：持有全部六层真实适配实例、共享执行器与活跃主控会话注册表。
pub struct DesktopRuntime {
    pub layout: DataDirLayout,
    pub runtime_handle: tokio::runtime::Handle,
    pub executor: Arc<TokioTaskExecutor>,
    pub(crate) isolated_env: bool,
    pub(crate) codec_report: RwLock<CodecProbeReport>,
    pub(crate) hardware_codec_status: Mutex<HardwareCodecStatusSnapshot>,
    pub displays: Vec<DisplayInfo>,
    pub device_repo: Arc<SqliteDeviceRepository>,
    pub settings_store: Arc<TomlSettingsStore>,
    pub vault: Arc<EncryptedSecretVault>,
    pub peer_credentials: Arc<crate::peer_credentials::PeerCredentialStore>,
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
    pub service_host: Option<Arc<ServiceHostClient>>,
    pub account_sync: Arc<AccountSyncManager>,
    pub update_manager: Arc<UpdateManager>,
    allow_file_transfer: Arc<AtomicBool>,
    pub(crate) current_pin: Arc<Mutex<String>>,
    pub(crate) pin_watchdog_cancel: CancellationToken,
    pub(super) cached_settings: Arc<Mutex<AppSettings>>,
    /// 串行化 GUI 与后台设置持久化，避免并发 `save_if_revision_matches` 乱序竞态与假冲突。
    pub(super) settings_save_lock: Arc<tokio::sync::Mutex<()>>,
    /// 按提交顺序保存待落盘草稿的 FIFO 队列，确保连续修改按提交先后逐修订落盘。
    pub(super) settings_save_queue: Arc<Mutex<VecDeque<types::PendingSettingsSave>>>,
    /// 串行化无人值守密码写入/清除与关联模式偏好更新，防止并发回执覆盖与状态撕裂。
    pub(crate) unattended_password_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) cached_driver_report: Mutex<Option<DriverHealthReport>>,
    pub(crate) cached_peripheral_drivers: Mutex<PeripheralDriverSnapshot>,
    pub(crate) cached_host_service_status: Mutex<HostServiceStatusSnapshot>,
    pub(crate) host_service_status_refreshed_at: Mutex<Instant>,
    pub(crate) cached_devices: RwLock<types::AccountDeviceCacheSnapshot>,
    /// 设备数据修订号：每次权威设备变更提交后单调递增，供后台读取拒绝过期快照。
    pub(crate) devices_data_version: AtomicU64,
    pub(crate) app_edit_lock: tokio::sync::Mutex<()>,
    pub(crate) app_resources: crate::app_catalog::AppResources,
    pub(crate) devices_refreshed_at: Mutex<Instant>,
    pub(crate) port_forward_owners: Mutex<HashMap<Uuid, DeviceId>>,
    pub(crate) active_terminal_devices: Mutex<HashSet<DeviceId>>,
    pub(crate) active_transfer_devices: Mutex<HashSet<DeviceId>>,
    pub(crate) viewer_sessions: Mutex<Vec<Arc<LiveViewerSession>>>,
    pub(crate) standalone_sessions:
        Mutex<HashMap<DeviceId, Arc<crate::standalone_viewer::Session>>>,
    pub(crate) file_transports: Mutex<HashMap<EndpointIdentity, CachedFileTransport>>,
    pub(crate) file_transport_generation: AtomicU64,
    pub(crate) window_cmd_tx: Sender<WindowCommand>,
    pub(super) window_cmd_rx: Mutex<Option<Receiver<WindowCommand>>>,
}
