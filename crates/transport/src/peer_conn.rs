//! 静态分派具象传输连接封装 `PeerConn` 与零跳零分配 Datagram 热路径。
//!
//! 设计原因与取舍（对应 P3 / P4）：
//! - 在 Wave 2 移除 `nndesk-application` 的 `#[async_trait] PeerTransport` 之前，
//!   本模块提供向后兼容的静态分派 `PeerConn` 枚举，直接转发至 `IrohPeerTransport`
//!   与 `BytesMutSlabPool`，避免每包 `Box<dyn Future>` 堆分配与跨线程任务唤醒；
//! - `try_send_datagram_inline(&[u8])` 绕过 Tokio 调度器与互斥锁，直接在当前线程栈/Slab
//!   将小包送入活跃 QUIC 连接发送队列（适配 1000Hz 键鼠直通）。
//!
//! @author kongweiguang

use std::sync::Arc;

use bytes::Bytes;
use nndesk_application::AppError;
use nndesk_protocol::{ControlMessage, DatagramPacket, VideoFrameHeader};

use crate::{multiplexer::IrohPeerTransport, quic_adapter::QuicConn};

/// 静态分派传输连接句柄（当前承载 `IrohPeerTransport`，Wave 2 可无缝扩展 `WebRtc` / `Sim` 变体）。
#[derive(Clone)]
pub enum PeerConn {
    Quic(Arc<IrohPeerTransport>),
}

impl PeerConn {
    /// 由已建立的四平面 `IrohPeerTransport` 构造静态分派句柄。
    #[inline]
    pub fn from_iroh(peer: Arc<IrohPeerTransport>) -> Self {
        Self::Quic(peer)
    }

    /// 获取底层 `IrohPeerTransport` 引用。
    #[inline]
    pub fn as_iroh(&self) -> &Arc<IrohPeerTransport> {
        match self {
            Self::Quic(peer) => peer,
        }
    }

    /// 同步零跳发送已编码原始 Datagram 切片（无 Tokio 异步调度、无 `Box<dyn Future>`）。
    ///
    /// 若当前处于直连 sidecar 且直连刚关闭，自动回退主连接重试一次。
    #[inline]
    pub fn try_send_datagram_inline(&self, encoded: &[u8]) -> Result<(), AppError> {
        match self {
            Self::Quic(peer) => peer.try_send_datagram_inline(encoded),
        }
    }

    /// 零拷贝发送持有 `Bytes` 所有权的 Datagram。
    #[inline]
    pub fn try_send_datagram_bytes(&self, bytes: Bytes) -> Result<(), AppError> {
        match self {
            Self::Quic(peer) => peer.try_send_datagram_bytes(bytes),
        }
    }

    /// 零拷贝入队持有 `Bytes` 所有权的视频帧（免 `Bytes::copy_from_slice`）。
    #[inline]
    pub fn enqueue_video_frame_owned(
        &self,
        header: VideoFrameHeader,
        payload: Bytes,
        is_keepalive: bool,
    ) -> Result<(), AppError> {
        match self {
            Self::Quic(peer) => peer.try_enqueue_video_frame_owned(header, payload, is_keepalive),
        }
    }

    /// 静态分派控制消息发送（避免 `#[async_trait]` 的 `Box<dyn Future>`）。
    #[inline]
    pub async fn send_control_fast(&self, message: ControlMessage) -> Result<(), AppError> {
        match self {
            Self::Quic(peer) => peer.mux.writer.write(message).await,
        }
    }

    /// 返回当前活跃媒体/数据报路由快照。
    #[inline]
    pub fn active_quic_conn(&self) -> (u64, QuicConn) {
        match self {
            Self::Quic(peer) => peer.mux.route.snapshot(),
        }
    }
}

impl From<Arc<IrohPeerTransport>> for PeerConn {
    fn from(peer: Arc<IrohPeerTransport>) -> Self {
        Self::Quic(peer)
    }
}

impl IrohPeerTransport {
    /// 同步零跳发送已编码原始 Datagram 切片：
    /// 绕过 `#[async_trait]`、绕过 `control_rx`/`datagram_rx` 异步锁与任务唤醒，
    /// 直达底层非阻塞 `noq::Connection::send_datagram`。
    pub fn try_send_datagram_inline(&self, encoded: &[u8]) -> Result<(), AppError> {
        let (_, conn) = self.mux.route.snapshot();
        if let Some(max_size) = conn.max_datagram_size()
            && encoded.len() > max_size
        {
            return Err(AppError::Transport(format!(
                "Datagram 长度 {} 超过当前连接 Path MTU 上限 {}",
                encoded.len(),
                max_size
            )));
        }
        let bytes = self.datagram_slab.freeze_copy(encoded);
        self.dispatch_datagram_bytes(&conn, bytes)
    }

    /// 零拷贝发送持有 `Bytes` 所有权的 Datagram（供栈缓冲或 Slab 池直通调用）。
    pub fn try_send_datagram_bytes(&self, bytes: Bytes) -> Result<(), AppError> {
        let (_, conn) = self.mux.route.snapshot();
        if let Some(max_size) = conn.max_datagram_size()
            && bytes.len() > max_size
        {
            return Err(AppError::Transport(format!(
                "Datagram 长度 {} 超过当前连接 Path MTU 上限 {}",
                bytes.len(),
                max_size
            )));
        }
        self.dispatch_datagram_bytes(&conn, bytes)
    }

    /// 同步编码并直发 `DatagramPacket`，免去 `Box<dyn Future>` 堆分配。
    pub fn try_send_datagram_packet(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        let encoded = packet.to_bytes()?;
        self.try_send_datagram_inline(&encoded)
    }

    /// 发送数据报并在直连 sidecar 已断开时透明回退主连接重试一次。
    #[inline]
    fn dispatch_datagram_bytes(&self, conn: &QuicConn, bytes: Bytes) -> Result<(), AppError> {
        conn.send_datagram(bytes.clone())
            .or_else(|err| {
                if matches!(conn, QuicConn::Noq(_)) && conn.close_reason().is_some() {
                    self.conn.send_datagram(bytes)
                } else {
                    Err(err)
                }
            })
            .map_err(|err| AppError::Transport(format!("发送 Plane 1 Datagram 失败：{err}")))
    }

    /// 获取发送端共享的视频帧 `BytesMutSlabPool`，供编码器直接写入实现零拷贝发送。
    #[inline]
    pub fn video_slab_pool(&self) -> &Arc<crate::slab_pool::BytesMutSlabPool> {
        &self.video_slab
    }

    /// 获取发送端共享的 Datagram `BytesMutSlabPool`。
    #[inline]
    pub fn datagram_slab_pool(&self) -> &Arc<crate::slab_pool::BytesMutSlabPool> {
        &self.datagram_slab
    }
}
