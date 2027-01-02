//! 登录身份回滚与跨会话设备删除隔离回归。
//!
//! @author kongweiguang

use super::*;

/// 新登录缺少有效用户标识时必须回滚安装的会话，且不得进入首次强制注册。
#[test]
fn login_without_valid_user_id_rolls_back_before_force_register() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    {
        let mut guard = server.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .users
            .insert("alice".to_string(), "pass-123".to_string());
        guard.user_id_override = Some("  ".to_string());
    }
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let bridge = desktop.ui_bridge();

    let login_error = bridge
        .login_account(&url, "alice", "pass-123")
        .expect_err("missing user id must fail login");
    let snapshot = bridge.account_snapshot();
    let stored_session = rt_handle
        .block_on(desktop.vault.load_secret("nndesk/account/session/v1"))
        .expect("load vault");
    let register_requests = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register_requests
        .len();
    let cached_devices = desktop.cached_devices();
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();

    assert!(
        login_error.contains("用户标识") || login_error.contains("身份"),
        "err={login_error}"
    );
    assert!(!snapshot.signed_in, "无效身份登录必须完整回滚");
    assert!(stored_session.is_none(), "回滚不得残留 Vault 会话");
    assert_eq!(register_requests, 0, "无 Scope 不得执行强制注册");
    assert!(cached_devices.is_empty());
}

/// 账号 A 的旧删除上下文在 401 退出后不得误删同主键的本地设备及级联数据。
#[test]
fn stale_account_delete_context_cannot_delete_shared_local_device_after_401() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("shared remote ep");
    insert_host(&server, &remote_ep, "Account-A-Remote");
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    let mut local = Device::new(
        "Local-Keep",
        remote_ep.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("local device");
    local.presets.push(QuickLaunchPreset {
        id: Uuid::new_v4(),
        name: "Keep-Preset".to_string(),
        description: "must survive stale account delete".to_string(),
        profile: StreamProfile::balanced(),
        preferred_display_id: None,
        access_mode: AccessMode::FullControl,
    });
    local.quick_apps.push(QuickLaunchApp {
        launch_mode: QuickAppLaunchMode::DesktopQuick,
        app_id: Some("keep.app".to_string()),
        id: Uuid::new_v4(),
        name: "Keep-App".to_string(),
        executable_path: "C:/Tools/keep.exe".to_string(),
        args: Vec::new(),
        icon_key: None,
    });
    let device_id = local.id;
    rt_handle.block_on(async {
        desktop
            .device_repo
            .save_device(&local)
            .await
            .expect("save shared local row");
        desktop
            .device_repo
            .set_device_provenance(device_id, LocalDeviceProvenance::ExplicitLocal)
            .await
            .expect("mark explicit local");
    });
    let bridge = desktop.ui_bridge();
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register account A");
    let scope = desktop
        .account_sync
        .active_account_scope()
        .expect("account A scope");
    let account_view = rt_handle
        .block_on(desktop.device_repo.get_account_device(&scope, device_id))
        .expect("query shared account projection")
        .expect("account and local rows must share device id");
    assert_eq!(account_view.endpoint_id, remote_ep);
    let stale_context = bridge.account_snapshot().device_action_context();

    // 令牌失效后的真实同步入口收到 401，并自动清理为 SignedOut。
    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .tokens
        .clear();
    let auth_error = bridge
        .sync_account_devices()
        .expect_err("invalid token must produce 401");
    let signed_out = !bridge.account_snapshot().signed_in;
    let delete_result = bridge.remove_device(device_id, stale_context);
    let local_after = rt_handle
        .block_on(desktop.device_repo.get_device(device_id))
        .expect("query local after stale delete")
        .expect("local row must survive");
    let visible_after = bridge.devices();
    let visible_local = visible_after
        .iter()
        .find(|device| device.id == device_id)
        .cloned();
    let deleted_endpoints = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .deleted_endpoints
        .clone();
    let server_device_remains = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .devices
        .contains_key(remote_ep.as_str());
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();

    assert!(auth_error.contains("unauthorized"), "err={auth_error}");
    assert!(signed_out, "401 必须自动退回 SignedOut");
    let delete_error = delete_result.expect_err("stale account context must be rejected");
    assert!(
        delete_error.contains("账号会话已切换"),
        "err={delete_error}"
    );
    assert_eq!(local_after.name, local.name);
    assert_eq!(local_after.presets, local.presets);
    assert_eq!(local_after.quick_apps, local.quick_apps);
    let visible_local = visible_local.expect("local projection must remain visible");
    assert_eq!(visible_local.name, local.name);
    assert_eq!(visible_local.presets, local.presets);
    assert_eq!(visible_local.quick_apps, local.quick_apps);
    assert!(
        deleted_endpoints.is_empty(),
        "旧账号上下文不得向服务端或本地发起删除"
    );
    assert!(server_device_remains);
}
