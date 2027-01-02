//! 主控端具象直连端点句柄（彻底替代 `runtime_sessions.rs` 中的 `ViewerEndpointAdapter` 指针偷渡黑客）。
//!
//! 设计原因与取舍：
//! - 旧 `ViewerEndpointAdapter` 用 `captured_peer: Arc<Mutex<Option<Arc<IrohPeerTransport>>>>` 从
//!   `TransportEndpoint` Trait 背后把具象传输偷回调用方，属于典型的机械抽象反模式；
//! - 本模块显式持有 `Arc<IrohTransportEndpoint>`、最新拨号得到的具象 `Arc<IrohPeerTransport>` 与
//!   拨号策略原子标志，直接以类型安全方法暴露 `current_peer()`、`force_relay` 和 `active_transport_forced_relay()`；
//! - 在 `nndesk-application::ViewerSessionOrchestrator` 尚未下沉到 `PeerConn` 枚举的过渡期，
//!   仅由组合根以薄回调包装调用 `dial_concrete`，业务状态不再依赖隐式指针偷渡。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use nndesk_application::{AppError, ports::transport::PeerAddress};
use nndesk_domain::EndpointIdentity;
use nndesk_transport::{
    IrohPeerTransport, IrohTransportEndpoint, PeerConnectOptions, TransportEndpoint,
};

/// 单次具象拨号产出的强类型结果（显式区分是否本机自回环与实际应用的强制中转策略）。
pub struct ViewerDialOutcome {
    pub peer: Arc<IrohPeerTransport>,
    pub is_self_loopback: bool,
    pub forced_relay_applied: bool,
}

/// 主控端统一具象端点与活跃传输状态所有者。
pub struct DirectViewerEndpoint {
    endpoint: Arc<IrohTransportEndpoint>,
    current_peer: Arc<Mutex<Option<Arc<IrohPeerTransport>>>>,
    force_relay: Arc<AtomicBool>,
    active_transport_forced_relay: Arc<AtomicBool>,
}

impl DirectViewerEndpoint {
    /// 绑定底层 `IrohTransportEndpoint` 创建具象直连端点句柄。
    pub fn new(endpoint: Arc<IrohTransportEndpoint>) -> Self {
        Self {
            endpoint,
            current_peer: Arc::new(Mutex::new(None)),
            force_relay: Arc::new(AtomicBool::new(false)),
            active_transport_forced_relay: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 返回底层 `IrohTransportEndpoint` 引用。
    pub fn endpoint(&self) -> &Arc<IrohTransportEndpoint> {
        &self.endpoint
    }

    /// 返回本机端点标识。
    pub fn local_endpoint_id(&self) -> EndpointIdentity {
        self.endpoint.local_endpoint_id()
    }

    /// 返回本机直连候选地址列表。
    pub fn local_direct_addrs(&self) -> Vec<String> {
        self.endpoint.local_direct_addrs()
    }

    /// 返回与会话共享的 `force_relay` 意图标志。
    pub fn force_relay_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.force_relay)
    }

    /// 返回与会话共享的“当前成功拨号实际已强制中转”标志。
    pub fn active_transport_forced_relay_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.active_transport_forced_relay)
    }

    /// 返回与会话共享的具象 `IrohPeerTransport` 槽位。
    pub fn peer_slot(&self) -> Arc<Mutex<Option<Arc<IrohPeerTransport>>>> {
        Arc::clone(&self.current_peer)
    }

    /// 读取最新一次建链成功记录的具象 `Arc<IrohPeerTransport>`。
    pub fn current_peer(&self) -> Option<Arc<IrohPeerTransport>> {
        self.current_peer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 记录一次成功建立的具象传输实例及当次拨号是否强制中转。
    pub fn record_peer(&self, peer: Arc<IrohPeerTransport>, forced_relay_applied: bool) {
        *self.current_peer.lock().unwrap_or_else(|p| p.into_inner()) = Some(peer);
        self.active_transport_forced_relay
            .store(forced_relay_applied, Ordering::Release);
    }

    /// 执行一次非回环远端拨号并同步更新具象传输槽位与实际中转约束。
    pub async fn dial_remote(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<ViewerDialOutcome, AppError> {
        let force_relay = self.force_relay.load(Ordering::Acquire);
        let peer = Arc::new(
            self.endpoint
                .connect_peer_with_options(target, PeerConnectOptions::new(force_relay), deadline)
                .await?,
        );
        self.record_peer(Arc::clone(&peer), force_relay);
        Ok(ViewerDialOutcome {
            peer,
            is_self_loopback: false,
            forced_relay_applied: force_relay,
        })
    }

    /// 判断目标是否为允许走本机自回环通道的同机协助码连接。
    pub fn should_use_self_loopback(&self, target: &PeerAddress) -> bool {
        target.endpoint_id == self.endpoint.local_endpoint_id()
            && !self.force_relay.load(Ordering::Acquire)
    }
}
