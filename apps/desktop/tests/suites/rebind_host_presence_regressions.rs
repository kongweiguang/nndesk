//! Desktop 重绑定权威清单中的目标 Host 确认回归。
//!
//! @author kongweiguang

use super::*;
use nndesk_ui::UiAppBridge;

/// 构造带角色的服务端设备视图，Host 与 Controller 用例共用同一线缆形状。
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
        "last_seen_at": "2026-12-05T00:00:00Z",
        "online": true
    })
}

/// 读取指定端点当前是否仍被有效策略信任。
fn has_trust(desktop: &Arc<DesktopRuntime>, endpoint: &EndpointIdentity) -> bool {
    desktop
        .host_orchestrator
        .access_policy()
        .trusted_peers
        .iter()
        .any(|record| &record.peer_endpoint == endpoint && !record.revoked)
}

struct DesktopRebindFixture {
    runtime: tokio::runtime::Runtime,
    _dir: TempDir,
    desktop: Arc<DesktopRuntime>,
    bridge: Arc<dyn UiAppBridge>,
    server: Arc<Mutex<SyncMockState>>,
    server_task: tokio::task::JoinHandle<()>,
    remote_ep: EndpointIdentity,
}

/// 建立“旧远端已有动态信任、本机已被 409 解绑”的独立 Desktop 前置状态。
fn desktop_rebind_fixture() -> DesktopRebindFixture {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote endpoint");
    let (url, server, server_task) = runtime.block_on(spawn_sync_mock());
    insert_host(&server, &remote_ep, "Removed-During-Rebind");
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = runtime
        .block_on(DesktopRuntime::start(
            runtime.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    assert!(has_trust(&desktop, &remote_ep), "旧清单初始应建立动态信任");

    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = true;
    bridge
        .sync_account_devices()
        .expect("mark local host unbound");
    assert!(desktop.account_sync.local_host_unbound());
    assert!(
        !has_trust(&desktop, &remote_ep),
        "409 后必须立即撤销动态信任"
    );
    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = false;
    DesktopRebindFixture {
        runtime,
        _dir: dir,
        desktop,
        bridge,
        server,
        server_task,
        remote_ep,
    }
}

impl DesktopRebindFixture {
    /// 按测试约定的有界预算释放 Desktop 与 mock 任务。
    fn shutdown(self) {
        self.runtime
            .block_on(
                self.desktop
                    .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))),
            )
            .expect("shutdown");
        self.server_task.abort();
    }
}

/// 在注册成功后的 fresh list 门控处修改响应，再放行并返回真实重绑结果。
fn rebind_with_list_mutation(
    fixture: &DesktopRebindFixture,
    mutate: impl FnOnce(&mut SyncMockState),
) -> Result<(), String> {
    let (pre_entered_tx, pre_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let pre_release = Arc::new(tokio::sync::Notify::new());
    fixture
        .server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .list_gate = Some((pre_entered_tx, Arc::clone(&pre_release)));
    let bridge = Arc::clone(&fixture.bridge);
    let task = std::thread::spawn(move || bridge.rebind_local_host());
    fixture.runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), pre_entered_rx)
            .await
            .expect("wait pre-rebind list gate")
            .expect("pre-rebind list signal");
    });

    let (post_entered_tx, post_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let post_release = Arc::new(tokio::sync::Notify::new());
    fixture
        .server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .list_gate = Some((post_entered_tx, Arc::clone(&post_release)));
    pre_release.notify_one();
    fixture.runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), post_entered_rx)
            .await
            .expect("wait post-rebind fresh list gate")
            .expect("post-rebind list signal");
    });
    {
        let mut guard = fixture.server.lock().unwrap_or_else(|p| p.into_inner());
        mutate(&mut guard);
    }
    post_release.notify_one();
    task.join().expect("rebind thread join")
}

/// 断言失败重绑保持 Unbound，且旧远端与指定其他设备都不得恢复动态信任。
fn assert_rejected_without_trust(
    fixture: DesktopRebindFixture,
    result: Result<(), String>,
    other_ep: &EndpointIdentity,
    expect_missing_host_error: bool,
) {
    let unbound = fixture.desktop.account_sync.local_host_unbound();
    let old_trust = has_trust(&fixture.desktop, &fixture.remote_ep);
    let other_trust = has_trust(&fixture.desktop, other_ep);
    fixture.shutdown();

    let err = result.expect_err("unconfirmed authoritative list must reject rebind");
    if expect_missing_host_error {
        assert!(err.contains("权威设备清单未包含本机主机"), "err={err}");
    }
    assert!(unbound, "无效权威清单必须保持 Unbound");
    assert!(!old_trust, "旧远端不得恢复动态信任");
    assert!(!other_trust, "其他设备不得因无效重绑清单恢复动态信任");
}

/// 注册后的列表请求失败必须返回错误，并保持 Unbound 与信任撤销。
#[test]
fn desktop_rebind_list_failure_preserves_unbound_and_revokes_trust() {
    let fixture = desktop_rebind_fixture();
    let remote_ep = fixture.remote_ep.clone();
    let result = rebind_with_list_mutation(&fixture, |state| {
        state.fail_list = true;
    });
    assert_rejected_without_trust(fixture, result, &remote_ep, false);
}

/// 空权威清单不得被当作重绑成功。
#[test]
fn desktop_rebind_empty_list_is_not_bound() {
    let fixture = desktop_rebind_fixture();
    let remote_ep = fixture.remote_ep.clone();
    let result = rebind_with_list_mutation(&fixture, |state| {
        state.devices_override = Some(Vec::new());
    });
    assert_rejected_without_trust(fixture, result, &remote_ep, true);
}

/// 清单仅含其他 Host 时不得确认绑定，其他设备的动态信任同样不得恢复。
#[test]
fn desktop_rebind_missing_host_does_not_restore_other_device_trust() {
    let fixture = desktop_rebind_fixture();
    let other_ep = EndpointIdentity::parse("c".repeat(64)).expect("other endpoint");
    let other_for_list = other_ep.clone();
    let result = rebind_with_list_mutation(&fixture, move |state| {
        state.devices_override = Some(vec![device_view(&other_for_list, "Other-Host", "host")]);
    });
    assert_rejected_without_trust(fixture, result, &other_ep, true);
}

/// 目标端点仅以 Controller 角色存在时不得确认 Host 重绑。
#[test]
fn desktop_rebind_controller_only_target_is_not_bound() {
    let fixture = desktop_rebind_fixture();
    let remote_ep = fixture.remote_ep.clone();
    let local_ep = fixture.desktop.endpoint.local_endpoint_id();
    let result = rebind_with_list_mutation(&fixture, move |state| {
        state.devices_override = Some(vec![device_view(
            &local_ep,
            "Local-Controller",
            "controller",
        )]);
    });
    assert_rejected_without_trust(fixture, result, &remote_ep, true);
}
