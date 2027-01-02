//! 无头被控端完整运行组合根（`HeadlessHostRuntime`）。
//!
//! @author kongweiguang

#[path = "../headless_host_config.rs"]
mod config;
#[path = "../headless_host_sessions/mod.rs"]
mod sessions;
mod startup;
mod startup_deps;

pub use config::{
    CodecProbeOverride, HeadlessHostConfig, detect_host_platform_capabilities,
    resolve_assist_auth_mode,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, RwLock as StdRwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, AudioEndpointPort, HostSessionOrchestrator,
    ports::{
        media::VirtualDisplayPort,
        storage::AppSettings,
        system::{HostPowerControlPort, SleepInhibitPort},
        transport::LanDiscovery,
    },
};
use nndesk_domain::SessionId;
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, HostHardwareCodecDto, NodeIdentityStore,
    SqliteDeviceRepository, SystemVirtualDisplayPort, TomlSettingsStore, UnattendedPasswordStore,
};
use nndesk_transport::{IrohTransportEndpoint, MdnsLanDiscovery, VideoDisplayBackpressureHub};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{
    cloud_sync::HostCloudSyncManager,
    host_prefs::HostRuntimePrefs,
    session_pumps::{RunningHostSession, SessionPumpDeps},
    shared_peer::current_device_os,
};

pub(super) const SESSION_RECLAIM_TIMEOUT: Duration = Duration::from_secs(3);

/// 加密 Vault 中持久化无人值守挑战响应密钥的命名键。
pub const UNATTENDED_CHALLENGE_SECRET_VAULT_KEY: &str = "nndesk/unattended/challenge-secret/v1";

/// 无头服务仅在发现开关与外部接入开关同时开启时广播；发现开关同时门控广播，关闭时只停广播并保留被动会话。
pub const fn should_advertise_lan(enable_lan_discovery: bool, allow_incoming: bool) -> bool {
    enable_lan_discovery && allow_incoming
}

/// 冷启动复用 `attach_to_transport` 已建立的被动会话，仅在策略允许时开启广播，禁止广播时不重复建会话。
pub async fn initialize_lan_advertising(
    discovery: &dyn LanDiscovery,
    settings: &AppSettings,
) -> Result<(), AppError> {
    if !should_advertise_lan(
        settings.enable_lan_discovery,
        settings.access_policy.allow_incoming,
    ) {
        return Ok(());
    }
    discovery
        .start_advertising(&settings.device_name, current_device_os())
        .await
}

/// 统一 IPC 热更新的广播动作，并显式返回失败供调用方记录。
pub async fn sync_lan_advertising(
    discovery: &dyn LanDiscovery,
    device_name: &str,
    enable_lan_discovery: bool,
    allow_incoming: bool,
) -> Result<(), AppError> {
    if should_advertise_lan(enable_lan_discovery, allow_incoming) {
        discovery
            .start_advertising(device_name, current_device_os())
            .await
    } else {
        discovery.stop_advertising().await
    }
}

