//! 升级轮次 V3 / V1-V2 打洞执行器与控制流交接辅助。
//!
//! @author kongweiguang

use std::{
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use nndesk_application::AppError;
use nndesk_domain::{PortAllocation, TraversalStrategy, predicted_ports_for_peer};

use crate::{
    control_plane::{CONTROL_STREAM_PRIORITY, STREAM_TAG_CONTROL},
    multiplexer_sidecar::SidecarMux,
    oob_punch_engine::{OobPunchConfig, execute_oob_punch},
    oob_quic_sidecar::{DirectQuicSidecar, sidecar_transport_config},
    p2p_upgrade_round_types::{
        PunchV12Params, PunchV3Params, RoundContext,
    },
};

impl RoundContext {
    pub(crate) async fn run_punch_v3(
        &self,
        mux: &SidecarMux,
        params: PunchV3Params<'_>,
        handshaking: impl FnOnce(),
    ) -> Result<(Arc<DirectQuicSidecar>, noq::SendStream, noq::RecvStream), AppError> {
        let PunchV3Params {
            id,
            identity,
            pin,
            remote_profile,
            remote_candidates,
            effective,
            own_role,
            mode,
            sockets,
            initiator,
            round_permit,
        } = params;
        let predicted_ports = if effective.max_predicted_targets > 0 {
            remote_profile.predicted_ports(16, usize::from(effective.max_predicted_targets))
        } else {
            Vec::new()
        };
        let remote_public_ipv4: Vec<std::net::Ipv4Addr> = remote_profile
            .egresses
            .iter()
            .map(|e| e.public_ip)
            .collect();
        let config = OobPunchConfig {
            session_nonce: id,
            local_id: self.local.clone(),
            remote_id: self.remote.clone(),
            local_cert_sha256: identity.cert_sha256,
            remote_cert_sha256: pin,
            mode,
            remote_candidates: remote_candidates
                .iter()
                .filter_map(|addr| addr.parse::<SocketAddr>().ok())
                .filter(|addr| !addr.ip().is_loopback() || self.loopback)
                .collect(),
            remote_port_stride: None,
            timeout: Duration::from_millis(
                u64::from(effective.probe_duration_ms) + u64::from(effective.nomination_grace_ms),
            ),
            birthday_socket_count: usize::from(effective.sockets_for(initiator)),
            max_packets_per_sec: u32::from(effective.max_packets_per_sec),
            enable_low_ttl_prewarm: false,
            plan: None,
            role: Some(own_role),
            remote_predicted_ports: predicted_ports,
            remote_public_ipv4,
            allow_loopback: self.loopback,
            effective_plan_v3: Some(effective),
            probe_duration: None,
            nomination_grace: None,
            signaling_skew: Duration::ZERO,
        };
        let cancel = mux.cancel.child_token();
        let punched = tokio::select! {
            biased;
            _ = round_permit.wait_revoked() => {
                cancel.cancel();
                return Err(AppError::Cancelled("V3 打洞期间轮次许可已撤销".into()));
            }
            res = execute_oob_punch(sockets, config, cancel.clone()) => res?,
        };
        if !round_permit.is_valid() {
            return Err(AppError::Cancelled("V3 握手前轮次许可已撤销".into()));
        }
        handshaking();
        let budget = Duration::from_secs(3);
        let direct = if initiator {
            DirectQuicSidecar::establish_client(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        } else {
            DirectQuicSidecar::establish_server(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        };
        let (send, recv) =
            tokio::time::timeout(budget, control_stream(direct.connection(), initiator))
                .await
                .map_err(|_| AppError::Timeout("直连控制流健康检查".into()))??;
        Ok((Arc::new(direct), send, recv))
    }

    pub(crate) async fn run_punch(
        &self,
        mux: &SidecarMux,
        params: PunchV12Params,
        handshaking: impl FnOnce(),
    ) -> Result<(Arc<DirectQuicSidecar>, noq::SendStream, noq::RecvStream), AppError> {
        let PunchV12Params {
            id,
            identity,
            pin,
            remote_profile,
            remote_candidates,
            plan,
            own_role,
            mode,
            legacy_remote_stride,
            sockets,
            initiator,
        } = params;
        // 双侧可预测必须使用零邻居容差：每步只发送一个中心端口，才能与对端预测序号严格对齐；
        // 稳定端向困难端预测时保留 ±2 容差以吸收分配器抖动。
        let neighbor_tolerance = if matches!(
            plan.as_ref().map(|plan| plan.strategy),
            Some(TraversalStrategy::DualPredictable)
        ) {
            0
        } else {
            2
        };
        let predicted_ports = predicted_ports_for_peer(&remote_profile, 64, neighbor_tolerance);
        let remote_public_ipv4 = remote_profile.public_ipv4_ips();
        let plan_stride = matches!(
            plan.as_ref().map(|plan| plan.strategy),
            Some(TraversalStrategy::PredictableStride | TraversalStrategy::DualPredictable)
        )
        .then_some(remote_profile.allocation)
        .and_then(|allocation| match allocation {
            PortAllocation::Sequential { stride, .. } if stride != 0 => Some(stride),
            _ => None,
        });
        let config = OobPunchConfig {
            session_nonce: id,
            local_id: self.local.clone(),
            remote_id: self.remote.clone(),
            local_cert_sha256: identity.cert_sha256,
            remote_cert_sha256: pin,
            mode,
            remote_candidates: remote_candidates
                .iter()
                .filter_map(|addr| addr.parse::<SocketAddr>().ok())
                .filter(|addr| !addr.ip().is_loopback() || self.loopback)
                .collect(),
            remote_port_stride: plan_stride.or(legacy_remote_stride),
            timeout: plan
                .as_ref()
                .map(|plan| Duration::from_millis(u64::from(plan.duration_ms)))
                .unwrap_or(Duration::from_secs(3)),
            birthday_socket_count: usize::from(nndesk_domain::MAX_V3_SOCKETS),
            max_packets_per_sec: plan
                .as_ref()
                .map(|plan| u32::from(plan.max_packets_per_sec))
                .unwrap_or(80),
            enable_low_ttl_prewarm: false,
            plan,
            role: Some(own_role),
            remote_predicted_ports: predicted_ports,
            remote_public_ipv4,
            allow_loopback: self.loopback,
            ..Default::default()
        };
        let punched = execute_oob_punch(sockets, config, mux.cancel.child_token()).await?;
        handshaking();
        let budget = Duration::from_secs(3);
        let direct = if initiator {
            DirectQuicSidecar::establish_client(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        } else {
            DirectQuicSidecar::establish_server(
                punched,
                &identity,
                pin,
                sidecar_transport_config(),
                budget,
            )
            .await?
        };
        let (send, recv) =
            tokio::time::timeout(budget, control_stream(direct.connection(), initiator))
                .await
                .map_err(|_| AppError::Timeout("直连控制流健康检查".into()))??;
        Ok((Arc::new(direct), send, recv))
    }
}

/// 在已认证直连流上交换路由标签与回声，以实际应用往返作为切换前置条件。
async fn control_stream(
    conn: &noq::Connection,
    initiator: bool,
) -> Result<(noq::SendStream, noq::RecvStream), AppError> {
    let (mut send, mut recv) = if initiator {
        conn.open_bi().await
    } else {
        conn.accept_bi().await
    }
    .map_err(|err| AppError::Transport(err.to_string()))?;
    send.set_priority(CONTROL_STREAM_PRIORITY)
        .map_err(|err| AppError::Transport(err.to_string()))?;
    if initiator {
        send.write_all(&[STREAM_TAG_CONTROL])
            .await
            .map_err(|err| AppError::Transport(err.to_string()))?;
    }
    let mut tag = [255];
    recv.read_exact(&mut tag)
        .await
        .map_err(|err| AppError::Transport(err.to_string()))?;
    if tag != [STREAM_TAG_CONTROL] {
        return Err(AppError::Transport("直连控制标签错误".into()));
    }
    if !initiator {
        send.write_all(&tag)
            .await
            .map_err(|err| AppError::Transport(err.to_string()))?;
    }
    Ok((send, recv))
}
