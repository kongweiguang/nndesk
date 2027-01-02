//! Host 旧会话身份恢复、解绑信任撤销与重绑目标约束回归。
//!
//! @author kongweiguang

use super::{
    CONTROL_IPC_TEST_LOCK, HostCloudMockState, host_cloud_mock, spawn_host_cloud_mock,
    start_cloud_test_host,
};
use chrono::Utc;
use nndesk_host::{
    HeadlessHostRuntime,
    cloud_sync::{HOST_ACCOUNT_SESSION_VAULT_KEY, HostCloudSyncManager, StoredHostAccountSession},
};
use nndesk_platform::HostCloudBindingStateDto;
use nndesk_proto::{AccessMode, AccessPolicy, EndpointIdentity, TrustRecord};
use nndesk_session_core::{ShutdownDeadline, ports::storage::SecretVault};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// 构造完整旧会话结构，调用方可显式选择是否缺少 `user_id`。
fn session(url: &str, user_id: Option<&str>) -> StoredHostAccountSession {
    StoredHostAccountSession {
        server_url: url.to_string(),
        username: "legacy-user".to_string(),
        token: "legacy-token".to_string(),
        user_id: user_id.map(str::to_owned),
        relay_url: None,
        relay_quic_port: None,
        relay_stun_ports: None,
        relay_quic_cert_pem: None,
        nat_discovery: None,
    }
}

/// 构造 Host 管理器，复用真实测试宿主的 Vault、端点与策略编排器。
fn manager(
    host: &Arc<HeadlessHostRuntime>,
    initial_policy: AccessPolicy,
) -> Arc<HostCloudSyncManager> {
    HostCloudSyncManager::new(
        tokio::runtime::Handle::current(),
        Arc::clone(host.vault()),
        Arc::clone(host.endpoint()),
        Arc::clone(host.orchestrator()),
        initial_policy,
        true,
        "Host-Account-Regression".to_string(),
    )
    .expect("create host cloud manager")
}

/// 构造服务端主机视图，用于验证目录读取与动态信任派生。
fn device_view(endpoint: &EndpointIdentity, name: &str) -> serde_json::Value {
    json!({
        "endpoint_id": endpoint.as_str(),
        "name": name,
        "os": "windows",
        "role": "host",
        "favorite": false,
        "wol_mac": null,
        "wol_broadcast": null,
        "wol_port": null,
        "relay_url": null,
        "direct_addrs": [],
        "last_seen_at": "2026-01-01T00:00:00Z",
        "online": true
    })
}

/// 读取指定端点当前是否仍被有效策略信任。
fn has_trust(host: &Arc<HeadlessHostRuntime>, endpoint: &EndpointIdentity) -> bool {
    host.orchestrator()
        .access_policy()
        .trusted_peers
        .iter()
        .any(|record| &record.peer_endpoint == endpoint && !record.revoked)
}

#[tokio::test]
async fn host_legacy_identity_recovers_on_manual_sync_after_initial_offline_failure() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote ep");
    let (url, state, server_task) = spawn_host_cloud_mock(HostCloudMockState {
        fail_me: true,
        devices: vec![device_view(&remote_ep, "Recovered-Remote")],
        ..host_cloud_mock("Legacy-Host")
    })
    .await;
    let (_dir, host) = start_cloud_test_host().await;
    let legacy = json!({
        "server_url": url,
        "username": "legacy-user",
        "token": "legacy-token",
        "relay_url": null
    });
    host.vault()
        .store_secret(
            HOST_ACCOUNT_SESSION_VAULT_KEY,
            &serde_json::to_vec(&legacy).expect("encode legacy session"),
        )
        .await
        .expect("seed legacy vault");
    let mgr = manager(&host, AccessPolicy::default());

    mgr.restore_saved_session().await;
    // 重入恢复必须被代次守卫拒绝，不得重复 /auth/me、注册或重置派生状态。
    mgr.restore_saved_session().await;
    let offline_registrations = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();
    let offline_me_requests = state.lock().unwrap_or_else(|p| p.into_inner()).me_requests;
    let offline_saved = host
        .vault()
        .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
        .await
        .expect("load offline session")
        .map(|raw| {
            serde_json::from_slice::<StoredHostAccountSession>(&raw).expect("decode session")
        });

    state.lock().unwrap_or_else(|p| p.into_inner()).fail_me = false;
    mgr.sync_and_restart_heartbeat().await;
    let recovered_me_requests = state.lock().unwrap_or_else(|p| p.into_inner()).me_requests;
    let recovered_registrations = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();
    let recovered_saved = host
        .vault()
        .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
        .await
        .expect("load recovered session")
        .map(|raw| {
            serde_json::from_slice::<StoredHostAccountSession>(&raw).expect("decode session")
        });
    let dynamic_after_recovery = has_trust(&host, &remote_ep);
    mgr.shutdown().await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
    server_task.abort();

    assert!(mgr.has_session(), "离线失败不得丢失已保存会话");
    assert_eq!(offline_me_requests, 1);
    assert_eq!(
        offline_registrations, 0,
        "身份待确认时不得注册或把旧会话当成已确认账号"
    );
    assert_eq!(offline_saved.and_then(|saved| saved.user_id), None);
    assert_eq!(
        recovered_me_requests, 2,
        "手动同步必须重试 /auth/me 补全身份"
    );
    assert_eq!(recovered_registrations, 1, "仅恢复后的同步允许注册");
    assert_eq!(
        recovered_saved.and_then(|saved| saved.user_id).as_deref(),
        Some("user-1"),
        "恢复的 user_id 必须回写 Vault"
    );
    assert!(dynamic_after_recovery, "身份确认后应拉取目录并建立动态信任");
}

