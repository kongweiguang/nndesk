//! 旧会话身份恢复、待确认三态与解绑动态信任撤销回归。
//!
//! @author kongweiguang

use super::*;

#[test]
fn legacy_offline_identity_recovers_on_sync_and_never_falls_back_to_local_writes() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let remote_ep = EndpointIdentity::parse("b".repeat(64)).expect("remote ep");
    let local_ep = EndpointIdentity::parse("a".repeat(64)).expect("local ep");
    insert_host(&server, &remote_ep, "Recovered-Remote");
    let (me_entered_tx, me_entered_rx) = tokio::sync::oneshot::channel();
    let me_release = Arc::new(tokio::sync::Notify::new());
    {
        let mut guard = server.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .tokens
            .insert("legacy-token".to_string(), "alice".to_string());
        guard.fail_me = true;
        guard.me_gate = Some((me_entered_tx, Arc::clone(&me_release)));
    }

    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let repo = SqliteDeviceRepository::open(layout.devices_db_path()).expect("repo");
    let mut local = Device::new(
        "Local-Before-Pending",
        local_ep.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("local device");
    local.wol = Some(WakeOnLanConfig {
        mac_address: MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("mac"),
        broadcast_addr: "192.168.1.255".to_string(),
        port: 7,
    });
    let local_id = local.id;
    rt_handle.block_on(async {
        repo.save_device(&local).await.expect("save local");
        repo.set_device_provenance(local_id, LocalDeviceProvenance::ExplicitLocal)
            .await
            .expect("mark local");
    });
    drop(repo);

    // 真实 v0.1.41 会话形状：没有 user_id，也不能靠重启或重新登录补齐身份。
    let legacy_session = json!({
        "server_url": url,
        "username": "alice",
        "token": "legacy-token",
        "relay_url": null
    })
    .to_string();
    let vault = EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    );
    rt_handle
        .block_on(vault.store_secret("nndesk/account/session/v1", legacy_session.as_bytes()))
        .expect("seed legacy session");

    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    // 先让 /auth/me 挂起，安装恢复完成通知，再放行离线响应，全程不依赖墙钟轮询。
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), me_entered_rx)
            .await
            .expect("wait legacy /auth/me gate")
            .expect("me gate signal");
    });
    let restore_completed = Arc::new(tokio::sync::Notify::new());
    let completed_hook = Arc::clone(&restore_completed);
    desktop
        .account_sync
        .set_next_offline_restore_hook_for_test(Arc::new(move || {
            completed_hook.notify_one();
        }));
    me_release.notify_one();
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), restore_completed.notified())
            .await
            .expect("offline restore completion notification");
    });
    assert!(desktop.account_sync.active_account_scope().is_none());
    assert_eq!(
        server.lock().unwrap_or_else(|p| p.into_inner()).me_requests,
        1
    );

    // PendingIdentity 期间读取侧也必须空投影，不能泄漏本地行或旧设备缓存。
    assert!(
        desktop.cached_devices().is_empty(),
        "身份待确认不得保留旧设备缓存"
    );
    let bridge = desktop.ui_bridge();
    assert!(
        bridge.devices().is_empty(),
        "身份待确认不得回退展示本地设备"
    );
    assert!(
        desktop.cached_devices().is_empty(),
        "PendingIdentity 的桥接读取不得重新填充本地缓存"
    );
    let wol = WakeOnLanConfig {
        mac_address: MacAddress::parse("11:22:33:44:55:66").expect("mac"),
        broadcast_addr: "192.168.50.255".to_string(),
        port: 9,
    };
    // 身份待确认期间所有写入入口都必须明确失败，而不是把会话误判为未登录。
    let rename_result = bridge.rename_device(
        local_id,
        "Must-Not-Persist".to_string(),
        bridge.account_snapshot().device_action_context(),
    );
    let favorite_result = bridge.toggle_favorite(local_id);
    let wol_result = bridge.configure_device_wol(
        local_id,
        Some(wol),
        bridge.account_snapshot().device_action_context(),
    );
    let recent_result = bridge.toggle_recent_target_favorite(local_ep.as_str());
    let host_rename_result = bridge.rename_local_device("Must-Not-Persist-Host".to_string());
    let remove_result =
        bridge.remove_device(local_id, bridge.account_snapshot().device_action_context());
    let pending_row = rt_handle
        .block_on(desktop.device_repo.get_device(local_id))
        .expect("read pending local row");

    for result in [
        rename_result.map(|_| ()),
        favorite_result.map(|_| ()),
        wol_result.map(|_| ()),
        recent_result.map(|_| ()),
        host_rename_result.map(|_| ()),
        remove_result,
    ] {
        let err = result.expect_err("pending identity must reject every local fallback");
        assert!(err.contains("身份尚未确认"), "err={err}");
    }
    let pending_row = pending_row.expect("pending operations must not delete local row");
    assert_eq!(pending_row.name, "Local-Before-Pending");
    assert!(!pending_row.favorite);
    assert_eq!(pending_row.wol, local.wol);

    // 网络恢复后，手动同步必须重试 /auth/me、回写 Vault，建立已确认 Scope 并拉取账号设备。
    server.lock().unwrap_or_else(|p| p.into_inner()).fail_me = false;
    bridge
        .sync_account_devices()
        .expect("recover identity on sync");
    let scope = desktop
        .account_sync
        .active_account_scope()
        .expect("identity must recover without restart or relogin");
    assert_eq!(scope.user_id, "u-alice");
    assert_eq!(
        server.lock().unwrap_or_else(|p| p.into_inner()).me_requests,
        2,
        "手动同步必须重试身份补全"
    );
    let raw = rt_handle
        .block_on(desktop.vault.load_secret("nndesk/account/session/v1"))
        .expect("load vault")
        .expect("session present");
    let stored: Value = serde_json::from_slice(&raw).expect("stored session json");
    assert_eq!(stored["user_id"], json!("u-alice"));
    let account_devices = rt_handle
        .block_on(desktop.device_repo.list_account_devices(&scope))
        .expect("list recovered account devices");
    let remote = account_devices
        .iter()
        .find(|device| device.endpoint_id == remote_ep)
        .expect("remote pulled after identity recovery")
        .clone();

    bridge
        .rename_device(
            remote.id,
            "Recovered-Server-First".to_string(),
            bridge.account_snapshot().device_action_context(),
        )
        .expect("server-first mutation after recovery");
    let patch = server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .patch_requests
        .last()
        .cloned()
        .expect("server patch after recovery");
    assert_eq!(patch.0, remote_ep.as_str());
    assert_eq!(patch.1, json!({ "name": "Recovered-Server-First" }));

    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();
}