/// 生产级无头被控端运行实例。
pub struct HeadlessHostRuntime {
    pub(crate) layout: DataDirLayout,
    pub(crate) device_repo: Arc<SqliteDeviceRepository>,
    pub(crate) settings_store: Arc<TomlSettingsStore>,
    pub(crate) vault: Arc<EncryptedSecretVault>,
    pub(crate) identity_store: NodeIdentityStore,
    pub(crate) password_store: UnattendedPasswordStore,
    pub(crate) virtual_display: Arc<dyn VirtualDisplayPort>,
    pub(crate) system_virtual_display: Option<Arc<SystemVirtualDisplayPort>>,
    pub(super) headless_display: crate::headless_display_guard::HeadlessDisplayGuard,
    pub(super) video_backpressure_hub: Arc<VideoDisplayBackpressureHub>,
    audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub(super) sleep_inhibitor: Option<Arc<dyn SleepInhibitPort>>,
    pub(super) system_control: Arc<dyn HostPowerControlPort>,
    pub(crate) endpoint: Arc<IrohTransportEndpoint>,
    pub(crate) lan_discovery: Option<Arc<MdnsLanDiscovery>>,
    pub(crate) orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) cloud_sync: Option<Arc<HostCloudSyncManager>>,
    pub(crate) loopback_only: bool,
    pub(crate) allow_file_transfer: Arc<AtomicBool>,
    /// 运行期共享的自建私有中继码率上限（kbps），仅在 `settings.toml` 成功落盘后发布更新。
    pub(crate) custom_relay_cap_bitrate_kbps: Arc<AtomicU32>,
    pub(crate) prefer_hardware_encoder: Arc<AtomicBool>,
    /// 硬编偏好单调代次；探测仅在捕获代次仍当前时允许发布任何运行态。
    pub(crate) codec_pref_generation: AtomicU64,
    /// 启动配置原始硬件编码偏好（不随运行期临时回退变化，供重测时防止误启用）。
    pub(crate) configured_prefer_hardware_encoder: bool,
    /// 最近一次权威探测/热切换发布的硬件编解码状态缓存，供 `GetSnapshot` 0ms 非阻塞克隆。
    pub(crate) hardware_codec_status: Arc<StdRwLock<HostHardwareCodecDto>>,
    /// 串行化控制面配置事务（`validate_request -> 持久化/运行时应用 -> confirm_applied`），
    /// 故意与 `codec_mutation_lock` 分离，避免 15s 后台硬编探测阻塞 2s 超时的配置同步。
    pub(crate) config_tx_lock: Arc<AsyncMutex<()>>,
    /// 串行化全部配置/运行时偏好写入与硬件编解码重测，避免并发修改互相覆盖状态、偏好快照或临时文件。
    pub(crate) codec_mutation_lock: Arc<AsyncMutex<()>>,
    /// 记录当前已派发但尚未释放 `codec_mutation_lock` 的后台硬编探测数量，配合条件唤醒消除控制面微竞态。
    pub(crate) codec_probe_inflight: AtomicU64,
    pub(crate) codec_probe_settled: tokio::sync::Notify,
    pub(crate) codec_probe_override: Option<CodecProbeOverride>,
    pub(crate) preferred_virtual_mic: Arc<StdRwLock<Option<String>>>,
    pub(crate) runtime_prefs: std::sync::Mutex<HostRuntimePrefs>,
    pump_deps: SessionPumpDeps,
    pub(crate) initial_pin: String,
    pub(crate) unattended_secret_loaded: bool,
    pub(super) cancel: CancellationToken,
    accept_task: AsyncMutex<Option<JoinHandle<()>>>,
    pub(crate) active_sessions: Arc<AsyncMutex<HashMap<SessionId, RunningHostSession>>>,
    /// 桌面视频会话媒体拆建互斥门：串行化旧桌面会话回收（含采集线程 join 与 DXGI 释放）
    /// 与新桌面会话建泵插入，不阻塞免视频轻量工具会话。
    pub(super) desktop_media_gate: Arc<AsyncMutex<()>>,
    /// 已接纳但仍在握手或首帧验证启动阶段的连接处理任务队列；停机时先收束再清空会话。
    pub(super) accepted_tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
    /// 已派发的异步会话回收任务队列；停机时在清空会话后、`shutdown_all` 前有界等待收束。
    pub(super) reclaim_tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
    pub(super) shutdown_completed: AtomicBool,
}

/// 在无头宿主组合根启动前安装共享 `WinSendInputWorker` 作为物理输入锁执行器。
#[cfg(windows)]
pub(crate) fn ensure_physical_input_executor_installed() -> Result<(), AppError> {
    let worker = nndesk_media::shared_win_sendinput_worker();
    nndesk_infrastructure::install_global_physical_input_executor(worker).map_err(AppError::from)
}

#[cfg(not(windows))]
pub(crate) fn ensure_physical_input_executor_installed() -> Result<(), AppError> {
    Ok(())
}

impl HeadlessHostRuntime {
    /// 读取主机当前原始硬编准入标记，不与全局护盾返回值混淆，供诊断和并发回归使用。
    pub fn prefer_hardware_encoder(&self) -> bool {
        self.prefer_hardware_encoder
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 读取运行期生效的自建私有中继码率上限（kbps），供控制面与回归测试观测热发布结果。
    pub fn custom_relay_cap_bitrate_kbps(&self) -> u32 {
        self.custom_relay_cap_bitrate_kbps
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// 等待当前编解码变更及发布完成；不持有锁返回，适用诊断与确定性并发测试。
    pub async fn wait_for_codec_mutation_idle(&self) {
        let _guard = self.codec_mutation_lock.lock().await;
    }

    /// 返回启动配置中的原始硬件编码偏好（用于重测时约束显式关闭硬编的主机）。
    pub fn configured_prefer_hardware_encoder(&self) -> bool {
        self.configured_prefer_hardware_encoder
    }

    /// 返回启动配置中的原始显存零拷贝偏好（不因运行期硬件回退而丢失）。
    pub fn configured_prefer_vram_zero_copy(&self) -> bool {
        self.pump_deps.prefer_vram_zero_copy
    }

    /// 判断是否配置了测试/诊断用编码器候选覆盖（用于保持既有权能判定兼容）。
    pub(crate) fn has_encoder_override(&self) -> bool {
        self.pump_deps.encoder_override.is_some()
    }

    /// 计算下一条入站会话实际生效的硬件编码偏好：运行期探测结果再叠加全局护盾门控。
    pub fn effective_session_prefer_hardware_encoder(&self) -> bool {
        self.prefer_hardware_encoder
            .load(std::sync::atomic::Ordering::Relaxed)
            && nndesk_media::is_hardware_codec_allowed()
    }

    /// 计算下一条入站会话实际生效的显存零拷贝偏好：动态叠加运行期硬件编码可用态。
    pub fn effective_session_prefer_vram_zero_copy(&self) -> bool {
        self.pump_deps.prefer_vram_zero_copy && self.effective_session_prefer_hardware_encoder()
    }
}