#[tokio::test]
async fn host_unbound_immediately_revokes_dynamic_trust_and_rebind_restores_it() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let dynamic_ep = EndpointIdentity::parse("b".repeat(64)).expect("dynamic ep");
    let static_ep = EndpointIdentity::parse("c".repeat(64)).expect("static ep");
    let revoked_ep = EndpointIdentity::parse("d".repeat(64)).expect("revoked ep");
    let (url, state, server_task) = spawn_host_cloud_mock(HostCloudMockState {
        devices: vec![
            device_view(&dynamic_ep, "Dynamic-Remote"),
            device_view(&revoked_ep, "Revoked-Remote"),
        ],
        ..host_cloud_mock("Trust-Host")
    })
    .await;
    let (_dir, host) = start_cloud_test_host().await;
    let mut initial_policy = AccessPolicy::default();
    initial_policy.trusted_peers.push(TrustRecord {
        peer_endpoint: static_ep.clone(),
        display_name: "Explicit-Static-Trust".to_string(),
        granted_mode: AccessMode::FullControl,
        trusted_at: Utc::now(),
        expires_at: None,
        revoked: false,
    });
    initial_policy.trusted_peers.push(TrustRecord {
        peer_endpoint: revoked_ep.clone(),
        display_name: nndesk_proto::SAME_ACCOUNT_HOST_TRUST_LABEL.to_string(),
        granted_mode: AccessMode::FullControl,
        trusted_at: Utc::now(),
        expires_at: None,
        revoked: true,
    });
    let mgr = manager(&host, initial_policy);
    mgr.store_session_without_sync(session(&url, Some("user-1")))
        .await
        .expect("store session");
    mgr.sync_and_restart_heartbeat().await;
    assert!(has_trust(&host, &dynamic_ep), "解绑前应存在动态信任");
    assert!(has_trust(&host, &static_ep));
    let revoked_before_unbound = has_trust(&host, &revoked_ep);
    let revoked_marker_preserved = host
        .orchestrator()
        .access_policy()
        .trusted_peers
        .iter()
        .any(|record| record.peer_endpoint == revoked_ep && record.revoked);

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        guard.unbound_register = true;
        guard.list_gate = Some((entered_tx, Arc::clone(&release)));
    }
    let mgr_sync = Arc::clone(&mgr);
    let sync_task = tokio::spawn(async move { mgr_sync.sync_and_restart_heartbeat().await });
    tokio::time::timeout(Duration::from_secs(4), entered_rx)
        .await
        .expect("wait unbound list gate")
        .expect("list gate signal");
    let dynamic_during_unbound = has_trust(&host, &dynamic_ep);
    let static_during_unbound = has_trust(&host, &static_ep);
    let revoked_during_unbound = has_trust(&host, &revoked_ep);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(4), sync_task)
        .await
        .expect("sync join timeout")
        .expect("sync join");
    let dynamic_after_list = has_trust(&host, &dynamic_ep);
    let static_after_list = has_trust(&host, &static_ep);
    let revoked_after_list = has_trust(&host, &revoked_ep);
    let binding_after_list = mgr.binding_state();

    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = false;
    let rebind_result = mgr
        .rebind_local_host_and_restart_heartbeat_for_target("op-rebind", &url, Some("user-1"))
        .await;
    let dynamic_after_rebind = has_trust(&host, &dynamic_ep);
    let static_after_rebind = has_trust(&host, &static_ep);
    let revoked_after_rebind = has_trust(&host, &revoked_ep);
    mgr.shutdown().await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
    server_task.abort();

    assert!(!dynamic_during_unbound, "409 后必须立即撤销动态信任");
    assert!(static_during_unbound, "显式静态信任必须保留");
    assert!(!dynamic_after_list, "继续拉取目录不得复活动态信任");
    assert!(static_after_list);
    assert_eq!(binding_after_list, HostCloudBindingStateDto::Unbound);
    rebind_result.expect("explicit rebind should succeed");
    assert!(dynamic_after_rebind, "显式重绑后应恢复动态信任");
    assert!(static_after_rebind);
    assert!(!revoked_before_unbound, "已撤销静态信任不得被动态记录补活");
    assert!(!revoked_during_unbound);
    assert!(!revoked_after_list);
    assert!(!revoked_after_rebind, "重绑也不得覆盖显式撤销");
    assert!(revoked_marker_preserved, "显式撤销记录本身必须保留");
}

