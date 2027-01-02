//! 主控端会话编排器公共请求/快照类型与内部运行态容器。
//!
//! @author kongweiguang

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use nndesk_domain::{
    AccessMode, DeviceId, DeviceOs, EndpointIdentity, RemoteSession, SessionGeneration, SessionId,
    SessionPhase, StreamProfile, TelemetrySnapshot,
};
use nndesk_protocol::{
    AuthMethod, CodecCapabilities, DisplayDescriptor, HostPlatformCapabilities,
    HostVideoCapabilities, PeerCapabilitiesExtInfo, SessionTakeoverConflict, StreamNegotiation,
};

use crate::ports::transport::{PeerAddress, PeerTransport};

/// 旧连接释放修饰键与有界回收的独立微超时（200ms），严禁耗尽外层 10s 重连握手或关闭总预算。
pub const OLD_TRANSPORT_MICRO_TIMEOUT: Duration = Duration::from_millis(200);

/// 建链握手期可选的扩展控制参数（保持 `ViewerConnectRequest` 现有调用方零破坏）。
#[derive(Clone, Debug, Default)]
pub struct ViewerConnectOptions {
    /// 用户在收到新版被控端 `SessionTakeoverConflict { takeover_allowed: true }` 后显式确认接管时置 `true`，
    /// 仅在该显式接管重试路径上发送 `SessionTakeoverRequest`（常规建链绝不发额外扩展帧，100% 兼容 `<= v0.1.51` 被控端）。
    pub force_takeover: bool,
}

/// 发起主控端远程桌面连接所需的完整请求参数。
#[derive(Clone, Debug)]
pub struct ViewerConnectRequest {
    pub target: PeerAddress,
    pub device_id: Option<DeviceId>,
    pub access_mode: AccessMode,
    pub profile: StreamProfile,
    pub auth_method: AuthMethod,
    pub credential: Vec<u8>,
    pub capabilities: CodecCapabilities,
    pub client_name: String,
    pub client_os: DeviceOs,
}

/// 面向 UI 渲染层的只读会话快照，避免 UI 直接锁住领域状态机或接触传输句柄。
#[derive(Clone, Debug)]
pub struct ViewerSessionSnapshot {
    pub session_id: SessionId,
    pub generation: SessionGeneration,
    pub phase: SessionPhase,
    pub target_endpoint: EndpointIdentity,
    pub access_mode: AccessMode,
    pub profile: StreamProfile,
    pub negotiated: Option<StreamNegotiation>,
    /// 单调递增的本地协商修订号：仅在初始握手或运行期 `NegotiateStream` 提交时递增，供 UI 区分新旧协商结果。
    pub negotiation_revision: u64,
    /// 本机控制端当前会话能力声明是否包含 HEVC 解码支持（仅本地状态，不改变协议线格式）。
    pub local_supports_hevc: bool,
    /// 本机控制端当前会话能力声明是否包含锐利 4:4:4 解码支持。
    pub local_supports_yuv444: bool,
    /// 本机控制端当前会话能力声明是否包含 10-bit HDR 解码支持。
    pub local_supports_hdr10: bool,
    pub displays: Vec<DisplayDescriptor>,
    pub active_display_id: Option<u16>,
    pub subscribed_displays: Vec<u16>,
    pub force_relay: bool,
    pub remote_os: Option<DeviceOs>,
    pub remote_host_name: Option<String>,
    pub remote_capabilities: Option<HostPlatformCapabilities>,
    /// 被控端经 `PeerCapabilitiesExt` 动态通告的视频编码能力（旧版未携带哨兵位时为 `None`）。
    pub remote_video_capabilities: Option<HostVideoCapabilities>,
    pub telemetry: TelemetrySnapshot,
    pub last_error: Option<String>,
}

/// 编排器内部受互斥锁保护的会话运行态。
pub(crate) struct ViewerRuntimeState {
    pub session: RemoteSession,
    pub transport: Option<Arc<dyn PeerTransport>>,
    pub negotiated: Option<StreamNegotiation>,
    pub negotiation_revision: u64,
    pub local_supports_hevc: bool,
    pub local_supports_yuv444: bool,
    pub local_supports_hdr10: bool,
    pub displays: Vec<DisplayDescriptor>,
    pub active_display_id: Option<u16>,
    pub subscribed_displays: BTreeSet<u16>,
    pub force_relay: bool,
    pub remote_os: Option<DeviceOs>,
    pub remote_host_name: Option<String>,
    pub remote_capabilities: Option<HostPlatformCapabilities>,
    pub remote_capabilities_ext: Option<PeerCapabilitiesExtInfo>,
    pub last_takeover_conflict: Option<SessionTakeoverConflict>,
}
