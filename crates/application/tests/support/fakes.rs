//! 应用层集成测试共享轻量替身（`NoopInjector` / `OneShotEndpoint` / `BackpressuredBulkStream`）。
//!
//! 设计原因：收敛散落在 10+ 集成测试文件中的逐行复制桩实现，消除测试维护漂移。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use nndesk_application::{
    AppError, BulkFrame,
    ports::transport::{BulkStream, PeerAddress, PeerTransport, RelayPolicy, TransportEndpoint},
};
use nndesk_domain::EndpointIdentity;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

pub use crate::reconnect_harness::NoopInjector;

/// 单次预配对客户端拨号端点测试桩（供重连、同账号接管与握手并发窗口复用）。
pub struct OneShotEndpoint {
    local_id: EndpointIdentity,
    slot: Mutex<Option<Box<dyn PeerTransport>>>,
    exhausted_msg: &'static str,
}

impl OneShotEndpoint {
    /// 创建仅允许一次 `connect()` 的客户端端点桩。
    pub fn new(local_id: EndpointIdentity, transport: Box<dyn PeerTransport>) -> Arc<Self> {
        Self::with_message(local_id, Some(transport), "测试端点仅支持单次拨号")
    }

    /// 创建支持可选预置连接与自定义耗尽文案的单次端点桩。
    pub fn with_message(
        local_id: EndpointIdentity,
        transport: Option<Box<dyn PeerTransport>>,
        exhausted_msg: &'static str,
    ) -> Arc<Self> {
        Arc::new(Self {
            local_id,
            slot: Mutex::new(transport),
            exhausted_msg,
        })
    }
}

#[async_trait::async_trait]
impl TransportEndpoint for OneShotEndpoint {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.local_id.clone()
    }

    async fn apply_relay_policy(&self, _policy: RelayPolicy) -> Result<(), AppError> {
        Ok(())
    }

    async fn connect(
        &self,
        _target: PeerAddress,
        _deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        self.slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .ok_or_else(|| AppError::Transport(self.exhausted_msg.to_owned()))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        Err(AppError::Transport(
            "OneShotEndpoint 不支持 accept".to_owned(),
        ))
    }

    async fn shutdown(&self, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 容量受限的背压模拟 `BulkStream`：消费端停读后发送端必然阻塞在 `send_frame`，
/// 用于精确复现流控背压下的取消、Seek 与丢弃路径。
pub struct BackpressuredBulkStream {
    pub(crate) tx: mpsc::Sender<BulkFrame>,
    pub(crate) rx: AsyncMutex<mpsc::Receiver<BulkFrame>>,
}

impl BackpressuredBulkStream {
    /// 构造一对互联的有界容量背压流 `(client, server)`。
    pub fn pair(capacity: usize) -> (Arc<Self>, Arc<Self>) {
        let (a_tx, b_rx) = mpsc::channel(capacity);
        let (b_tx, a_rx) = mpsc::channel(capacity);
        (
            Arc::new(Self {
                tx: a_tx,
                rx: AsyncMutex::new(a_rx),
            }),
            Arc::new(Self {
                tx: b_tx,
                rx: AsyncMutex::new(b_rx),
            }),
        )
    }
}

#[async_trait::async_trait]
impl BulkStream for BackpressuredBulkStream {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.tx
            .send(frame.clone())
            .await
            .map_err(|_| AppError::Transport("背压测试流对端已释放".to_owned()))
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        let mut guard = self.rx.lock().await;
        Ok(guard.recv().await)
    }

    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}
