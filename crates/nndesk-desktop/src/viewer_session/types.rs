//! `LiveViewerSession` 的共享状态类型、回调签名与初始化参数定义。
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::{
    FileTransferService, ViewerConnectRequest,
    ports::{
        system::ClipboardPort,
        transport::{PeerAddress, PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::{DeviceId, DeviceOs, EndpointIdentity, SessionId, StreamProfile};
use nndesk_transport::IrohPeerTransport;
use nndesk_ui::MacKeyMapping;

/// 单会话待消费 `SystemControlAck` 队列上限。
pub(crate) const MAX_PENDING_CONTROL_ACKS: usize = 64;

/// P1-05：最近一次被会话调和接受的已提交呈现迁移归属与 epoch。
///
/// 由 `reconcile_committed_cursor_presentation` 在串行化临界区内记账，
/// 用于拒绝控制到达与帧到达两条异步回调乱序时迟到的旧迁移，
/// 防止旧 epoch 覆盖较新的已调和 profile 结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LastReconciledCursorPresentation {
    pub(crate) connection_generation: u64,
    pub(crate) stream_binding_generation: u64,
    pub(crate) epoch: u64,
}

/// P1-04：用户光标模式请求的完整转换身份基线。
///
/// 仅当已提交迁移的 `(connection_generation, display_id, stream_binding_generation)`
/// 与基线完全一致时，才以 `epoch <= floor.epoch` 拒绝迟到的请求前公告；
/// 新流绑定代次或主显示器切换时旧基线被超越失效，
/// 绝不拿旧绑定的大 epoch 误拒绝新绑定从 1/2 重新计数的回滚调和。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CursorModeRequestFloor {
    pub(crate) connection_generation: u64,
    pub(crate) display_id: u16,
    pub(crate) stream_binding_generation: u64,
    pub(crate) epoch: u64,
}

/// 记录某显示器最近一次已提交迁移的连接与流绑定身份，
/// 供 `remember_profile` 解析活跃主显示器的完整请求基线。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ObservedDisplayBinding {
    pub(crate) connection_generation: u64,
    pub(crate) stream_binding_generation: u64,
}

/// P1-05/P1-04：单锁统一的会话级光标模式调和状态。
///
/// 同一把互斥锁同时保护：
/// - `last_reconciled`：已处理迁移的单调记账（拒绝乱序旧迁移覆盖新调和结果）；
/// - `request_floor`：用户请求 `cursor_mode` 时的完整转换身份基线；
/// - `observed_bindings`：各显示器最近已提交的单调流绑定身份，供记录请求基线时解析。
#[derive(Debug, Default)]
pub(crate) struct CursorModeReconciliationState {
    pub(crate) last_reconciled: Option<LastReconciledCursorPresentation>,
    pub(crate) request_floor: Option<CursorModeRequestFloor>,
    pub(crate) observed_bindings: HashMap<u16, ObservedDisplayBinding>,
}

/// 用户乐观更新 `StreamProfile` 后等待远端权威 `NegotiateStream` 回包的保护窗口（防止 240ms 快照轮询闪回旧值）。
pub(crate) const OPTIMISTIC_PROFILE_GUARD_WINDOW: Duration = Duration::from_millis(1500);

/// 主控端远端静音状态追踪器：在远端拒绝或发送失败时精确回滚至上次权威确认态。
#[derive(Debug, Default)]
pub(crate) struct HostMuteTracker {
    pub(crate) confirmed: bool,
    pub(crate) pending: VecDeque<bool>,
}

/// 读取当前生效跨平台 macOS 修饰键映射的回调类型。
pub type MacKeyMappingReader = Arc<dyn Fn() -> MacKeyMapping + Send + Sync>;

/// 会话传输建链/重连就绪后的通知钩子（用于热替换关联的端口映射隧道底层连接）。
pub type TransportReadyHook =
    Arc<dyn Fn(SessionId, Option<DeviceId>, Arc<dyn PeerTransport>) + Send + Sync>;

/// 收到远端 `HostInfo.host_name` 真实计算机名后的自愈通知钩子。
pub type RemoteHostNameHook = Arc<dyn Fn(EndpointIdentity, Option<DeviceOs>, String) + Send + Sync>;

/// 用户显式调整期望串流配置后的异步持久化钩子（已保存设备落 `devices.default_profile_json`，临时会话落全局兜底）。
pub type DesiredProfilePersistHook = Arc<dyn Fn(Option<DeviceId>, StreamProfile) + Send + Sync>;

/// 重连前按最新云端心跳、mDNS 局域网发现与本地系统服务快照动态刷新目标直连地址与中继提示的回调类型。
pub type PeerAddressRefresher = Arc<dyn Fn(&PeerAddress) -> PeerAddress + Send + Sync>;

pub(crate) type SharedIrohTransportSlot = Arc<Mutex<Option<Arc<IrohPeerTransport>>>>;

/// 创建 `LiveViewerSession` 所需的结构化初始化参数。
pub struct ViewerSessionInit {
    pub device_name: String,
    pub runtime: tokio::runtime::Handle,
    pub endpoint: Arc<dyn TransportEndpoint>,
    pub request: ViewerConnectRequest,
    pub file_transfer: Arc<FileTransferService>,
    pub clipboard: Option<Arc<dyn ClipboardPort>>,
    pub diagnostics_dir: PathBuf,
    pub prefer_hardware_decoder: bool,
    pub enable_audio_playback: bool,
}
