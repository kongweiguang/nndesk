//! Plane 3 真实 TCP 端口映射运行时（`PortForwardRuntime` + 被控端流桥接）：
//! - 主控端绑定本地 `TcpListener`，每条入站本地 TCP 连接打开一条独立 Plane 3 `BulkChannelKind::PortForward` 流，
//!   发送 `Open` 并在收到 `OpenAck { accepted: true }` 后双向转发字节载荷；
//! - 被控端收到 `Open` 后真实连接目标 TCP 服务（`TcpStream::connect`），回发真实 `OpenAck` 并全双工桥接。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, BulkChannelKind,
    ports::transport::{BulkStream, PeerTransport},
};
use nndesk_domain::{PortMappingRule, PortProtocol};
use nndesk_protocol::{BulkFrame, PortForwardFrame};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex as AsyncMutex,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

const PORT_FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PORT_FORWARD_CHUNK_BYTES: usize = 32 * 1024;

/// 主控端正在监听的单条 TCP 端口映射转发器句柄。
struct ActiveForwardListener {
    local_addr: SocketAddr,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

/// 主控端 Plane 3 TCP 端口映射运行时管理器，统一追踪活跃监听并在关闭时有界清理。
pub struct PortForwardRuntime {
    listeners: AsyncMutex<HashMap<Uuid, ActiveForwardListener>>,
    next_stream_id: Arc<AtomicU64>,
}

impl Default for PortForwardRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl PortForwardRuntime {
    /// 创建空的端口映射运行时管理器。
    pub fn new() -> Self {
        Self {
            listeners: AsyncMutex::new(HashMap::new()),
            next_stream_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// 基于指定 `PortMappingRule` 与活跃 `PeerTransport` 启动本地 TCP 监听并返回实际绑定地址。
    pub async fn start_tcp_forward(
        &self,
        rule: PortMappingRule,
        transport: Arc<dyn PeerTransport>,
    ) -> Result<SocketAddr, AppError> {
        rule.validate()?;
        if rule.protocol != PortProtocol::Tcp {
            return Err(AppError::InvalidState(
                "当前端口映射运行时仅支持 TCP 双向隧道".to_owned(),
            ));
        }

        // 若同 rule_id 已在监听，先停旧监听并释放端口再绑定新地址，避免原地更新规则触发 EADDRINUSE。
        if let Some(old) = self.listeners.lock().await.remove(&rule.id) {
            old.cancel.cancel();
            old.task.abort();
            let _ = old.task.await;
        }

        let bind_target = format!("{}:{}", rule.bind_host, rule.bind_port);
        let listener = TcpListener::bind(&bind_target).await.map_err(|err| {
            AppError::Transport(format!("绑定本地端口映射地址 {bind_target} 失败：{err}"))
        })?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| AppError::Transport(format!("读取本地监听地址失败：{err}")))?;

        let cancel = CancellationToken::new();
        let cancel_loop = cancel.clone();
        let stream_counter = Arc::clone(&self.next_stream_id);
        let rule_id = rule.id;
        let remote_host = rule.target_host.clone();
        let remote_port = rule.target_port;

        let task = tokio::spawn(async move {
            info!(
                %rule_id,
                %local_addr,
                %remote_host,
                remote_port,
                "Plane 3 本地 TCP 端口映射监听已启动"
            );
            loop {
                let (tcp_stream, peer_addr) = tokio::select! {
                    _ = cancel_loop.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok(pair) => pair,
                        Err(err) => {
                            warn!(%rule_id, "本地 TCP 端口映射 accept 失败：{err}");
                            // 短暂退避，防止文件描述符耗尽（EMFILE）时陷入 100% CPU 紧循环。
                            tokio::select! {
                                _ = cancel_loop.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                            }
                        }
                    }
                };
                let t = Arc::clone(&transport);
                let host = remote_host.clone();
                let stream_id = stream_counter.fetch_add(1, Ordering::Relaxed);
                let conn_cancel = cancel_loop.child_token();
                tokio::spawn(async move {
                    if let Err(err) = run_viewer_tcp_tunnel(
                        tcp_stream,
                        t,
                        stream_id,
                        rule_id,
                        host,
                        remote_port,
                        conn_cancel,
                    )
                    .await
                    {
                        debug!(%peer_addr, stream_id, "TCP 端口映射子隧道结束：{err}");
                    }
                });
            }
        });

        let mut guard = self.listeners.lock().await;
        if let Some(old) = guard.insert(
            rule_id,
            ActiveForwardListener {
                local_addr,
                cancel,
                task,
            },
        ) {
            old.cancel.cancel();
            old.task.abort();
        }
        Ok(local_addr)
    }

    /// 返回当前正在监听的本地端口映射数量。
    pub async fn active_count(&self) -> usize {
        self.listeners.lock().await.len()
    }

    /// 返回指定规则绑定的本地监听地址（若处于活跃态）。
    pub async fn local_addr(&self, rule_id: Uuid) -> Option<SocketAddr> {
        self.listeners
            .lock()
            .await
            .get(&rule_id)
            .map(|item| item.local_addr)
    }

    /// 返回当前全部活跃端口映射规则及其实际绑定的本地监听地址快照。
    pub async fn snapshot_bound_addrs(&self) -> HashMap<Uuid, SocketAddr> {
        self.listeners
            .lock()
            .await
            .iter()
            .map(|(id, item)| (*id, item.local_addr))
            .collect()
    }

    /// 停止并回收指定规则对应的本地 TCP 监听器；若规则未在监听则返回 `false`。
    pub async fn stop_tcp_forward(&self, rule_id: Uuid) -> bool {
        let removed = self.listeners.lock().await.remove(&rule_id);
        let Some(item) = removed else {
            return false;
        };
        item.cancel.cancel();
        item.task.abort();
        let _ = tokio::time::timeout(Duration::from_millis(500), item.task).await;
        true
    }

    /// 停止全部本地 TCP 端口映射监听器并回收后台任务。
    pub async fn shutdown_all(&self) {
        let active: Vec<ActiveForwardListener> = {
            let mut guard = self.listeners.lock().await;
            guard.drain().map(|(_, item)| item).collect()
        };
        for item in active {
            item.cancel.cancel();
            item.task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(500), item.task).await;
        }
    }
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

/// 主控端为单条本地 TCP 客户端打开 Plane 3 `PortForward` 流，等待 `OpenAck` 并双向转发。
async fn run_viewer_tcp_tunnel(
    tcp: TcpStream,
    transport: Arc<dyn PeerTransport>,
    stream_id: u64,
    rule_id: Uuid,
    target_host: String,
    target_port: u16,
    cancel: CancellationToken,
) -> Result<(), AppError> {
    let stream = transport
        .open_bulk_stream(BulkChannelKind::PortForward)
        .await?;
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
