//! 组合根共享传输适配与平台辅助：允许被控端编排器与实时媒体泵共享同一条 `IrohPeerTransport`，
//! 并提供显示器拓扑转换、当前操作系统识别与随机 6 位 PIN 熵源。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use nndesk_application::{
    AppError, BulkChannelKind, ControlMessage, DisplayDescriptor,
    ports::{
        media::DisplayInfo,
        transport::{BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerTransport},
    },
};
use nndesk_domain::{DeviceOs, EndpointIdentity};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};
use nndesk_transport::IrohPeerTransport;

/// 将 `Arc<IrohPeerTransport>` 适配为 `PeerTransport`，使 `HostSessionOrchestrator` 与
/// 组合根的音视频/控制/数据报/批量流泵并发共用同一条 QUIC 连接，不漂移任何冻结契约。
#[derive(Clone)]
pub struct SharedPeerTransport {
    inner: Arc<IrohPeerTransport>,
}

impl SharedPeerTransport {
    /// 包装一条已建立的 `Arc<IrohPeerTransport>`。
    pub fn new(inner: Arc<IrohPeerTransport>) -> Self {
        Self { inner }
    }

    /// 返回内部具象 `Arc<IrohPeerTransport>` 引用，供组合根挂载断链 IDR 回调与采样 ABR 指标。
    pub fn inner(&self) -> &Arc<IrohPeerTransport> {
        &self.inner
    }
}

#[async_trait::async_trait]
impl PeerTransport for SharedPeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }

    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        self.inner.send_control(message).await
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        self.inner.recv_control().await
    }

    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        self.inner.send_datagram(packet).await
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        self.inner.recv_datagram().await
    }

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.inner.send_video_frame(header, payload).await
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        self.inner.recv_video_frame().await
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        self.inner.open_bulk_stream(kind).await
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        self.inner.accept_bulk_stream().await
    }

    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        self.inner.close(reason, deadline).await
    }
}

/// 返回当前运行宿主对应的领域 `DeviceOs`。
pub fn current_device_os() -> DeviceOs {
    #[cfg(target_os = "windows")]
    {
        DeviceOs::Windows
    }
    #[cfg(target_os = "macos")]
    {
        DeviceOs::MacOs
    }
    #[cfg(target_os = "linux")]
    {
        DeviceOs::Linux
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        DeviceOs::Unknown
    }
}

/// 读取密码学安全 8 字节随机熵，供 `HostSessionOrchestrator::rotate_temporary_pin` 生成 6 位 PIN。
pub fn generate_pin_entropy() -> Result<[u8; 8], AppError> {
    let mut entropy = [0u8; 8];
    getrandom::fill(&mut entropy)
        .map_err(|err| AppError::Internal(format!("读取系统随机数熵源失败：{err}")))?;
    Ok(entropy)
}

/// 将采集侧 `DisplayInfo` 转换为协议层 `DisplayDescriptor` 列表；若无物理显示器则返回 1080p 兜底描述。
pub fn display_infos_to_descriptors(infos: &[DisplayInfo]) -> Vec<DisplayDescriptor> {
    if infos.is_empty() {
        return vec![DisplayInfo::default().to_descriptor()];
    }
    infos.iter().map(DisplayInfo::to_descriptor).collect()
}

/// 返回当前单调估算微秒时间戳（基于 `UNIX_EPOCH`），供 Ping/Pong 与端到端延迟采样使用。
pub fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_micros().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// 判断采集或远端断线错误是否属于 Windows 安全桌面（UAC/锁屏/非交互会话 `0x80070005`）权限拒绝。
pub fn is_access_denied_or_uac_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("0x80070005")
        || lower.contains("accessdenied")
        || lower.contains("access_denied")
        || lower.contains("access is denied")
        || lower.contains("uac")
        || reason.contains("拒绝访问")
        || reason.contains("安全桌面")
}

/// 将被控端媒体管线启动错误转换为面向用户的可读中文说明，并在访问拒绝时提示 UAC/系统服务排查路径。
pub fn format_media_start_failure(err: &AppError) -> String {
    let raw = err.to_string();
    if is_access_denied_or_uac_reason(&raw) {
        "被控端屏幕采集被系统拒绝访问（0x80070005）：远端可能正处于 UAC 提权界面、锁屏安全桌面或非交互会话，请切换至交互桌面或启用系统服务模式".to_owned()
    } else {
        format!("被控端媒体管线启动失败：{raw}")
    }
}
