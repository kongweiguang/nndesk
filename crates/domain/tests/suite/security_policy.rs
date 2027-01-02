//! 安全策略、临时 PIN、防爆破退避、文件传输状态机与端口映射规则领域测试。
//!
//! @author kongweiguang

use chrono::{Duration, Utc};
use nndesk_domain::{
    AccessDecision, AccessMode, AccessPolicy, BruteForceGuard, DEFAULT_TRANSFER_CHUNK_SIZE,
    DomainErrorCode, EndpointIdentity, PortForwardDirection, PortMappingRule, PortProtocol,
    TemporaryPin, TransferDirection, TransferState, TransferTask, TransferTaskSpec, TrustRecord,
};
use uuid::Uuid;

fn peer(name: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_peer_{name}_0123456789")).expect("valid peer")
}

#[test]
fn temporary_pin_verifies_expires_and_consumes_once() {
    let now = Utc::now();
    let mut pin = TemporaryPin::generate_from_entropy([1, 2, 3, 4, 5, 6, 7, 8], now, 60, true)
        .expect("pin generated");
    assert_eq!(pin.code().len(), 6);
    assert!(pin.is_active(now + Duration::seconds(30)));
    assert!(!pin.is_active(now + Duration::seconds(60)));

    let wrong = pin.verify_and_consume("000000", now);
    if pin.code() != "000000" {
        assert_eq!(
            wrong.expect_err("wrong pin rejected").code(),
            DomainErrorCode::PinInvalidOrExpired
        );
    }

    let valid_code = pin.code().to_owned();
    pin.verify_and_consume(&valid_code, now + Duration::seconds(10))
        .expect("first verify succeeds");
    let reuse = pin
        .verify_and_consume(&valid_code, now + Duration::seconds(11))
        .expect_err("single-use pin cannot be reused");
    assert_eq!(reuse.code(), DomainErrorCode::PinInvalidOrExpired);
}

#[test]
fn brute_force_guard_applies_exponential_backoff_and_resets_on_success() {
    let now = Utc::now();
    let policy = AccessPolicy {
        max_auth_failures_before_lockout: 3,
        base_lockout_secs: 5,
        max_lockout_secs: 60,
        ..AccessPolicy::default()
    };
    let attacker = peer("attacker");
    let mut guard = BruteForceGuard::new();

    // 前两次失败尚未达到锁定阈值
    guard.record_failure(&attacker, &policy, now);
    guard.record_failure(&attacker, &policy, now + Duration::seconds(1));
    assert!(
        guard
            .check_allowed(&attacker, now + Duration::seconds(1))
            .is_ok()
    );

    // 第 3 次失败触发 5s 锁定
    guard.record_failure(&attacker, &policy, now + Duration::seconds(2));
    let locked = guard
        .check_allowed(&attacker, now + Duration::seconds(4))
        .expect_err("must be locked");
    assert_eq!(locked.code(), DomainErrorCode::AuthLockedOut);

    // 锁定期过后放行，第 4 次失败升级为 15s 锁定
    assert!(
        guard
            .check_allowed(&attacker, now + Duration::seconds(8))
            .is_ok()
    );
    let rec = guard.record_failure(&attacker, &policy, now + Duration::seconds(8));
    assert_eq!(rec.consecutive_failures, 4);
    assert_eq!(rec.locked_until, Some(now + Duration::seconds(23)));

    // 成功后清零
    guard.record_success(&attacker);
    assert!(guard.record_for(&attacker).is_none());
}

