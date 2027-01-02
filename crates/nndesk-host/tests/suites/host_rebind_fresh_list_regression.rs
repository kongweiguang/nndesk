//! Host 重绑定与 fresh list 原子提交回归。
//!
//! @author kongweiguang

use super::*;
use nndesk_host::cloud_sync::{HostCloudSyncManager, StoredHostAccountSession};
use nndesk_platform::HostCloudBindingStateDto;
use nndesk_proto::{AccessPolicy, EndpointIdentity};
use nndesk_session_core::ports::transport::TransportEndpoint;
use serde_json::{Value, json};

/// 构造带角色的服务端设备视图，宿主与 Controller 用例共用同一线缆形状。
fn device_view(endpoint: &EndpointIdentity, name: &str, role: &str) -> Value {
    json!({
        "endpoint_id": endpoint.as_str(),
        "name": name,
        "os": "windows",
        "role": role,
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

/// 构造完整账号会话，避免各用例重复拼装可选中继字段。
fn session(url: &str) -> StoredHostAccountSession {
    StoredHostAccountSession {
        server_url: url.to_string(),
        username: "alice".to_string(),
        token: "token-alice".to_string(),
        user_id: Some("user-1".to_string()),
        relay_url: None,
        relay_quic_port: None,
        relay_stun_ports: None,
        relay_quic_cert_pem: None,
        nat_discovery: None,
    }
}

/// 读取指定端点当前是否仍被有效策略信任。
fn has_trust(host: &Arc<HeadlessHostRuntime>, endpoint: &EndpointIdentity) -> bool {
    host.orchestrator()
        .access_policy()
        .trusted_peers
        .iter()
        .any(|record| &record.peer_endpoint == endpoint && !record.revoked)
}

struct RebindFixture {
    _dir: tempfile::TempDir,
    host: Arc<HeadlessHostRuntime>,
    mgr: Arc<HostCloudSyncManager>,
    state: Arc<std::sync::Mutex<HostCloudMockState>>,
    server_task: tokio::task::JoinHandle<()>,
    remote_ep: EndpointIdentity,
}

/// 建立“旧远端已有动态信任、本机已被 409 解绑”的确定性重绑定前置状态。
async fn rebind_fixture() -> RebindFixture {
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote endpoint");
    let (url, state, server_task) = spawn_host_cloud_mock(HostCloudMockState {
        register_name: "Fresh-List-Host".to_string(),
        devices: vec![device_view(&remote_ep, "Removed-During-Rebind", "host")],
        ..HostCloudMockState::default()
    })
    .await;
    let (_dir, host) = start_cloud_test_host().await;
    let mgr = HostCloudSyncManager::new(
        tokio::runtime::Handle::current(),
        Arc::clone(host.vault()),
        Arc::clone(host.endpoint()),
        Arc::clone(host.orchestrator()),
        AccessPolicy::default(),
        true,
        "Initial-Host".to_string(),
    )
    .expect("create manager");
    mgr.store_session_without_sync(session(&url))
        .await
        .expect("store session");
    mgr.sync_and_restart_heartbeat().await;
    assert!(has_trust(&host, &remote_ep), "旧清单初始应建立动态信任");

    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = true;
    mgr.sync_and_restart_heartbeat().await;
    assert_eq!(mgr.binding_state(), HostCloudBindingStateDto::Unbound);
    assert!(!has_trust(&host, &remote_ep), "409 后必须立即撤销动态信任");
    state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = false;
    RebindFixture {
        _dir,
        host,
        mgr,
        state,
        server_task,
        remote_ep,
    }
}

impl RebindFixture {
    /// 按测试约定的有界预算释放 Host、管理器与 mock 任务。
    async fn shutdown(self) {
        self.mgr.shutdown().await;
        self.host
            .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
            .await
            .expect("shutdown host");
        self.server_task.abort();
    }
}

/// 在注册成功后的列表门控处修改响应，再放行并返回真实重绑结果。
async fn rebind_with_list_mutation(
    fixture: &RebindFixture,
    mutate: impl FnOnce(&mut HostCloudMockState),
) -> Result<(), String> {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    fixture
        .state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .list_gate = Some((entered_tx, Arc::clone(&release)));
    let mgr = Arc::clone(&fixture.mgr);
    let task = tokio::spawn(async move {
        mgr.rebind_local_host_and_restart_heartbeat("op-list-matrix")
            .await
    });
    tokio::time::timeout(Duration::from_secs(4), entered_rx)
        .await
        .expect("wait post-register list gate")
        .expect("post-register list signal");
    {
        let mut guard = fixture.state.lock().unwrap_or_else(|p| p.into_inner());
        mutate(&mut guard);
    }
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(4), task)
        .await
        .expect("rebind join timeout")
        .expect("rebind task panicked")
}

/// 断言失败重绑保持 Unbound，且旧远端与指定其他设备都不得恢复动态信任。
async fn assert_rejected_without_trust(
    fixture: RebindFixture,
    result: Result<(), String>,
    other_ep: &EndpointIdentity,
    expect_missing_host_error: bool,
) {
    let binding = fixture.mgr.binding_state();
    let old_trust = has_trust(&fixture.host, &fixture.remote_ep);
    let other_trust = has_trust(&fixture.host, other_ep);
    fixture.shutdown().await;

    let err = result.expect_err("unconfirmed authoritative list must reject rebind");
    if expect_missing_host_error {
        assert!(err.contains("权威设备清单未包含本机主机"), "err={err}");
    }
    assert_eq!(binding, HostCloudBindingStateDto::Unbound);
    assert!(!old_trust, "旧远端不得恢复动态信任");
    assert!(!other_trust, "其他设备不得因无效重绑清单恢复动态信任");
}

/// Host 重绑定必须等注册后的权威清单对账，才能清解绑并恢复动态信任。
#[tokio::test]
async fn host_rebind_waits_for_fresh_list_before_restoring_dynamic_trust() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let fixture = rebind_fixture().await;
    let remote_ep = fixture.remote_ep.clone();
    let local_ep = fixture.host.endpoint().local_endpoint_id();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    fixture
        .state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .list_gate = Some((entered_tx, Arc::clone(&release)));
    let mgr = Arc::clone(&fixture.mgr);
    let task = tokio::spawn(async move {
        mgr.rebind_local_host_and_restart_heartbeat("op-fresh-list")
            .await
    });
    tokio::time::timeout(Duration::from_secs(4), entered_rx)
        .await
        .expect("wait post-register list gate")
        .expect("post-register list signal");

    // 注册 mock 已回写本机 Host；Fresh list 只移除旧远端，保留目标 Host 记录。
    {
        let mut guard = fixture.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .devices
            .retain(|item| item["endpoint_id"].as_str() == Some(local_ep.as_str()));
        assert!(
            guard.devices.iter().any(|item| {
                item["endpoint_id"].as_str() == Some(local_ep.as_str())
                    && item["role"].as_str() == Some("host")
            }),
            "成功路径必须保留本机 Host 记录"
        );
    }
    let binding_while_list_pending = fixture.mgr.binding_state();
    let trust_while_list_pending = has_trust(&fixture.host, &remote_ep);
    release.notify_one();
    let rebind_result = tokio::time::timeout(Duration::from_secs(4), task)
        .await
        .expect("rebind join timeout")
        .expect("rebind task panicked");
    let binding_after_rebind = fixture.mgr.binding_state();
    let trust_after_rebind = has_trust(&fixture.host, &remote_ep);
    fixture.shutdown().await;

    rebind_result.expect("fresh list rebind should succeed");
    assert_eq!(
        binding_while_list_pending,
        HostCloudBindingStateDto::Unbound,
        "注册成功但 fresh list 未对账前必须保持 Unbound"
    );
    assert!(
        !trust_while_list_pending,
        "Host 旧清单不得在列表挂起期间恢复动态信任"
    );
    assert_eq!(binding_after_rebind, HostCloudBindingStateDto::Bound);
    assert!(!trust_after_rebind, "新清单已移除的对端不得恢复信任");
}

/// 注册后的列表请求失败必须返回错误，并保持 Unbound 与信任撤销。
#[tokio::test]
async fn host_rebind_list_failure_preserves_unbound_and_revokes_trust() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let fixture = rebind_fixture().await;
    let remote_ep = fixture.remote_ep.clone();
    let result = rebind_with_list_mutation(&fixture, |state| {
        state.fail_list = true;
    })
    .await;
    assert_rejected_without_trust(fixture, result, &remote_ep, false).await;
}

