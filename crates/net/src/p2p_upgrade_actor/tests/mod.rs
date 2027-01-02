//! 升级许可代次与撤销竞争回归。@author kongweiguang

use super::*;
use crate::p2p_upgrade_path::{
    NETWORK_CHANGE_MIN_COOLDOWN, classify_active_path_kind, evaluate_activation_checkpoint,
    jittered_retry_delay, revoke_pending_cutover, settle_round_result,
    should_yield_active_oob_to_native,
};
use nndesk_proto::FEAT_OOB_P2P_UPGRADE;

/// 排队中的切换许可在强制中继或能力撤销后立即失效，即使随后恢复也不能放行旧轮次。
#[test]
fn cutover_permit_rejects_revoked_or_restored_generation() {
    let (policy, receiver) = tokio::sync::watch::channel(UpgradePolicy {
        local_force_relay: false,
        remote_force_relay: false,
        remote_bits: FEAT_OOB_P2P_UPGRADE,
        revocation: 0,
    });
    let permit = CutoverPermit {
        policy: receiver.clone(),
        revocation: 0,
    };
    assert_eq!(permit.if_current(|| 42), Some(42));

    policy
        .send(UpgradePolicy {
            local_force_relay: true,
            remote_force_relay: false,
            remote_bits: FEAT_OOB_P2P_UPGRADE,
            revocation: 1,
        })
        .unwrap();
    assert_eq!(permit.if_current(|| 42), None);

    // 取消后又恢复资格：代次继续前进，旧许可保持失效。
    policy
        .send(UpgradePolicy {
            local_force_relay: false,
            remote_force_relay: false,
            remote_bits: FEAT_OOB_P2P_UPGRADE,
            revocation: 1,
        })
        .unwrap();
    assert_eq!(permit.if_current(|| 42), None);

    let (policy, receiver) = tokio::sync::watch::channel(UpgradePolicy {
        local_force_relay: false,
        remote_force_relay: false,
        remote_bits: FEAT_OOB_P2P_UPGRADE,
        revocation: 2,
    });
    let permit = CutoverPermit {
        policy: receiver,
        revocation: 2,
    };
    policy
        .send(UpgradePolicy {
            local_force_relay: false,
            remote_force_relay: false,
            remote_bits: 0,
            revocation: 3,
        })
        .unwrap();
    assert_eq!(permit.if_current(|| ()), None);
}

/// 实际切换入口必须拒绝错误轮次号和已撤销许可，不能写入栅栏或安装直连写端。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cutover_entry_rejects_wrong_nonce_and_revoked_round() {
    use crate::{
        control_plane::ControlPlane,
        oob_punch_engine::OobPunchSuccess,
        oob_quic_sidecar::{
            DirectQuicSidecar, generate_ephemeral_sidecar_identity, sidecar_transport_config,
        },
    };
    use nndesk_proto::PunchMode;

    let socket = || {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        socket
    };
    let local = socket();
    let remote = socket();
    let local_addr = local.local_addr().unwrap();
    let remote_addr = remote.local_addr().unwrap();
    let punched = |socket, local_addr, remote_addr| OobPunchSuccess {
        socket,
        local_addr,
        remote_addr,
        rtt: Duration::from_millis(1),
        mode: PunchMode::ConeDirect,
    };
    let local_id = generate_ephemeral_sidecar_identity().unwrap();
    let remote_id = generate_ephemeral_sidecar_identity().unwrap();
    let (direct, peer) = tokio::join!(
        DirectQuicSidecar::establish_client(
            punched(local, local_addr, remote_addr),
            &local_id,
            remote_id.cert_sha256,
            sidecar_transport_config(),
            Duration::from_secs(3),
        ),
        DirectQuicSidecar::establish_server(
            punched(remote, remote_addr, local_addr),
            &remote_id,
            local_id.cert_sha256,
            sidecar_transport_config(),
            Duration::from_secs(3),
        )
    );
    let direct = direct.unwrap();
    let peer = peer.unwrap();
    let (_policy, receiver) = tokio::sync::watch::channel(UpgradePolicy {
        local_force_relay: false,
        remote_force_relay: false,
        remote_bits: FEAT_OOB_P2P_UPGRADE,
        revocation: 0,
    });
    let cutover = CutoverPermit {
        policy: receiver,
        revocation: 0,
    };
    let traversal = NegotiatedTraversalState::new(false);
    traversal.record_local_published_features(FEAT_OOB_P2P_UPGRADE);
    traversal.record_remote_features(FEAT_OOB_P2P_UPGRADE);
    let round = traversal.issue_round_permit(123).unwrap();
    let control = ControlPlane::pending();
    let (stream, _) = direct.connection().open_bi().await.unwrap();
    let result = control
        .cutover_checked(crate::control_cutover::CutoverParams {
            nonce: 124,
            epoch: 1,
            stream,
            connection: direct.connection().clone(),
            permit: &cutover,
            round_permit: &round,
            primary_poisoned: None,
        })
        .await;
    assert!(matches!(result, Err(AppError::Cancelled(_))));
    round.revoke();
    let (stream, _) = direct.connection().open_bi().await.unwrap();
    let result = control
        .cutover_checked(crate::control_cutover::CutoverParams {
            nonce: 123,
            epoch: 1,
            stream,
            connection: direct.connection().clone(),
            permit: &cutover,
            round_permit: &round,
            primary_poisoned: None,
        })
        .await;
    assert!(matches!(result, Err(AppError::Cancelled(_))));
    assert!(control.business_write_lock.lock().await.is_none());
    tokio::join!(direct.close(b"done"), peer.close(b"done"));
}