#[test]
fn access_policy_evaluates_trust_and_revocation_and_mode_clamp() {
    let now = Utc::now();
    let trusted = peer("trusted");
    let stranger = peer("stranger");
    let mut policy = AccessPolicy {
        default_access_mode: AccessMode::ViewOnly,
        ..AccessPolicy::default()
    };
    policy.upsert_trust(TrustRecord {
        peer_endpoint: trusted.clone(),
        display_name: "Office Mac".to_owned(),
        granted_mode: AccessMode::FullControl,
        trusted_at: now,
        expires_at: Some(now + Duration::hours(1)),
        revoked: false,
    });

    // 全局限制 ViewOnly 时，即使信任记录给 FullControl 也必须被夹紧为 ViewOnly
    assert_eq!(
        policy.evaluate_peer(&trusted, now),
        AccessDecision::TrustedDirect {
            granted_mode: AccessMode::ViewOnly
        }
    );
    assert_eq!(
        policy.evaluate_peer(&stranger, now),
        AccessDecision::RequireAuthentication {
            max_mode: AccessMode::ViewOnly,
            require_user_confirm: true
        }
    );

    assert!(policy.revoke_trust(&trusted));
    assert!(matches!(
        policy.evaluate_peer(&trusted, now),
        AccessDecision::RequireAuthentication { .. }
    ));

    // 关闭“允许他人远程协助”（allow_incoming = false）后：
    // 未信任的外部节点与已撤销信任的节点必须被拒绝，但仍有效的受信任同账号设备必须继续直连放行。
    let same_account = peer("same_account");
    policy.allow_incoming = false;
    policy.default_access_mode = AccessMode::FullControl;
    policy.upsert_trust(TrustRecord {
        peer_endpoint: same_account.clone(),
        display_name: "My Laptop".to_owned(),
        granted_mode: AccessMode::FullControl,
        trusted_at: now,
        expires_at: None,
        revoked: false,
    });
    assert_eq!(
        policy.evaluate_peer(&same_account, now),
        AccessDecision::TrustedDirect {
            granted_mode: AccessMode::FullControl
        }
    );
    assert!(matches!(
        policy.evaluate_peer(&stranger, now),
        AccessDecision::Denied { .. }
    ));
    assert!(matches!(
        policy.evaluate_peer(&trusted, now),
        AccessDecision::Denied { .. }
    ));
}

#[test]
fn transfer_task_enforces_path_safety_and_blake3_verification() {
    let now = Utc::now();
    let bad = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Upload,
            file_name: "../evil.exe".to_owned(),
            local_path: "C:\\tmp\\evil.exe".to_owned(),
            remote_path: "/tmp/evil.exe".to_owned(),
            total_bytes: 1024,
            chunk_size: DEFAULT_TRANSFER_CHUNK_SIZE,
            expected_blake3: None,
        },
        now,
    )
    .expect_err("path traversal must be rejected");
    assert_eq!(bad.code(), DomainErrorCode::InvalidArgument);

    let expected_hash = [0xABu8; 32];
    let mut task = TransferTask::new(
        TransferTaskSpec {
            direction: TransferDirection::Upload,
            file_name: "report.pdf".to_owned(),
            local_path: "C:\\tmp\\report.pdf".to_owned(),
            remote_path: "/tmp/report.pdf".to_owned(),
            total_bytes: 2048,
            chunk_size: DEFAULT_TRANSFER_CHUNK_SIZE,
            expected_blake3: Some(expected_hash),
        },
        now,
    )
    .expect("valid task");

    task.transition_to(TransferState::InProgress, now)
        .expect("start");
    task.record_progress(1024, now).expect("half");
    assert!((task.progress_ratio() - 0.5).abs() < 1e-6);
    task.record_progress(2048, now).expect("full");
    task.transition_to(TransferState::Verifying, now)
        .expect("verifying");

    let mut corrupted = task.clone();
    let err = corrupted
        .finish_verification([0xCDu8; 32], now)
        .expect_err("digest mismatch must fail");
    assert_eq!(err.code(), DomainErrorCode::IntegrityMismatch);
    assert_eq!(corrupted.state, TransferState::Failed);

    task.finish_verification(expected_hash, now)
        .expect("valid hash completes");
    assert_eq!(task.state, TransferState::Completed);
}

#[test]
fn port_mapping_rule_detects_wildcard_conflicts() {
    let rule_a = PortMappingRule {
        id: Uuid::new_v4(),
        name: "Dev Web".to_owned(),
        protocol: PortProtocol::Tcp,
        direction: PortForwardDirection::LocalToRemote,
        bind_host: "127.0.0.1".to_owned(),
        bind_port: 8080,
        target_host: "127.0.0.1".to_owned(),
        target_port: 3000,
        enabled: true,
    };
    let rule_b = PortMappingRule {
        id: Uuid::new_v4(),
        name: "All Interfaces".to_owned(),
        protocol: PortProtocol::Tcp,
        direction: PortForwardDirection::LocalToRemote,
        bind_host: "0.0.0.0".to_owned(),
        bind_port: 8080,
        target_host: "127.0.0.1".to_owned(),
        target_port: 3001,
        enabled: true,
    };
    let rule_udp = PortMappingRule {
        protocol: PortProtocol::Udp,
        ..rule_b.clone()
    };

    assert!(rule_a.validate().is_ok());
    assert!(rule_a.conflicts_with(&rule_b));
    assert!(!rule_a.conflicts_with(&rule_udp));
}