#[test]
fn device_unbound_immediately_revokes_dynamic_trust_but_preserves_static_trust() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let dynamic_ep = EndpointIdentity::parse("b".repeat(64)).expect("dynamic ep");
    let static_ep = EndpointIdentity::parse("c".repeat(64)).expect("static ep");
    let revoked_ep = EndpointIdentity::parse("d".repeat(64)).expect("revoked ep");
    insert_host(&server, &dynamic_ep, "Dynamic-Remote");
    insert_host(&server, &revoked_ep, "Revoked-Remote");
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
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");

    let has_trust = |endpoint: &EndpointIdentity| {
        desktop
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .any(|record| &record.peer_endpoint == endpoint && !record.revoked)
    };
    assert!(has_trust(&dynamic_ep), "解绑前应存在动态信任");
    let mut base = desktop.host_orchestrator.access_policy();
    base.trusted_peers.push(nndesk_proto::TrustRecord {
        peer_endpoint: static_ep.clone(),
        display_name: "Explicit-Static-Trust".to_string(),
        granted_mode: AccessMode::FullControl,
        trusted_at: Utc::now(),
        expires_at: None,
        revoked: false,
    });
    base.trusted_peers.push(nndesk_proto::TrustRecord {
        peer_endpoint: revoked_ep.clone(),
        display_name: nndesk_proto::SAME_ACCOUNT_HOST_TRUST_LABEL.to_string(),
        granted_mode: AccessMode::FullControl,
        trusted_at: Utc::now(),
        expires_at: None,
        revoked: true,
    });
    desktop
        .account_sync
        .update_base_policy_and_name(base, desktop.cached_settings().device_name)
        .expect("install static trust");
    assert!(has_trust(&static_ep));
    let revoked_before_unbound = has_trust(&revoked_ep);
    let revoked_marker_preserved = desktop
        .host_orchestrator
        .access_policy()
        .trusted_peers
        .iter()
        .any(|record| record.peer_endpoint == revoked_ep && record.revoked);

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let mut guard = server.lock().unwrap_or_else(|p| p.into_inner());
        guard.unbound_register = true;
        guard.list_gate = Some((entered_tx, Arc::clone(&release)));
    }
    let bridge_sync = Arc::clone(&bridge);
    let sync_handle = std::thread::spawn(move || bridge_sync.sync_account_devices());
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), entered_rx)
            .await
            .expect("wait unbound list gate")
            .expect("list gate signal");
    });
    // 409 已处理、设备列表响应仍被门控，此时动态信任必须已经撤销。
    let dynamic_during_unbound = has_trust(&dynamic_ep);
    let static_during_unbound = has_trust(&static_ep);
    let revoked_during_unbound = has_trust(&revoked_ep);
    release.notify_one();
    sync_handle.join().expect("sync thread join").expect("sync");
    let dynamic_after_list = has_trust(&dynamic_ep);
    let static_after_list = has_trust(&static_ep);
    let revoked_after_list = has_trust(&revoked_ep);

    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = false;
    bridge.rebind_local_host().expect("explicit rebind");
    let dynamic_after_rebind = has_trust(&dynamic_ep);
    let static_after_rebind = has_trust(&static_ep);
    let revoked_after_rebind = has_trust(&revoked_ep);
    let unbound_after_rebind = desktop.account_sync.local_host_unbound();
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();

    assert!(!dynamic_during_unbound, "409 后必须立即撤销动态信任");
    assert!(static_during_unbound, "显式静态信任必须保留");
    assert!(!dynamic_after_list, "后续设备列表不得复活动态信任");
    assert!(static_after_list, "列表同步不得删除静态信任");
    assert!(dynamic_after_rebind, "显式重绑成功后应恢复动态信任");
    assert!(static_after_rebind, "重绑定不得丢失静态信任");
    assert!(!revoked_before_unbound, "已撤销静态信任不得被动态记录补活");
    assert!(!revoked_during_unbound);
    assert!(!revoked_after_list);
    assert!(!revoked_after_rebind, "重绑也不得覆盖显式撤销");
    assert!(revoked_marker_preserved, "显式撤销记录本身必须保留");
    assert!(!unbound_after_rebind);
}

