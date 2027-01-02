//! P2P 升级状态机的轮次激活、回退恢复与 IrohPeerTransport 挂载入口。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_proto::P2pUpgradeMessage as Signal;
use nndesk_proto::{P2pUpgradePhase, TransportPathKind, TraversalResourceLimit};
use nndesk_session_core::{
    AppError,
    ports::transport::{PeerConnectionStats, PeerTransport},
};
use tokio::sync::watch;

use crate::{
    multiplexer::IrohPeerTransport,
    multiplexer_sidecar::SidecarMux,
    negotiated_traversal::RoundPermit,
    p2p_upgrade_path::{
        CONTROL_WRITE_BUDGET, CutoverPermit, OobUpgradeTimingConfig, P2pUpgradeController,
        RoundCompletion, Stage, Start, State, UpgradePolicy, classify_active_path,
        evaluate_activation_checkpoint, is_relayed_now, should_yield_active_oob_to_native,
    },
    p2p_upgrade_round::{V3RoundTelemetry, nonce, offer_matches},
    quic_adapter::QuicConn,
    stats::{ConnectionStatsTracker, inspect_active_path_kind},
};

impl P2pUpgradeController {
    /// 兼容既有构造签名；自动绑定 `mux.writer.traversal_state()` 与桌面默认资源上限。
    pub(crate) fn start(
        mux: Arc<SidecarMux>,
        ctx: crate::p2p_upgrade_round::RoundContext,
        initiator: bool,
        force: bool,
        timing: OobUpgradeTimingConfig,
    ) -> Self {
        let traversal = mux.writer.traversal_state();
        Self::start_with_options(
            mux,
            ctx,
            initiator,
            force,
            timing,
            traversal,
            TraversalResourceLimit::DESKTOP_DEFAULT,
        )
    }

    /// 拒绝零预算，避免动态配置破坏内部非零资源约束。
    pub(crate) fn set_resource_limit(&self, limit: TraversalResourceLimit) {
        if limit.max_sockets == 0 || limit.max_pps == 0 {
            tracing::warn!("忽略包含零值的打洞资源上限");
            return;
        }
        *self.state.resource_limit.lock() = limit.clamped_to_protocol_max();
    }

    /// 返回最近一轮结构化 V3 遥测快照。
    pub(crate) fn last_v3_telemetry(&self) -> Option<V3RoundTelemetry> {
        self.state.last_telemetry.lock().clone()
    }
    /// 多个关闭请求共享同一次 join；预算耗尽时仍等待中止析构以保证端口已释放。
    pub(crate) async fn join(
        &self,
        deadline: nndesk_session_core::ShutdownDeadline,
    ) -> Result<(), AppError> {
        let mut slot = self.task.lock().await;
        let Some(task) = slot.as_mut() else {
            return Ok(());
        };
        let result = match tokio::time::timeout(deadline.remaining(), &mut *task).await {
            Ok(result) => result.map_err(|err| AppError::Transport(err.to_string())),
            Err(_) => {
                task.abort();
                let _ = task.await;
                restore_primary(&self.mux, None);
                Err(AppError::Timeout("等待直连升级任务关闭超时".into()))
            }
        };
        *slot = None;
        result
    }

