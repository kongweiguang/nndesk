//! Plane 3 TCP 端口映射双向字节流桥接子模块（主控端入站隧道握手与热重连、被控端目标连接与全双工流转发）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use nndesk_application::{
    AppError, BulkChannelKind,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::PortProtocol;
use nndesk_protocol::{BulkFrame, PortForwardFrame};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::port_forward_runtime::TransportRefreshFn;

const PORT_FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PORT_FORWARD_CHUNK_BYTES: usize = 32 * 1024;

/// 主控端单条入站 TCP 隧道桥接参数规格，避免过多位置参数。
pub(crate) struct ViewerTcpTunnelSpec {
    pub(crate) transport_slot: Arc<RwLock<Arc<dyn PeerTransport>>>,
    pub(crate) refresher: Option<TransportRefreshFn>,
    pub(crate) stream_id: u64,
    pub(crate) rule_id: Uuid,
    pub(crate) target_host: String,
    pub(crate) target_port: u16,
    pub(crate) cancel: CancellationToken,
}

/// 被控端处理单条 Plane 3 `PortForward` 批量流：真实连接目标 TCP 服务并双向转发载荷。
pub async fn handle_host_port_forward_stream(
    stream: Box<dyn BulkStream>,
    cancel: CancellationToken,
) {
    let Ok(Some(BulkFrame::PortForward(PortForwardFrame::Open {
        stream_id,
        protocol,
        target_host,
        target_port,
        ..
    }))) = stream.recv_frame().await
    else {
        let _ = stream.close().await;
        return;
    };

    if protocol != PortProtocol::Tcp {
        let _ = stream
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id,
                accepted: false,
                reason: Some("被控端当前仅支持 TCP 端口映射协议".to_owned()),
            }))
            .await;
        let _ = stream.close().await;
        return;
    }

    let connect_res = tokio::time::timeout(
        PORT_FORWARD_CONNECT_TIMEOUT,
        TcpStream::connect((target_host.as_str(), target_port)),
    )
    .await;

    let tcp = match connect_res {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(err)) => {
            let _ = stream
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                    stream_id,
                    accepted: false,
                    reason: Some(format!(
                        "被控端连接目标 {target_host}:{target_port} 失败：{err}"
                    )),
                }))
                .await;
            let _ = stream.close().await;
            return;
        }
        Err(_) => {
            let _ = stream
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                    stream_id,
                    accepted: false,
                    reason: Some(format!("被控端连接目标 {target_host}:{target_port} 超时")),
                }))
                .await;
            let _ = stream.close().await;
            return;
        }
    };

    if stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
            stream_id,
            accepted: true,
            reason: None,
        }))
        .await
        .is_err()
    {
        let _ = stream.close().await;
        return;
    }

    bridge_tcp_and_bulk(tcp, stream, stream_id, cancel).await;
}