/// 重绑定注册成功但 fresh list 尚未返回时，旧清单中的对端不得提前恢复动态信任。
#[test]
fn rebind_restores_dynamic_trust_only_after_fresh_list_reconciles() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (url, server, task) = rt_handle.block_on(spawn_sync_mock());
    let removed_ep = EndpointIdentity::parse("b".repeat(64)).expect("removed remote ep");
    insert_host(&server, &removed_ep, "Removed-During-Rebind");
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
    bridge
        .register_account(&url, "alice", "pass-123", None)
        .expect("register");
    let has_trust = |endpoint: &EndpointIdentity| {
        desktop
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .any(|record| &record.peer_endpoint == endpoint && !record.revoked)
    };
    assert!(has_trust(&removed_ep), "旧清单初始应包含动态信任");

    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = true;
    bridge
        .sync_account_devices()
        .expect("mark local host unbound");
    assert!(desktop.account_sync.local_host_unbound());
    assert!(!has_trust(&removed_ep), "409 解绑必须立即撤销动态信任");
    server
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbound_register = false;

    // 第一道门控暂停注册前探测；安装第二道门控后放行，精确暂停注册后的 fresh list。
    let (pre_entered_tx, pre_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let pre_release = Arc::new(tokio::sync::Notify::new());
    server.lock().unwrap_or_else(|p| p.into_inner()).list_gate =
        Some((pre_entered_tx, Arc::clone(&pre_release)));
    let bridge_rebind = Arc::clone(&bridge);
    let rebind_handle = std::thread::spawn(move || bridge_rebind.rebind_local_host());
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), pre_entered_rx)
            .await
            .expect("wait pre-rebind list gate")
            .expect("pre-rebind list signal");
    });
    let (post_entered_tx, post_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let post_release = Arc::new(tokio::sync::Notify::new());
    {
        let mut guard = server.lock().unwrap_or_else(|p| p.into_inner());
        guard.list_gate = Some((post_entered_tx, Arc::clone(&post_release)));
        guard.devices.remove(removed_ep.as_str());
    }
    pre_release.notify_one();
    rt_handle.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), post_entered_rx)
            .await
            .expect("wait post-rebind fresh list gate")
            .expect("post-rebind list signal");
    });

    // 注册已经成功、后续列表仍挂起：此时只能保持 Unbound，绝不能发布旧清单信任。
    let unbound_while_list_pending = desktop.account_sync.local_host_unbound();
    let trust_while_list_pending = has_trust(&removed_ep);
    post_release.notify_one();
    let rebind_result = rebind_handle.join().expect("rebind thread join");
    let unbound_after_rebind = desktop.account_sync.local_host_unbound();
    let trust_after_rebind = has_trust(&removed_ep);
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");
    task.abort();

    rebind_result.expect("fresh list reconciliation should complete rebind");
    assert!(
        unbound_while_list_pending,
        "注册成功但 fresh list 未对账前必须保持 Unbound"
    );
    assert!(
        !trust_while_list_pending,
        "旧清单中的已移除对端不得在列表挂起期间恢复动态信任"
    );
    assert!(!unbound_after_rebind, "fresh list 对账后才允许清解绑");
    assert!(
        !trust_after_rebind,
        "权威新清单已移除的对端不得恢复动态信任"
    );
}
