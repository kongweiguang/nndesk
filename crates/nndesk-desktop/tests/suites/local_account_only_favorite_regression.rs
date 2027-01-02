//! 未登录近期收藏遇到隐藏 `AccountOnly` 行时的安全提升回归。
//!
//! @author kongweiguang

use super::*;

#[test]
fn signed_out_recent_favorite_promotes_hidden_account_row_without_private_data_leak() {
    let rt_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let repo = SqliteDeviceRepository::open(layout.devices_db_path()).expect("repo");
    let endpoint = EndpointIdentity::parse("d".repeat(64)).expect("endpoint");
    let mut hidden = Device::new(
        "Old-Account-Private-Name",
        endpoint.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("hidden device");
    hidden.favorite = true;
    hidden.wol = Some(WakeOnLanConfig {
        mac_address: MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("mac"),
        broadcast_addr: "10.0.0.255".to_string(),
        port: 7,
    });
    hidden.notes = Some("keep-local-notes".to_string());
    hidden.presets.push(QuickLaunchPreset {
        id: Uuid::new_v4(),
        name: "Keep-Preset".to_string(),
        description: "local extension".to_string(),
        profile: StreamProfile::balanced(),
        preferred_display_id: None,
        access_mode: AccessMode::FullControl,
    });
    hidden.quick_apps.push(QuickLaunchApp {
        launch_mode: QuickAppLaunchMode::DesktopQuick,
        app_id: Some("keep.app".to_string()),
        id: Uuid::new_v4(),
        name: "Keep-App".to_string(),
        executable_path: "C:/Tools/keep.exe".to_string(),
        args: Vec::new(),
        icon_key: None,
    });
    let original_id = hidden.id;
    let original_notes = hidden.notes.clone();
    let original_presets = hidden.presets.clone();
    let original_apps = hidden.quick_apps.clone();
    rt_handle.block_on(async {
        repo.save_device(&hidden).await.expect("save hidden row");
        repo.set_device_provenance(original_id, LocalDeviceProvenance::AccountOnly)
            .await
            .expect("mark account only");
    });
    drop(repo);

    let desktop = rt_handle
        .block_on(DesktopRuntime::start(
            rt_handle.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop");
    assert!(
        desktop
            .cached_devices()
            .iter()
            .all(|device| device.id != original_id),
        "隐藏账号行不得出现在未登录缓存"
    );
    let bridge = desktop.ui_bridge();
    // 旧弹窗/直接调用即使持有隐藏行主键，也不得绕过可见本地投影读写该行。
    let hidden_rename = bridge.rename_device(
        original_id,
        "Must-Not-Leak".to_string(),
        bridge.account_snapshot().device_action_context(),
    );
    let hidden_favorite = bridge.toggle_favorite(original_id);
    let hidden_wol = bridge.configure_device_wol(
        original_id,
        Some(WakeOnLanConfig {
            mac_address: MacAddress::parse("11:22:33:44:55:66").expect("mac"),
            broadcast_addr: "192.168.50.255".to_string(),
            port: 9,
        }),
        bridge.account_snapshot().device_action_context(),
    );
    let hidden_preset = bridge.upsert_preset(
        original_id,
        QuickLaunchPreset {
            id: Uuid::new_v4(),
            name: "Must-Not-Persist-Preset".to_string(),
            description: "hidden row write".to_string(),
            profile: StreamProfile::balanced(),
            preferred_display_id: None,
            access_mode: AccessMode::FullControl,
        },
    );
    let hidden_app = bridge.upsert_quick_app(
        original_id,
        QuickLaunchApp {
            launch_mode: QuickAppLaunchMode::DesktopQuick,
            app_id: None,
            id: Uuid::new_v4(),
            name: "Must-Not-Persist-App".to_string(),
            executable_path: "C:/Tools/must-not-persist.exe".to_string(),
            args: Vec::new(),
            icon_key: None,
        },
    );
    let hidden_remove_app = bridge.remove_quick_app(original_id, original_apps[0].id);
    let hidden_remove = bridge.remove_device(
        original_id,
        bridge.account_snapshot().device_action_context(),
    );
    for result in [
        hidden_rename.map(|_| ()),
        hidden_favorite.map(|_| ()),
        hidden_wol.map(|_| ()),
        hidden_preset.map(|_| ()),
        hidden_app.map(|_| ()),
        hidden_remove_app.map(|_| ()),
        hidden_remove,
    ] {
        let err = result.expect_err("隐藏 AccountOnly 行不得进入本地写操作");
        assert!(err.contains("未找到目标设备"), "err={err}");
    }
    let untouched = rt_handle
        .block_on(desktop.device_repo.get_device(original_id))
        .expect("read hidden row")
        .expect("hidden row must remain");
    assert_eq!(untouched.name, "Old-Account-Private-Name");
    assert!(untouched.favorite);
    assert_eq!(untouched.presets, original_presets);
    assert_eq!(untouched.quick_apps, original_apps);

    let ticket = nndesk_session_core::ShareTicket {
        address: nndesk_session_core::ports::transport::PeerAddress {
            endpoint_id: endpoint.clone(),
            relay_url: None,
            direct_addrs: vec!["192.0.2.25:7900".to_string()],
        },
        device_name: Some("Current-Legitimate-Name".to_string()),
        os: Some(DeviceOs::Windows),
    }
    .encode()
    .expect("encode current-source ticket");

    let promoted = bridge
        .toggle_recent_target_favorite(&ticket)
        .expect("promote hidden row")
        .expect("promoted device");
    let stored = rt_handle
        .block_on(desktop.device_repo.get_device(original_id))
        .expect("read promoted row")
        .expect("row must retain primary key");
    let local_visible = rt_handle
        .block_on(desktop.device_repo.list_local_devices())
        .expect("list local devices");
    rt_handle
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");

    assert!(
        promoted.favorite,
        "隐藏行的旧 favorite 不得翻转本次首次收藏"
    );
    assert!(stored.favorite);
    assert_eq!(stored.id, original_id, "必须复用原设备主键");
    assert_eq!(stored.name, "Current-Legitimate-Name");
    assert_ne!(stored.name, "Old-Account-Private-Name");
    assert_eq!(stored.lan_addresses, vec!["192.0.2.25:7900"]);
    assert_eq!(stored.wol, None, "不得把旧账号私有 WoL 带入本地资料");
    assert_eq!(stored.notes, original_notes, "必须保留本地备注");
    assert_eq!(stored.presets, original_presets, "必须保留本地预设");
    assert_eq!(stored.quick_apps, original_apps, "必须保留本地快速应用");
    assert!(
        local_visible.iter().any(|device| device.id == original_id),
        "提升后必须在本地可见列表出现"
    );
}