/// 原生直连接管必须提升撤销代次：已排队的 `WriteOp::Cutover` 拿到旧代次许可后不得再安装直连写端
/// （pre-release 审计 P1-09）。
#[test]
fn native_takeover_revocation_invalidates_queued_cutover_permit() {
    let (policy, receiver) = tokio::sync::watch::channel(UpgradePolicy {
        local_force_relay: false,
        remote_force_relay: false,
        remote_bits: FEAT_OOB_P2P_UPGRADE,
        revocation: 7,
    });
    let queued = CutoverPermit {
        policy: receiver.clone(),
        revocation: 7,
    };
    assert_eq!(queued.if_current(|| ()), Some(()), "排队瞬间许可仍然有效");

    // 模拟 actor 在原生直连接管分支里执行撤销。
    revoke_pending_cutover(&policy);

    let current = *policy.borrow();
    assert_eq!(current.revocation, 8);
    assert!(
        current.enabled(),
        "撤销只提升代次，不得把自动升级能力一并关掉"
    );
    assert_eq!(
        queued.if_current(|| ()),
        None,
        "已排队的切换许可必须立即失效"
    );
}

/// 未选中任何路径时，即使连接上已出现直连候选，也必须归约为 `Connecting`，
/// 避免 P2P 升级状态机提前把候选路径当成原生直连而取消/接管轮次。
#[test]
fn unselected_candidate_path_is_treated_as_connecting() {
    use crate::stats::active_path_kind_for_selection;
    use nndesk_proto::TransportPathKind;

    for candidate in [
        TransportPathKind::DirectLan,
        TransportPathKind::DirectWan,
        TransportPathKind::Relay,
    ] {
        assert_eq!(
            active_path_kind_for_selection(false, candidate),
            TransportPathKind::Connecting
        );
        assert_eq!(active_path_kind_for_selection(true, candidate), candidate);
    }
}

/// 原生直连接管属于成功收敛：必须清零连续失败预算且不发送 `Abort`，
/// 这样后续回退到 Relay 再探测失败时仍从第一级快速退避重试。
#[test]
fn native_direct_takeover_resets_failure_budget_without_abort() {
    let mut failures = 3usize;
    let settled = settle_round_result(Ok(RoundCompletion::NativeDirect), &mut failures, true);
    assert_eq!(failures, 0, "原生直连接管必须清零失败预算");
    assert_eq!(settled.reason, "原生直连接管");
    assert!(settled.started_direct);
    assert!(!settled.send_abort, "成功收敛不得发送 Abort");
    assert!(settled.reset_trigger, "下一次维护轮次应重置为自动首试");

    let next = settle_round_result(
        Err(AppError::Transport("probe failed".into())),
        &mut failures,
        true,
    );
    assert_eq!(failures, 1, "回退后首次失败只累计一级预算");
    assert_eq!(next.reason, "传输验证失败");
    assert!(!next.started_direct);
    assert!(next.send_abort);
    assert!(!next.reset_trigger);
}

