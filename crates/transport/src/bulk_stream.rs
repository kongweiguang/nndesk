//! Plane 3 低优先级批量子流适配器与长度前缀帧读写辅助。
//!
//! 读写双方分别持有独立的 `SendStream` 与 `RecvStream` 异步锁，支持文件传输、端口映射和远端终端全双工并发；
//! 发送侧对大帧执行 16 KiB 温和切片与协作让出，配合低 QUIC 流优先级确保高优控制与视频帧永不被饿死。
//!
//! @author kongweiguang

use crate::quic_adapter::{QuicRecvStream, QuicSendStream};
use iroh::endpoint::{ReadError, ReadExactError, RecvStream};
use nndesk_application::{AppError, ports::transport::BulkStream};
use nndesk_protocol::{
    BulkFrame, MAX_BULK_FRAME_BYTES, ProtocolError, decode_bulk_frame, encode_bulk_frame,
};
use tokio::sync::Mutex;

const LENGTH_PREFIX_BYTES: usize = 4;

/// Plane 3 单次写入切片上限（16 KiB）：每片写完后主动让出一次调度片，
/// 避免单条 4 MiB 文件块在满载灌流时抢占 Tokio worker 或塞满 QUIC 待发窗口导致 Plane 0/1/2 尾延迟抖动。
pub const BULK_WRITE_SLICE_BYTES: usize = 16 * 1024;

/// 基于 Iroh 独立低优先级 Bi-Stream 的 Plane 3 批量子流实现。
pub struct IrohBulkStream {
    send: Mutex<QuicSendStream>,
    recv: Mutex<QuicRecvStream>,
    write_slice_bytes: usize,
}

impl IrohBulkStream {
    /// 使用已完成路由首字节交换并设置低优先级的双工流构造批量子流句柄。
    pub(crate) fn new(send: QuicSendStream, recv: QuicRecvStream) -> Self {
        Self {
            send: Mutex::new(send),
            recv: Mutex::new(recv),
            write_slice_bytes: BULK_WRITE_SLICE_BYTES,
        }
    }

    /// 返回当前批量子流生效的单次写切片字节数，供诊断与压测确认 QoS 切片生效。
    pub fn write_slice_bytes(&self) -> usize {
        self.write_slice_bytes
    }
}

#[async_trait::async_trait]
impl BulkStream for IrohBulkStream {
    /// 将 `BulkFrame` 编码为 4 字节大端长度前缀帧，并按 `write_slice_bytes` 温和切片写入低优先级流。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        let encoded = encode_bulk_frame(frame)?;
        let slice_len = self.write_slice_bytes.max(1024);
        let mut send = self.send.lock().await;
        if encoded.len() <= slice_len {
            return send
                .write_all(&encoded)
                .await
                .map_err(|err| AppError::Transport(format!("发送批量流帧失败：{err}")));
        }

        let mut offset = 0usize;
        while offset < encoded.len() {
            let end = (offset + slice_len).min(encoded.len());
            send.write_all(&encoded[offset..end])
                .await
                .map_err(|err| AppError::Transport(format!("发送批量流帧切片失败：{err}")))?;
            offset = end;
            if offset < encoded.len() {
                // 温和让出调度片，保证高优 Plane 0 控制与 Plane 2 视频帧在满速传文件期间持续获得发送机会。
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }

    /// 从独立接收流读取下一条完整 `BulkFrame`；对端优雅关闭返回 `Ok(None)`。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        let mut recv = self.recv.lock().await;
        let Some(framed) = read_length_prefixed_frame(recv.inner(), MAX_BULK_FRAME_BYTES).await?
        else {
            return Ok(None);
        };
        let frame = decode_bulk_frame(&framed)?;
        Ok(Some(frame))
    }

    /// 优雅结束批量子流的发送半部（重复关闭视为幂等成功）。
    async fn close(&self) -> Result<(), AppError> {
        let mut send = self.send.lock().await;
        let _ = send.finish();
        Ok(())
    }
}

/// 从 QUIC `RecvStream` 安全读取单条 4 字节大端长度前缀帧（返回包含前缀的完整缓冲区）。
///
/// 在分配正文缓冲前强制检查 `max_payload_bytes`，防止恶意长度字段诱发 OOM；
/// 仅在帧边界恰好读到流结束或连接关闭时返回 `Ok(None)`，半包截断严格报错。
pub(crate) async fn read_length_prefixed_frame(
    recv: &mut RecvStream,
    max_payload_bytes: usize,
) -> Result<Option<Vec<u8>>, AppError> {
    let mut prefix = [0u8; LENGTH_PREFIX_BYTES];
    match recv.read_exact(&mut prefix).await {
        Ok(()) => {}
        Err(ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(ReadExactError::FinishedEarly(read)) => {
            return Err(AppError::Protocol(ProtocolError::BufferTooShort {
                expected: LENGTH_PREFIX_BYTES,
                actual: read,
            }));
        }
        Err(ReadExactError::ReadError(err)) => {
            if is_graceful_stream_close(&err) {
                return Ok(None);
            }
            return Err(AppError::Transport(format!(
                "读取流帧长度前缀失败：{}",
                describe_read_error(&err)
            )));
        }
    }

    let payload_len = u32::from_be_bytes(prefix) as usize;
    if payload_len > max_payload_bytes || LENGTH_PREFIX_BYTES.checked_add(payload_len).is_none() {
        return Err(AppError::Protocol(ProtocolError::PayloadTooLarge {
            max: max_payload_bytes,
            actual: payload_len,
        }));
    }

    // 按需增量读取载荷（初始容量封顶 64 KiB），阻断恶意长度前缀在未收字节前诱发 OOM（#18.2）。
    let framed = crate::slab_pool::read_exact_incremental_vec(recv, &prefix, payload_len)
        .await
        .map_err(|err| match err {
            crate::slab_pool::IncrementalReadError::FinishedEarly(read) => {
                AppError::Protocol(ProtocolError::BufferTooShort {
                    expected: payload_len,
                    actual: read,
                })
            }
            crate::slab_pool::IncrementalReadError::ReadError(read_err) => {
                AppError::Transport(format!(
                    "读取流帧载荷失败：{}",
                    describe_read_error(&read_err)
                ))
            }
        })?;

    Ok(Some(framed))
}

/// 保留底层 QUIC `ConnectionError` 细节，避免 `ReadError::ConnectionLost` 将超时/重置折叠为笼统的 `connection lost`。
fn describe_read_error(err: &ReadError) -> String {
    match err {
        ReadError::ConnectionLost(conn_err) => format!("{err}（原因：{conn_err}）"),
        other => other.to_string(),
    }
}

/// 判断底层 QUIC 读错误是否属于对端或本端正常关闭连接导致的结束信号。
pub(crate) fn is_graceful_stream_close(err: &ReadError) -> bool {
    matches!(
        err,
        ReadError::ConnectionLost(
            iroh::endpoint::ConnectionError::ApplicationClosed(_)
                | iroh::endpoint::ConnectionError::LocallyClosed
        ) | ReadError::ClosedStream
    )
}