    /// 双边能力、主流健康与阶段共同决定是否展示可用入口。
    pub(crate) fn phase(&self) -> P2pUpgradePhase {
        if self.mux.writer.is_primary_poisoned()
            || !self.mux.writer.negotiated_traversal().is_enabled()
            || !self.policy.borrow().enabled()
        {
            return P2pUpgradePhase::Unavailable;
        }
        match *self.state.stage.lock() {
            Stage::Idle => P2pUpgradePhase::Idle,
            Stage::Probing | Stage::Handshaking => P2pUpgradePhase::Probing,
            Stage::ActiveDirect => P2pUpgradePhase::UpgradedDirect,
            Stage::Cooldown => P2pUpgradePhase::Cooldown,
        }
    }
    /// 预留时核验双方发布的版本及主流健康，防止排入永远无法获准的轮次。
    fn reserve(&self, start: Start) -> bool {
        let mut stage = self.state.stage.lock();
        let policy = *self.policy.borrow();
        let negotiated = self.mux.writer.negotiated_traversal();
        if self.force
            || self.mux.writer.is_primary_poisoned()
            || !negotiated.is_enabled()
            || matches!(&start, Start::Offer(msg) if !offer_matches(negotiated, msg))
            || !policy.enabled()
            || self.mux.cancel.is_cancelled()
            || self.mux.primary.close_reason().is_some()
            || (matches!(start, Start::Manual) && !is_relayed_now(&self.mux, self.exercise_relay))
            || !matches!(*stage, Stage::Idle | Stage::Cooldown)
        {
            return false;
        }
        if self.start.try_send((start, policy.revocation)).is_err() {
            return false;
        }
        *stage = Stage::Probing;
        true
    }
    /// 协商不允许的发起帧也记录为终态；活跃轮次的遥测不能被迟到信令覆盖。
    fn record_rejected_offer(&self, msg: &Signal) {
        let protocol_version = match msg {
            Signal::Offer { .. } => "v1",
            Signal::TraversalV2Offer { .. } => "v2",
            Signal::TraversalV3Offer { .. } => "v3",
            _ => return,
        };
        let stage = self.state.stage.lock();
        if !matches!(*stage, Stage::Idle | Stage::Cooldown) {
            return;
        }
        *self.state.last_telemetry.lock() = Some(V3RoundTelemetry {
            session_nonce: nonce(msg),
            protocol_version,
            outcome: "rejected",
            ..Default::default()
        });
        drop(stage);
    }

    /// 只有主动端允许人工触发。
    pub(crate) fn trigger(&self) -> bool {
        self.initiator && self.reserve(Start::Manual)
    }
    /// 初始强制中继是拨号约束，远端消息不能覆盖；本机域变更同步至 `NegotiatedTraversalState`。
    pub(crate) fn force_relay(&self, enabled: bool) {
        self.traversal.set_local_force_relay(self.force || enabled);
        self.update_policy(|policy| policy.local_force_relay = self.force || enabled);
    }
    /// 远端 `SetForceRelay` 仅更新远端域，绝不清除本机或不可变强制中继约束。
    pub(crate) fn remote_force_relay(&self, enabled: bool) {
        self.traversal.set_remote_force_relay(enabled);
        self.update_policy(|policy| policy.remote_force_relay = enabled);
    }
    /// 仅在本端能力帧实际通告后记录对端能力位，同时同步至 `NegotiatedTraversalState`。
    pub(crate) fn remote_capabilities(&self, bits: u64) {
        self.traversal.record_remote_features(bits);
        self.update_policy(|policy| policy.remote_bits = bits);
    }
    /// 即使撤销后立即恢复，代次也确保运行中的旧轮次被取消。
    fn update_policy(&self, update: impl FnOnce(&mut UpgradePolicy)) {
        self.policy.send_if_modified(|policy| {
            let previous = *policy;
            update(policy);
            if previous.enabled() && !policy.enabled() {
                policy.revocation = policy.revocation.wrapping_add(1);
            }
            previous.local_force_relay != policy.local_force_relay
                || previous.remote_force_relay != policy.remote_force_relay
                || previous.remote_bits != policy.remote_bits
        });
    }
}

/// 将失败原因压缩为可展示的脱敏短语，避免在遥测中泄露地址或冗长底层文本。
pub(crate) fn upgrade_failure_reason(err: &AppError) -> &'static str {
    match err {
        AppError::Cancelled(reason) if reason.contains("网络环境变化") => "网络变化",
        AppError::Cancelled(reason) if reason.contains("强制中继") || reason.contains("撤销") => {
            "策略撤销"
        }
        AppError::Cancelled(reason) if reason.contains("原生直连") => "原生直连接管",
        AppError::Cancelled(_) => "本轮取消",
        AppError::Timeout(_) => "探测或握手超时",
        AppError::InvalidState(_) => "候选或信令无效",
        AppError::Transport(_) => "传输验证失败",
        _ => "升级未完成",
    }
}

