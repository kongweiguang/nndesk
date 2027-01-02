//! 无头被控端单会话四平面任务泵总装入口。
//!
//! @author kongweiguang

#[path = "../session_standalone_app.rs"]
pub mod app;
#[path = "../standalone_clipboard_bulk.rs"]
pub mod clip_bulk;
#[path = "../session_pumps_fatal.rs"]
pub mod fatal;
#[path = "../session_pumps_media/mod.rs"]
mod media;
#[path = "../session_pumps_running.rs"]
mod running;
#[path = "../host_cursor/mod.rs"]
pub mod session_cursor;
#[path = "../session_pumps_subordinate/mod.rs"]
pub(crate) mod subordinate;

mod media_init;
mod spawn;

pub use fatal::spawn_host_media_fatal_watcher;
#[cfg(test)]
pub(crate) use media::{
    AbrExhaustedSettlement, AbrSwitchConfirmArgs, PendingRecoveryNegotiation,
    RuntimeDisplayRecoveryReconcileArgs, apply_abr_exhausted_settlement,
    run_locked_abr_display_switch_confirm, run_locked_abr_display_switch_confirmed,
    run_locked_abr_display_switch_exhausted, run_locked_runtime_display_recovery_reconcile,
};
pub use media::{build_negotiated_abr_controller, build_negotiated_stream_profile};
pub(crate) use media::{
    build_still_refinement_link_probe, prepare_host_media_encoder,
    spawn_prepared_host_media_runner, spawn_runner_bridges, start_host_media_runner_with_meta,
};
pub use running::{
    PublishedPeerCapabilitiesState, RunningHostSession, run_video_capabilities_publisher,
};
pub(crate) use spawn::spawn_session_pumps_with_loopback;
pub(crate) use subordinate::{SubscribeDisplayRequest, SyncSubordinatesRequest};

use std::{path::PathBuf, sync::Arc};

use nndesk_application::{
    AppError, FileTransferService, HostSessionOrchestrator, HostSessionRecord,
    ports::{
        media::{DisplayInfo, InputInjector, ScreenCapturer},
        system::HostPowerControlPort,
    },
};
use nndesk_domain::StreamProfile;
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_media::FrameBufferPool;
use nndesk_transport::{IrohPeerTransport, RelayCapPolicy};
use tokio_util::sync::CancellationToken;

use crate::terminal_ipc::RemoteTerminalBackend;

/// 允许测试注入观测型屏幕采集器工厂。
pub type CapturerFactoryFn =
    Arc<dyn Fn(u16, FrameBufferPool) -> Result<Box<dyn ScreenCapturer>, AppError> + Send + Sync>;

/// 允许测试注入观测型输入注入器工厂。
pub type InjectorFactoryFn =
    Arc<dyn Fn(Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> + Send + Sync>;

/// 单会话四平面媒体与控制泵共享依赖上下文。
#[derive(Clone)]
pub struct SessionPumpDeps {
    pub config_root: Option<PathBuf>,
    pub is_system_service: bool,
    /// 当前无头宿主进程是否真实具备 `SYSTEM` 或 `uiAccess=true` 高权限输入注入能力。
    pub has_elevated_input_privilege: bool,
    pub viewport_fit: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<SystemClipboardPort>>,
    pub system_control: Arc<dyn HostPowerControlPort>,
    pub audio_endpoint: Option<Arc<dyn nndesk_application::AudioEndpointPort>>,
    pub preferred_virtual_mic: Arc<std::sync::RwLock<Option<String>>>,
    pub terminal_backend: RemoteTerminalBackend,
    pub default_profile: StreamProfile,
    pub displays: Vec<DisplayInfo>,
    pub displays_override: Option<Vec<DisplayInfo>>,
    pub download_dir: PathBuf,
    pub allow_file_transfer: bool,
    pub prefer_hardware_encoder: bool,
    pub prefer_vram_zero_copy: bool,
    pub enable_audio_capture: bool,
    pub capturer_factory: CapturerFactoryFn,
    pub injector_factory: InjectorFactoryFn,
    /// 可选编码器候选构造覆盖，用于确定性故障注入回归测试。
    pub encoder_override: Option<nndesk_media::EncoderSelectionOverride>,
    /// 实时解析宿主当前生效的中继码率上限策略（动态叠加 `endpoint.relay_policy()` 与配置上限）。
    pub relay_cap_policy_provider: Arc<dyn Fn() -> RelayCapPolicy + Send + Sync>,
}

/// 为通过鉴权的单条入站连接拉起受管任务（自动识别 `supported_codecs.is_empty()` 免视频轻量会话）。
/// 主副屏共用连接配置并由共享预算分配器驱动；应用连接不隐式拉起桌面视频、全局输入或批量工具。
pub async fn spawn_session_pumps(
    deps: &SessionPumpDeps,
    parent_cancel: &CancellationToken,
    record: HostSessionRecord,
    peer: Arc<IrohPeerTransport>,
) -> Result<RunningHostSession, AppError> {
    spawn_session_pumps_with_loopback(deps, parent_cancel, record, peer, false).await
}
