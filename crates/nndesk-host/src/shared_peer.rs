//! 无头被控端共享传输适配器、主机 OS 识别、随机熵源与显示器拓扑转换工具。
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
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

type BoxedPeerFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 将 `Arc<IrohPeerTransport>` 包装为 `PeerTransport`，使编排器与四平面泵安全共享同一 QUIC 连接。
#[derive(Clone)]
pub struct SharedPeerTransport {
    inner: Arc<IrohPeerTransport>,
}

impl SharedPeerTransport {
    /// 包装一条已建立的 `Arc<IrohPeerTransport>`。
    pub fn new(inner: Arc<IrohPeerTransport>) -> Self {
        Self { inner }
    }

    /// 返回内部具象 `Arc<IrohPeerTransport>` 引用，供无头宿主挂载断链 IDR 回调与采样 ABR 指标。
    pub fn inner(&self) -> &Arc<IrohPeerTransport> {
        &self.inner
    }
}

impl PeerTransport for SharedPeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }

    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }

    fn send_control<'life0, 'life1, 'async_trait>(
        &'life0 self,
        message: &'life1 ControlMessage,
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.send_control(message).await })
    }

    fn recv_control<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<'async_trait, Result<Option<ControlMessage>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.recv_control().await })
    }

    fn send_datagram<'life0, 'life1, 'async_trait>(
        &'life0 self,
        packet: &'life1 DatagramPacket,
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.send_datagram(packet).await })
    }

    fn recv_datagram<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<'async_trait, Result<Option<DatagramPacket>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.recv_datagram().await })
    }

    fn send_video_frame<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        header: &'life1 VideoFrameHeader,
        payload: &'life2 [u8],
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.send_video_frame(header, payload).await })
    }

    fn recv_video_frame<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<'async_trait, Result<Option<IncomingVideoFrame>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.recv_video_frame().await })
    }

    fn open_bulk_stream<'life0, 'async_trait>(
        &'life0 self,
        kind: BulkChannelKind,
    ) -> BoxedPeerFuture<'async_trait, Result<Box<dyn BulkStream>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.open_bulk_stream(kind).await })
    }

    fn accept_bulk_stream<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<
        'async_trait,
        Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError>,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.accept_bulk_stream().await })
    }

    fn close<'life0, 'life1, 'async_trait>(
        &'life0 self,
        reason: &'life1 str,
        deadline: Instant,
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.close(reason, deadline).await })
    }
}

/// 返回当前宿主机操作系统分类。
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

/// 从操作系统密码学随机源读取 8 字节熵，用于签发 6 位临时协助 PIN。
pub fn generate_pin_entropy() -> Result<[u8; 8], AppError> {
    let mut entropy = [0u8; 8];
    getrandom::fill(&mut entropy)
        .map_err(|err| AppError::Internal(format!("读取系统随机数熵源失败：{err}")))?;
    Ok(entropy)
}

/// 将采集侧 `DisplayInfo` 转换为协议层 `DisplayDescriptor`；无物理显示器时提供 1080p 兜底描述。
pub fn display_infos_to_descriptors(infos: &[DisplayInfo]) -> Vec<DisplayDescriptor> {
    if infos.is_empty() {
        return vec![DisplayInfo::default().to_descriptor()];
    }
    infos.iter().map(DisplayInfo::to_descriptor).collect()
}

/// 返回当前单调估算微秒时间戳（基于 `UNIX_EPOCH`），用于 Ping/Pong 往返测距。
pub fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_micros().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}