/// 忽略无害的重复或附加能力变化，只在资格真正撤销时结束当前轮次。
pub(crate) async fn wait_for_revocation(
    policy: &mut tokio::sync::watch::Receiver<UpgradePolicy>,
    revocation: u64,
) {
    loop {
        let current = *policy.borrow_and_update();
        if !current.enabled() || current.revocation != revocation {
            return;
        }
        if policy.changed().await.is_err() {
            return;
        }
    }
}

/// 等待本轮许可被撤销，包括双边版本降级。
pub(crate) async fn wait_for_round_permit_revoked(permit: RoundPermit) {
    permit.wait_revoked().await;
}

/// 监听当前轮次匹配的 `Abort` 信号，在探测、grace、QUIC 握手与切换全程即时唤醒中止。
pub(crate) async fn wait_for_abort_nonce(
    rx: &mut tokio::sync::watch::Receiver<Option<u64>>,
    active_nonce: u64,
) {
    loop {
        if *rx.borrow_and_update() == Some(active_nonce) {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// 原生路径连续稳定两次后才考虑让位；若当前已有健康的活跃 OOB Direct QUIC 侧车，
/// 则保持粘性（sticky healthy OOB）不盲目切断。
pub(crate) async fn native_direct_unless_sticky_oob(
    session: &SidecarMux,
    state: &State,
    exercise: bool,
) {
    if exercise {
        std::future::pending::<()>().await;
    }
    let mut direct = false;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let current = matches!(
            inspect_active_path_kind(&session.primary),
            TransportPathKind::DirectLan | TransportPathKind::DirectWan
        );
        if current && direct {
            let stage = *state.stage.lock();
            let sidecar_healthy = matches!(
                session.route.snapshot().1,
                QuicConn::Noq(ref conn) if conn.close_reason().is_none()
            );
            if should_yield_active_oob_to_native(stage, sidecar_healthy, true) {
                return;
            }
        }
        direct = current;
    }
}

/// 先终止直连 I/O 并恢复主路由，让排空等待不阻塞业务回退。
pub(crate) fn restore_primary(
    session: &SidecarMux,
    sidecar: Option<&crate::oob_quic_sidecar::DirectQuicSidecar>,
) {
    if let Some(sidecar) = sidecar {
        sidecar.connection().close(0u32.into(), b"failback");
    }
    if matches!(session.route.snapshot().1, QuicConn::Noq(_)) {
        session.switch(QuicConn::Iroh(session.primary.clone()));
    }
}

/// 直连侧车切换媒体路由所需的运行态与权威许可上下文。
pub(crate) struct ActivateSidecarCtx<'a> {
    pub(crate) session: &'a SidecarMux,
    pub(crate) state: &'a State,
    pub(crate) switch_ready_rx: &'a mut watch::Receiver<Option<(u64, u32)>>,
    pub(crate) id: u64,
    pub(crate) initiator: bool,
    pub(crate) sidecar: (
        Arc<crate::oob_quic_sidecar::DirectQuicSidecar>,
        noq::SendStream,
        noq::RecvStream,
    ),
    pub(crate) timing: &'a OobUpgradeTimingConfig,
    pub(crate) permit: CutoverPermit,
    pub(crate) round_permit: RoundPermit,
}

/// 两侧消费同代次主流栅栏后，以权威许可提交媒体路由。
pub(crate) async fn activate(ctx: ActivateSidecarCtx<'_>) -> Result<RoundCompletion, AppError> {
    let ActivateSidecarCtx {
        session,
        state,
        switch_ready_rx,
        id,
        initiator,
        sidecar,
        timing,
        permit,
        round_permit,
    } = ctx;
    let (sidecar, stream, recv) = sidecar;
    if id != round_permit.session_nonce() {
        return Err(AppError::Cancelled("切换轮次与许可不匹配".into()));
    }
    round_permit
        .commit(id, || permit.if_current(|| ()))
        .flatten()
        .ok_or_else(|| AppError::Cancelled("升级许可已撤销".into()))?;
    if let Some(completion) = evaluate_activation_checkpoint(classify_active_path(
        session,
        timing.exercise_loopback_relay,
    ))? {
        return Ok(completion);
    }
    let connection = sidecar.connection().clone();
    let epoch = if initiator {
        (session.route.snapshot().0 + 1) as u32
    } else {
        wait_for_switch_ready(switch_ready_rx, id).await?
    };
    let op = crate::control_writer::WriteOp::Cutover {
        nonce: id,
        epoch,
        stream,
        connection: connection.clone(),
        permit: permit.clone(),
        round_permit: round_permit.clone(),
    };
    tokio::time::timeout(CONTROL_WRITE_BUDGET, session.writer.submit(op))
        .await
        .map_err(|_| AppError::Timeout("切换栅栏写入超出预算".into()))??;
    if initiator && wait_for_switch_ready(switch_ready_rx, id).await? != epoch {
        return Err(AppError::InvalidState("切换代次不匹配".into()));
    }
    if let Some(completion) = evaluate_activation_checkpoint(classify_active_path(
        session,
        timing.exercise_loopback_relay,
    ))? {
        return Ok(completion);
    }
    let route_epoch = round_permit
        .commit(id, || {
            permit.if_current(|| session.route.publish(QuicConn::Noq(connection)))
        })
        .flatten()
        .ok_or_else(|| AppError::Cancelled("升级许可已撤销".into()))?;
    // 路由代次已经提交，队列整理和唤醒不在策略锁内执行。
    session.video.reset_backlogs_for_epoch(route_epoch);
    session.video.wake_all();
    *state.stage.lock() = Stage::ActiveDirect;
    session.serve(&sidecar, id, recv, timing).await;
    Ok(RoundCompletion::Upgraded)
}

/// 从专用 `watch` 通道等待当前轮次匹配的 `DirectSwitchReady` 切换栅栏，免疫 `signals` 队列拥塞。
pub(crate) async fn wait_for_switch_ready(
    rx: &mut watch::Receiver<Option<(u64, u32)>>,
    id: u64,
) -> Result<u32, AppError> {
    loop {
        if let Some((nonce, switch_epoch)) = *rx.borrow_and_update()
            && nonce == id
        {
            return Ok(switch_epoch);
        }
        rx.changed()
            .await
            .map_err(|_| AppError::Cancelled("切换栅栏通道已关闭".into()))?;
    }
}

impl IrohPeerTransport {
    /// 端点已绑定本地策略，此处仅记录对端实际通告的能力位。
    pub fn configure_p2p_upgrade(&self, bits: u64) {
        self.mux.writer.record_remote_features(bits);
        self.mux.refresh_delivery_feedback_enabled();
        if let Some(actor) = &self.upgrade {
            actor.remote_capabilities(bits);
        }
    }
    /// 动态设置打洞上限；零值直接拒绝，保留当前配置。
    pub fn set_p2p_traversal_resource_limit(&self, limit: TraversalResourceLimit) {
        if limit.max_sockets == 0 || limit.max_pps == 0 {
            tracing::warn!("忽略包含零值的打洞资源上限");
            return;
        }
        if let Some(actor) = &self.upgrade {
            actor.set_resource_limit(limit);
        }
    }
    /// 供 Wave 3 组合根读取最近一轮 V3 结构化遥测。
    pub fn last_p2p_v3_telemetry(&self) -> Option<V3RoundTelemetry> {
        self.upgrade.as_ref().and_then(|a| a.last_v3_telemetry())
    }
    /// 业务接收泵只投递信令，网络等待完全由单飞 actor 持有。
    /// 支持 V3 `TraversalV3Offer` 启动，以及在探测、握手与直连活跃期即时唤醒匹配的 `Abort`。
    pub fn handle_p2p_upgrade_signal(&self, msg: Signal) {
        if let Some(actor) = &self.upgrade {
            if let Signal::Abort { session_nonce, .. } = &msg {
                if *actor.state.active_nonce.lock() == Some(*session_nonce) {
                    let _ = actor.abort_tx.send(Some(*session_nonce));
                    let _ = actor.signals.try_send(msg);
                }
                return;
            }
            let negotiated = self.mux.writer.negotiated_traversal();
            let is_offer = matches!(
                &msg,
                Signal::Offer { .. }
                    | Signal::TraversalV2Offer { .. }
                    | Signal::TraversalV3Offer { .. }
            );
            if self.mux.writer.is_primary_poisoned()
                || !actor.policy.borrow().enabled()
                || !negotiated.allows_signal(&msg)
                || (is_offer && (nonce(&msg) == 0 || !offer_matches(negotiated, &msg)))
            {
                if is_offer {
                    actor.record_rejected_offer(&msg);
                }
                return;
            }
            if is_offer {
                if !actor.initiator {
                    actor.reserve(Start::Offer(msg));
                }
            } else if matches!(
                actor.phase(),
                P2pUpgradePhase::Probing | P2pUpgradePhase::UpgradedDirect
            ) {
                if let Signal::DirectSwitchReady {
                    session_nonce,
                    switch_epoch,
                } = msg
                {
                    if *actor.state.active_nonce.lock() == Some(session_nonce) {
                        let _ = actor
                            .switch_ready_tx
                            .send(Some((session_nonce, switch_epoch)));
                    }
                    return;
                }
                let _ = actor.signals.try_send(msg);
            }
        }
    }
    /// 只关闭直连，供链路复位与运行态验证共用。
    pub fn close_direct_path(&self) -> bool {
        if let (_, QuicConn::Noq(conn)) = self.mux.route.snapshot() {
            conn.close(0u32.into(), b"reset direct path");
            true
        } else {
            false
        }
    }
    /// 采样路由、阶段来自当前会话，供 HUD 与 ABR 共用；中继冷却期附带最近一次脱敏原因。
    pub(crate) fn sample_active(
        &self,
        tracker: &mut ConnectionStatsTracker,
    ) -> PeerConnectionStats {
        let (epoch, conn) = self.mux.route.snapshot();
        let mut stats = tracker.sample_route(&conn, epoch);
        stats.p2p_upgrade_phase = self.p2p_upgrade_phase();
        // 强制中转的界面状态必须来自底层真实选路，绝不能只按拨号开关声称“已中转”。
        if let Some(state) = self.force_relay_path_state() {
            let note = match state {
                crate::force_relay::RelayOnlyState::BackupIpPath => {
                    Some("强制中转降级：底层已出现备用直连路径")
                }
                crate::force_relay::RelayOnlyState::Violated => {
                    Some("强制中转失效：已检测到直连业务并断开连接")
                }
                crate::force_relay::RelayOnlyState::RelayOnly
                | crate::force_relay::RelayOnlyState::Finished => None,
            };
            if let Some(note) = note {
                stats.p2p_diagnostics = if stats.p2p_diagnostics.is_empty() {
                    note.to_owned()
                } else {
                    format!("{note} · {}", stats.p2p_diagnostics)
                };
            }
        }
        if let Some(actor) = &self.upgrade
            && stats.path_kind == TransportPathKind::Relay
            && stats.p2p_upgrade_phase != P2pUpgradePhase::UpgradedDirect
        {
            let diagnostic = actor.state.diagnostic.lock().clone();
            if !diagnostic.is_empty() {
                stats.p2p_diagnostics = format!("{} · {diagnostic}", stats.p2p_diagnostics);
            }
        }
        stats
    }
}