/// 主控端为单条本地 TCP 客户端打开 Plane 3 `PortForward` 流；若原传输句柄已断线且配置了 `refresher`，自动热重连后重试一次。
pub(crate) async fn run_viewer_tcp_tunnel(
    tcp: TcpStream,
    spec: ViewerTcpTunnelSpec,
) -> Result<(), AppError> {
    let ViewerTcpTunnelSpec {
        transport_slot,
        refresher,
        stream_id,
        rule_id,
        target_host,
        target_port,
        cancel,
    } = spec;

    let initial_transport = Arc::clone(&transport_slot.read().unwrap_or_else(|p| p.into_inner()));
    let stream = match initial_transport
        .open_bulk_stream(BulkChannelKind::PortForward)
        .await
    {
        Ok(s) => s,
        Err(first_err) => {
            let Some(refresh) = refresher else {
                return Err(first_err);
            };
            let fresh = refresh().await.map_err(|_| first_err)?;
            *transport_slot.write().unwrap_or_else(|p| p.into_inner()) = Arc::clone(&fresh);
            fresh.open_bulk_stream(BulkChannelKind::PortForward).await?
        }
    };

    stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Open {
            stream_id,
            rule_id,
            protocol: PortProtocol::Tcp,
            target_host,
            target_port,
        }))
        .await?;

    let ack_frame = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = stream.close().await;
            return Err(AppError::Cancelled("端口映射握手期间监听已停止".to_owned()));
        }
        res = tokio::time::timeout(PORT_FORWARD_CONNECT_TIMEOUT, stream.recv_frame()) => {
            match res {
                Ok(frame_res) => frame_res?,
                Err(_) => {
                    let _ = stream.close().await;
                    return Err(AppError::Transport("等待对端端口映射 OpenAck 握手超时".to_owned()));
                }
            }
        }
    };

    match ack_frame {
        Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
            stream_id: ack_id,
            accepted: true,
            ..
        })) if ack_id == stream_id => {}
        Some(BulkFrame::PortForward(PortForwardFrame::OpenAck { reason, .. })) => {
            let _ = stream.close().await;
            return Err(AppError::Transport(
                reason.unwrap_or_else(|| "对端拒绝端口映射隧道".to_owned()),
            ));
        }
        other => {
            let _ = stream.close().await;
            return Err(AppError::Transport(format!(
                "端口映射握手收到非预期响应：{other:?}"
            )));
        }
    }

    bridge_tcp_and_bulk(tcp, stream, stream_id, cancel).await;
    Ok(())
}

/// 全双工桥接单条 `TcpStream` 与 Plane 3 `BulkStream`，任一侧关闭或取消时同步撤销共享取消令牌收尾两端。
async fn bridge_tcp_and_bulk(
    tcp: TcpStream,
    bulk: Box<dyn BulkStream>,
    stream_id: u64,
    cancel: CancellationToken,
) {
    let _ = tcp.set_nodelay(true);
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let bulk: Arc<dyn BulkStream> = Arc::from(bulk);

    let bridge_cancel = cancel.child_token();
    let bulk_tx = Arc::clone(&bulk);
    let cancel_tx = bridge_cancel.clone();
    let cancel_rx = bridge_cancel.clone();
    let stop_rx_on_tx_exit = bridge_cancel.clone();
    let stop_tx_on_rx_exit = bridge_cancel.clone();

    let to_bulk = tokio::spawn(async move {
        let mut buf = vec![0u8; PORT_FORWARD_CHUNK_BYTES];
        loop {
            let n = tokio::select! {
                _ = cancel_tx.cancelled() => break,
                res = tcp_read.read(&mut buf) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                }
            };
            if bulk_tx
                .send_frame(&BulkFrame::PortForward(PortForwardFrame::Data {
                    stream_id,
                    payload: buf[..n].to_vec(),
                }))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = bulk_tx
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
                stream_id,
                reason: None,
            }))
            .await;
        stop_rx_on_tx_exit.cancel();
    });

    let bulk_rx = Arc::clone(&bulk);
    let from_bulk = tokio::spawn(async move {
        loop {
            let frame = tokio::select! {
                _ = cancel_rx.cancelled() => break,
                res = bulk_rx.recv_frame() => match res {
                    Ok(Some(frame)) => frame,
                    Ok(None) | Err(_) => break,
                }
            };
            match frame {
                BulkFrame::PortForward(PortForwardFrame::Data {
                    stream_id: id,
                    payload,
                }) if id == stream_id => {
                    if tcp_write.write_all(&payload).await.is_err() {
                        break;
                    }
                }
                BulkFrame::PortForward(PortForwardFrame::Close { stream_id: id, .. })
                    if id == stream_id =>
                {
                    break;
                }
                _ => {}
            }
        }
        let _ = tcp_write.shutdown().await;
        stop_tx_on_rx_exit.cancel();
    });

    let _ = tokio::join!(to_bulk, from_bulk);
    let _ = bulk.close().await;
}