#[tokio::test]
async fn host_rebind_rejects_missing_user_id_until_identity_is_confirmed() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let (url, state, server_task) = spawn_host_cloud_mock(host_cloud_mock("Rebind-Host")).await;
    let (_dir, host) = start_cloud_test_host().await;
    let mgr = manager(&host, AccessPolicy::default());
    mgr.store_session_without_sync(session(&url, None))
        .await
        .expect("store pending session");

    let pending_rebind = mgr
        .rebind_local_host_and_restart_heartbeat_for_target("op-pending", &url, Some("user-1"))
        .await;
    let registrations_after_pending = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();
    mgr.sync_and_restart_heartbeat().await;
    let recovered = host
        .vault()
        .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
        .await
        .expect("load recovered session")
        .map(|raw| {
            serde_json::from_slice::<StoredHostAccountSession>(&raw).expect("decode session")
        });
    let missing_target_rebind = mgr
        .rebind_local_host_and_restart_heartbeat_for_target("op-missing", &url, None)
        .await;
    let valid_rebind = mgr
        .rebind_local_host_and_restart_heartbeat_for_target("op-valid", &url, Some("user-1"))
        .await;
    let final_registrations = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();
    let me_requests = state.lock().unwrap_or_else(|p| p.into_inner()).me_requests;
    mgr.shutdown().await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
    server_task.abort();

    assert!(
        pending_rebind.is_err(),
        "当前会话缺少 user_id 时不得放行重绑：{pending_rebind:?}"
    );
    assert_eq!(registrations_after_pending, 0, "待确认身份不得发出重绑请求");
    assert_eq!(
        recovered.and_then(|saved| saved.user_id).as_deref(),
        Some("user-1"),
        "普通同步应先补全身份"
    );
    assert_eq!(me_requests, 1);
    assert!(
        missing_target_rebind.is_err(),
        "请求缺少 user_id 不得与已确认账号宽松比较：{missing_target_rebind:?}"
    );
    valid_rebind.expect("身份确认且目标完整后应允许重绑");
    assert_eq!(
        final_registrations, 2,
        "只允许普通恢复同步与最终有效重绑两次注册"
    );
}

#[tokio::test]
async fn host_auth_me_identity_mismatch_clears_session_without_registering() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let (url, state, server_task) = spawn_host_cloud_mock(host_cloud_mock("Mismatch-Host")).await;
    let (_dir, host) = start_cloud_test_host().await;
    let mismatched = session(&url, Some("user-other"));
    host.vault()
        .store_secret(
            HOST_ACCOUNT_SESSION_VAULT_KEY,
            &serde_json::to_vec(&mismatched).expect("encode mismatched session"),
        )
        .await
        .expect("seed mismatched session");
    let mgr = manager(&host, AccessPolicy::default());

    mgr.restore_saved_session().await;

    let has_session = mgr.has_session();
    let vault_session = host
        .vault()
        .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
        .await
        .expect("load vault after mismatch");
    let registrations = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();
    mgr.shutdown().await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await
        .expect("shutdown host");
    server_task.abort();

    assert!(!has_session, "token 对应用户变化后必须清理旧身份");
    assert!(vault_session.is_none(), "不匹配会话不得继续留在 Vault");
    assert_eq!(registrations, 0, "身份不匹配不得注册或同步设备");
}