/// 空权威清单不得被当作重绑成功。
#[tokio::test]
async fn host_rebind_empty_list_is_not_bound() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let fixture = rebind_fixture().await;
    let remote_ep = fixture.remote_ep.clone();
    let result = rebind_with_list_mutation(&fixture, |state| {
        state.devices.clear();
    })
    .await;
    assert_rejected_without_trust(fixture, result, &remote_ep, true).await;
}

/// 清单仅含其他 Host 时不得确认绑定，其他设备的动态信任同样不得恢复。
#[tokio::test]
async fn host_rebind_missing_host_does_not_restore_other_device_trust() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let fixture = rebind_fixture().await;
    let other_ep = EndpointIdentity::parse("c".repeat(64)).expect("other endpoint");
    let other_for_list = other_ep.clone();
    let result = rebind_with_list_mutation(&fixture, move |state| {
        state.devices = vec![device_view(&other_for_list, "Other-Host", "host")];
    })
    .await;
    assert_rejected_without_trust(fixture, result, &other_ep, true).await;
}

/// 目标端点仅以 Controller 角色存在时不得确认 Host 重绑。
#[tokio::test]
async fn host_rebind_controller_only_target_is_not_bound() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let fixture = rebind_fixture().await;
    let remote_ep = fixture.remote_ep.clone();
    let local_ep = fixture.host.endpoint().local_endpoint_id();
    let result = rebind_with_list_mutation(&fixture, move |state| {
        state.devices = vec![device_view(&local_ep, "Local-Controller", "controller")];
    })
    .await;
    assert_rejected_without_trust(fixture, result, &remote_ep, true).await;
}