/// 区分已选中直连、已选中中继与 `Connecting`：未选路阶段绝不能被当成原生直连接管成功。
#[test]
fn connecting_path_is_never_classified_as_native_direct() {
    use nndesk_proto::TransportPathKind;

    assert_eq!(
        classify_active_path_kind(TransportPathKind::Connecting, false),
        ActivePathClass::Connecting
    );
    assert_eq!(
        classify_active_path_kind(TransportPathKind::Relay, false),
        ActivePathClass::Relay
    );
    assert_eq!(
        classify_active_path_kind(TransportPathKind::DirectLan, false),
        ActivePathClass::Direct
    );
    assert_eq!(
        classify_active_path_kind(TransportPathKind::DirectWan, false),
        ActivePathClass::Direct
    );
    assert_eq!(
        classify_active_path_kind(TransportPathKind::Connecting, true),
        ActivePathClass::Relay,
        "隔离环回演练固定按中继语义运行"
    );

    assert_eq!(
        evaluate_activation_checkpoint(ActivePathClass::Relay).unwrap(),
        None
    );
    assert!(!matches!(
        evaluate_activation_checkpoint(ActivePathClass::Connecting),
        Ok(Some(RoundCompletion::NativeDirect))
    ));

    // Connecting 取消属于失败路径：累加失败预算并发送 Abort，绝不能借 NativeDirect 清零。
    let mut failures = 4usize;
    let connecting_result = match evaluate_activation_checkpoint(ActivePathClass::Connecting) {
        Ok(completion) => panic!("Connecting 不得产出成功收敛: {completion:?}"),
        Err(err) => Err(err),
    };
    let settled = settle_round_result(connecting_result, &mut failures, true);
    assert_eq!(failures, 5);
    assert!(settled.send_abort);
    assert!(!settled.reset_trigger);
    assert!(!settled.started_direct);
}

/// `activate()` 两处切换栅栏检查点发现已选直连时都必须走同一成功收敛结算：
/// 清零非零失败预算、不发送 Abort、重置自动首试触发标记。
#[test]
fn native_direct_takeover_at_both_activation_checkpoints_resets_failure_budget() {
    for checkpoint in ["切换栅栏写入前", "切换代次核验后"] {
        let mut failures = 6usize;
        let outcome = evaluate_activation_checkpoint(ActivePathClass::Direct)
            .unwrap()
            .unwrap_or_else(|| panic!("{checkpoint} 应判定为原生直连接管"));
        let settled = settle_round_result(Ok(outcome), &mut failures, true);
        assert_eq!(failures, 0, "{checkpoint} 接管后必须清零失败预算");
        assert_eq!(settled.reason, "原生直连接管");
        assert!(settled.started_direct);
        assert!(!settled.send_abort);
        assert!(settled.reset_trigger);
    }
}

/// 策略撤销导致的轮次取消不增加失败预算，但仍须向对端发送中止信令，
/// 保留 `force_relay` 与能力撤销的即时阻断语义。
#[test]
fn revoked_failure_preserves_budget_and_sends_abort() {
    let mut failures = 2usize;
    let settled = settle_round_result(
        Err(AppError::Cancelled("升级许可已撤销".into())),
        &mut failures,
        false,
    );
    assert_eq!(failures, 2, "策略撤销不得累加失败预算");
    assert_eq!(settled.reason, "策略撤销");
    assert!(!settled.started_direct);
    assert!(settled.send_abort);
    assert!(!settled.reset_trigger);
}

/// 验证 32 槽 `signals` 队列被候选风暴打满时，专用 `switch_ready` watch 通道仍能立即
/// 交付匹配轮次的 `DirectSwitchReady` 切换栅栏并忽略旧轮次号。
#[tokio::test]
async fn direct_switch_ready_delivered_under_full_signals_queue() {
    use nndesk_proto::P2pUpgradeMessage as Signal;

    let (signals_tx, _signals_rx) = tokio::sync::mpsc::channel::<Signal>(32);
    for i in 0..32u64 {
        signals_tx
            .try_send(Signal::Ready { session_nonce: i })
            .expect("fill 32-slot signals queue");
    }
    assert!(
        signals_tx
            .try_send(Signal::DirectSwitchReady {
                session_nonce: 99,
                switch_epoch: 7,
            })
            .is_err(),
        "signals 队列满载时普通信令通道必然拒绝投递"
    );

    let (switch_ready_tx, mut switch_ready_rx) = tokio::sync::watch::channel(None::<(u64, u32)>);
    // 先投入过期轮次栅栏，验证消费者不会误接受旧 nonce。
    switch_ready_tx.send_replace(Some((42, 1)));
    let waiter = tokio::spawn(async move {
        crate::p2p_upgrade_exec::wait_for_switch_ready(&mut switch_ready_rx, 99).await
    });
    tokio::task::yield_now().await;
    switch_ready_tx.send_replace(Some((99, 7)));
    let epoch = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .expect("switch_ready waiter must not hang")
        .expect("join waiter")
        .expect("valid switch epoch");
    assert_eq!(epoch, 7);
}

mod tests_waiting;
