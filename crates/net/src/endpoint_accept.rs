//! Iroh 传输端点的入站连接接收循环（ALPN 校验、强制中转 fail-closed 拦截与升级挂载）。
//!
//! @author kongweiguang

use iroh::{Endpoint, endpoint::VarInt};
use nndesk_session_core::{
    AppError,
    ports::transport::{ConnectionPurpose, RelayPolicy},
};
use tracing::warn;

use crate::{
    endpoint::IrohTransportEndpoint,
    force_relay::{RelayOnlyGuard, classify_force_relay_connection},
    multiplexer::IrohPeerTransport,
};

impl IrohTransportEndpoint {
    /// 仅为已授权且用途已知的入站连接创建复用器。
    pub async fn accept_peer(&self) -> Result<IrohPeerTransport, AppError> {
        loop {
            let endpoint = self.current_endpoint()?;
            let Some(incoming) = endpoint.accept().await else {
                if self.is_closed() {
                    return Err(AppError::Cancelled("本地传输端点已关闭".to_owned()));
                }
                let current = self.current_endpoint()?;
                if current.is_closed() {
                    return Err(AppError::Cancelled("本地传输端点已关闭".to_owned()));
                }
                continue;
            };

            let conn = match incoming.await {
                Ok(conn) => conn,
                Err(err) => {
                    warn!(error = %err, "接受入站 QUIC 握手失败，已忽略并继续监听");
                    continue;
                }
            };

            let purpose = crate::quic_adapter::negotiated_purpose(&conn);
            if purpose.is_none()
                || (purpose == Some(ConnectionPurpose::StandaloneApp)
                    && !self.config.accept_standalone_app)
            {
                warn!(
                    alpn = %String::from_utf8_lossy(conn.alpn()),
                    "拒绝非 NNDesk ALPN 的入站连接"
                );
                conn.close(VarInt::from_u32(1), b"unsupported alpn");
                continue;
            }

            let mut transport =
                IrohPeerTransport::from_acceptor(conn.clone(), self.config.video_queue)?;
            let force_relay = self.is_force_relay();
            if force_relay {
                // 强制中转在本代端点上全局生效时，入站连接也必须全程中继（fail-closed）。
                if classify_force_relay_connection(&conn)
                    == crate::force_relay::ForceRelayPathVerdict::DirectInUse
                {
                    conn.close(
                        VarInt::from_u32(crate::force_relay::FORCE_RELAY_VIOLATION_CLOSE_CODE),
                        b"force relay: direct path in use",
                    );
                    warn!("强制中转模式下拒绝入站直连连接");
                    continue;
                }
                transport.attach_force_relay_guard(RelayOnlyGuard::spawn(conn.clone()));
            }
            self.attach_upgrade(&mut transport, false, force_relay);
            return Ok(transport);
        }
    }

    /// 将端点策略绑定到这一代会话，后续能力消息不能解除强制中继。
    pub(crate) fn attach_upgrade(
        &self,
        peer: &mut IrohPeerTransport,
        initiator: bool,
        force_relay: bool,
    ) {
        let context = crate::p2p_upgrade_round::RoundContext {
            local: self.local_id.to_string(),
            remote: peer.remote_id.to_string(),
            endpoint: self.state.clone(),
            remote_nat: Default::default(),
            loopback: self.config.bind_loopback_only,
        };
        let mut timing = self.config.oob_timing.clone();
        timing.exercise_loopback_relay &=
            self.config.bind_loopback_only && self.relay_policy() == RelayPolicy::Disabled;
        peer.upgrade = Some(crate::p2p_upgrade_actor::P2pUpgradeController::start(
            peer.mux.clone(),
            context,
            initiator,
            force_relay,
            timing,
        ));
    }

    pub(crate) fn snapshot_endpoint_and_policy(&self) -> Result<(Endpoint, RelayPolicy), AppError> {
        if self.is_closed() {
            return Err(AppError::InvalidState("本地传输端点已关闭".to_owned()));
        }
        let guard = self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok((guard.endpoint.clone(), guard.relay_policy.clone()))
    }
}
