//! SQLite 规范 Schema v1 账号归属、孤儿清理、服务端权威字段与容错画质配置回归测试。
//!
//! @author kongweiguang

use std::error::Error;

use chrono::Utc;
use nndesk_application::ports::storage::DeviceRepository;
use nndesk_domain::{
    AccessMode, AccountHostSnapshot, AccountScope, BitrateMode, Device, DeviceOs, DeviceStatus,
    EndpointIdentity, LocalDeviceProvenance, MacAddress, QuickLaunchApp, QuickLaunchPreset,
    StreamProfile, WakeOnLanConfig,
};
use nndesk_infrastructure::{CURRENT_DEVICE_DB_SCHEMA_VERSION, SqliteDeviceRepository};
use rusqlite::{Connection, params};
use tempfile::tempdir;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

/// 构造领域层认可的测试节点标识。
fn endpoint(raw: &str) -> EndpointIdentity {
    EndpointIdentity::parse(raw).expect("valid endpoint")
}

/// 构造带有完整服务器字段的账号主机快照。
fn host(
    id: &str,
    name: &str,
    favorite: bool,
    wol: Option<WakeOnLanConfig>,
    online: bool,
) -> AccountHostSnapshot {
    AccountHostSnapshot {
        endpoint_id: endpoint(id),
        name: name.to_owned(),
        os: DeviceOs::Windows,
        favorite,
        wol,
        relay_url: Some("https://relay.example.test".to_owned()),
        direct_addrs: vec!["192.0.2.10:4433".to_owned()],
        online,
        last_seen_at: Some(Utc::now()),
    }
}

/// 验证规范 Schema v5 表结构、去重索引、缺失外键索引与二态来源默认值。
#[tokio::test]
async fn canonical_schema_v1_invariants_and_indexes() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("canonical.sqlite");
    let repo = SqliteDeviceRepository::open(&path)?;
    assert_eq!(CURRENT_DEVICE_DB_SCHEMA_VERSION, 5);
    assert_eq!(repo.schema_version().await?, 5);

    let conn = Connection::open(&path)?;
    let has_index = |name: &str| -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
            [name],
            |row| row.get(0),
        )
    };
    assert!(
        !has_index("idx_devices_endpoint_id")?,
        "endpoint_id 已为 UNIQUE，不得再建冗余索引"
    );
    assert!(
        !has_index("idx_account_devices_scope")?,
        "(server_url, user_id) 已为主键前缀，不得再建冗余索引"
    );
    assert!(
        has_index("idx_account_devices_device_id")?,
        "account_devices(device_id) 必须建外键索引"
    );
    let migration_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
        [CURRENT_DEVICE_DB_SCHEMA_VERSION],
        |row| row.get(0),
    )?;
    assert_eq!(migration_count, 1);

    let device = Device::new(
        "本地默认",
        endpoint("local-default-0001"),
        DeviceOs::Linux,
        Utc::now(),
    )?;
    repo.save_device(&device).await?;
    let provenance: String = conn.query_row(
        "SELECT local_provenance FROM devices WHERE id = ?1",
        [device.id.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(provenance, "local");
    Ok(())
}

/// 确认账号 A/B 隔离、A→B→A 复用主键保留本地资料，且纯 `account_only` 孤儿行在清理后被自动回收。
#[tokio::test]
async fn account_reconciliation_isolated_and_cleans_orphan_account_only_rows() -> TestResult {
    let dir = tempdir()?;
    let repo = SqliteDeviceRepository::open(dir.path().join("accounts.sqlite"))?;
    let now = Utc::now();
    let account_a = AccountScope::new("HTTPS://SERVER.EXAMPLE/", "alice");
    let account_b = AccountScope::new("https://server.example", "bob");
    let endpoint_id = endpoint("shared-host-0001");
    let mut local = Device::new("My local label", endpoint_id.clone(), DeviceOs::Linux, now)?;
    local.notes = Some("local notes survive account changes".to_owned());
    local.quick_apps.push(QuickLaunchApp {
        id: Uuid::new_v4(),
        launch_mode: Default::default(),
        app_id: Some("studio.editor".to_owned()),
        name: "Editor".to_owned(),
        executable_path: "C:/Apps/editor.exe".to_owned(),
        args: vec!["--safe".to_owned()],
        icon_key: None,
    });
    local.presets.push(QuickLaunchPreset {
        id: Uuid::new_v4(),
        name: "Local preset".to_owned(),
        description: "kept during sync".to_owned(),
        profile: StreamProfile::office_true_color(),
        preferred_display_id: Some(1),
        access_mode: AccessMode::FullControl,
    });
    repo.save_device(&local).await?;
    repo.set_device_provenance(local.id, LocalDeviceProvenance::ExplicitLocal)
        .await?;

    let custom_wol = WakeOnLanConfig {
        mac_address: MacAddress::parse("AA:BB:CC:DD:EE:FF")?,
        broadcast_addr: "192.0.2.255".to_owned(),
        port: 9876,
    };
    let first_a = host(
        endpoint_id.as_str(),
        "Account A host",
        true,
        Some(custom_wol.clone()),
        true,
    );
    let synced_a = repo
        .reconcile_account_hosts(&account_a, std::slice::from_ref(&first_a), now)
        .await?;
    assert_eq!(synced_a[0].id, local.id);
    assert_eq!(synced_a[0].name, "Account A host");
    assert!(synced_a[0].favorite);
    assert_eq!(synced_a[0].wol, Some(custom_wol.clone()));
    assert_eq!(synced_a[0].notes, local.notes);
    assert_eq!(synced_a[0].quick_apps, local.quick_apps);
    assert_eq!(synced_a[0].presets, local.presets);

    let account_only = host("account-only-0001", "Account B only", false, None, false);
    let account_only_with_note = host(
        "account-only-note-0001",
        "Account B noted",
        false,
        None,
        false,
    );
    let second_b = host(endpoint_id.as_str(), "Account B name", false, None, false);
    let synced_b = repo
        .reconcile_account_hosts(
            &account_b,
            &[
                second_b.clone(),
                account_only.clone(),
                account_only_with_note.clone(),
            ],
            now,
        )
        .await?;
    assert_eq!(synced_b.len(), 3);
    assert_eq!(synced_b[0].id, local.id);

    // 给第二台纯账号主机写入本地备注，确保清理孤儿时保留有用户资料的记录。
    let noted_id = synced_b
        .iter()
        .find(|d| d.endpoint_id == account_only_with_note.endpoint_id)
        .expect("noted device")
        .id;
    {
        let conn = Connection::open(repo.db_path())?;
        conn.execute(
            "UPDATE devices SET notes = 'keep-user-note' WHERE id = ?1",
            params![noted_id.to_string()],
        )?;
    }

    let local_devices = repo.list_local_devices().await?;
    assert_eq!(local_devices.len(), 1);
    assert_eq!(local_devices[0].id, local.id);

    let emptied = repo.reconcile_account_hosts(&account_a, &[], now).await?;
    assert!(emptied.is_empty());
    assert!(repo.list_account_devices(&account_a).await?.is_empty());
    assert_eq!(repo.list_account_devices(&account_b).await?.len(), 3);

    repo.clear_account_scope(&account_b).await?;
    assert!(repo.list_account_devices(&account_b).await?.is_empty());
    assert!(
        !repo
            .remove_single_account_host(&account_b, &account_only.endpoint_id)
            .await?
    );

    let retained = repo
        .get_device(local.id)
        .await?
        .expect("local device row retained");
    assert_eq!(
        retained.notes.as_deref(),
        Some("local notes survive account changes")
    );
    assert_eq!(retained.quick_apps, local.quick_apps);
    assert_eq!(retained.presets, local.presets);

    let conn = Connection::open(repo.db_path())?;
    let provenance: String = conn.query_row(
        "SELECT local_provenance FROM devices WHERE id = ?1",
        [local.id.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(provenance, "local");
    let orphan_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM devices WHERE endpoint_id = ?1",
        [account_only.endpoint_id.as_str()],
        |row| row.get(0),
    )?;
    assert_eq!(
        orphan_count, 0,
        "无本地资料的 account_only 孤儿行必须被清理"
    );
    let noted_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM devices WHERE endpoint_id = ?1",
        [account_only_with_note.endpoint_id.as_str()],
        |row| row.get(0),
    )?;
    assert_eq!(noted_count, 1, "保留本地备注的 account_only 行不得被误删");
    Ok(())
}

/// 确认单条解绑会回收孤儿 `account_only` 行，且仍被其他账号引用时不会误删。
#[tokio::test]
async fn single_host_remove_cleans_orphan_only_when_unreferenced() -> TestResult {
    let dir = tempdir()?;
    let repo = SqliteDeviceRepository::open(dir.path().join("single.sqlite"))?;
    let scope_a = AccountScope::new("https://single.example/", "alice");
    let scope_b = AccountScope::new("https://single.example/", "bob");
    let snapshot = host("single-host-0001", "Single host", true, None, true);
    let created = repo
        .upsert_single_account_host(&scope_a, &snapshot, Utc::now())
        .await?;
    repo.upsert_single_account_host(&scope_b, &snapshot, Utc::now())
        .await?;

    assert!(
        repo.remove_single_account_host(&scope_a, &snapshot.endpoint_id)
            .await?
    );
    assert!(
        repo.get_device(created.id).await?.is_some(),
        "仍被账号 B 引用时必须保留共享设备行"
    );

    assert!(
        repo.remove_single_account_host(&scope_b, &snapshot.endpoint_id)
            .await?
    );
    assert!(
        repo.get_device(created.id).await?.is_none(),
        "无任何账号引用且无本地资料时必须清理孤儿 account_only 行"
    );
    assert!(repo.list_local_devices().await?.is_empty());
    Ok(())
}

/// 确认账号同步只写 `account_devices`，绝不覆盖 `local` 设备行或跨账号串改。
#[tokio::test]
async fn account_sync_never_overwrites_local_device_and_scopes_single_lookup() -> TestResult {
    let dir = tempdir()?;
    let repo = SqliteDeviceRepository::open(dir.path().join("isolation.sqlite"))?;
    let now = Utc::now();
    let account_a = AccountScope::new("https://a.example/", "alice");
    let account_b = AccountScope::new("https://a.example/", "bob");
    let endpoint_id = endpoint("local-workstation-0001");

    let mac_a = MacAddress::parse("AA:BB:CC:DD:EE:01")?;
    let mac_b = MacAddress::parse("AA:BB:CC:DD:EE:02")?;
    let mac_c = MacAddress::parse("AA:BB:CC:DD:EE:03")?;
    let local_wol = WakeOnLanConfig {
        mac_address: mac_a,
        broadcast_addr: "192.168.1.255".into(),
        port: 9,
    };
    let mut local = Device::new("家里电脑", endpoint_id.clone(), DeviceOs::Windows, now)?;
    local.favorite = false;
    local.wol = Some(local_wol.clone());
    local.notes = Some("本地备注".into());
    local.quick_apps.push(QuickLaunchApp {
        id: Uuid::new_v4(),
        launch_mode: Default::default(),
        app_id: Some("local.app".into()),
        name: "本地应用".into(),
        executable_path: "C:/Apps/local.exe".into(),
        args: vec!["--local".into()],
        icon_key: None,
    });
    local.presets.push(QuickLaunchPreset {
        id: Uuid::new_v4(),
        name: "本地预设".into(),
        description: "账号同步不可覆盖".into(),
        profile: StreamProfile::office_true_color(),
        preferred_display_id: Some(0),
        access_mode: AccessMode::FullControl,
    });
    repo.save_device(&local).await?;
    repo.set_device_provenance(local.id, LocalDeviceProvenance::ExplicitLocal)
        .await?;

    let host_a = host(
        endpoint_id.as_str(),
        "A 的工作站",
        true,
        Some(WakeOnLanConfig {
            mac_address: mac_b,
            broadcast_addr: "192.168.2.255".into(),
            port: 9,
        }),
        true,
    );
    repo.reconcile_account_hosts(&account_a, std::slice::from_ref(&host_a), now)
        .await?;

    let host_b = host(
        endpoint_id.as_str(),
        "B 的主机",
        false,
        Some(WakeOnLanConfig {
            mac_address: mac_c,
            broadcast_addr: "192.168.3.255".into(),
            port: 7,
        }),
        false,
    );
    repo.reconcile_account_hosts(&account_b, std::slice::from_ref(&host_b), now)
        .await?;

    let still_a = repo
        .get_account_device(&account_a, local.id)
        .await?
        .expect("account A still bound");
    assert_eq!(still_a.name, "A 的工作站");
    assert!(still_a.favorite);
    assert_eq!(still_a.status, DeviceStatus::Online);
    assert_eq!(
        still_a.wol.as_ref().map(|wol| &wol.mac_address),
        Some(&mac_b)
    );
    let fetched_b = repo
        .get_account_device(&account_b, local.id)
        .await?
        .expect("account B device by id");
    assert_eq!(fetched_b.name, "B 的主机");
    assert!(!fetched_b.favorite);
    assert_eq!(fetched_b.status, DeviceStatus::Offline);
    assert_eq!(
        fetched_b.wol.as_ref().map(|wol| &wol.mac_address),
        Some(&mac_c)
    );

    repo.clear_account_scope(&account_a).await?;
    let locals = repo.list_local_devices().await?;
    assert_eq!(locals.len(), 1);
    assert_eq!(locals[0].name, "家里电脑");
    assert_eq!(locals[0].wol, Some(local_wol));
    Ok(())
}

/// 验证单列原子更新 `update_device_default_profile` 与损坏画质 JSON 的容错回退。
#[tokio::test]
async fn update_default_profile_atomic_and_tolerant_decode() -> TestResult {
    let dir = tempdir()?;
    let repo = SqliteDeviceRepository::open(dir.path().join("profile.sqlite"))?;
    let ep = endpoint("profile-node-0001");
    let mut device = Device::new("画质主机", ep.clone(), DeviceOs::Windows, Utc::now())?;
    device.notes = Some("untouched".to_owned());
    repo.save_device(&device).await?;

    let mut custom = StreamProfile::high_refresh_game();
    custom.bitrate_mode = BitrateMode::Custom;
    custom.max_bitrate_kbps = 88_000;
    assert!(repo.update_device_default_profile(&ep, &custom).await?);
    assert!(
        !repo
            .update_device_default_profile(&endpoint("missing-node-0001"), &custom)
            .await?
    );

    let reloaded = repo.get_device(device.id).await?.expect("reloaded");
    assert_eq!(reloaded.default_profile, custom);
    assert_eq!(reloaded.notes.as_deref(), Some("untouched"));

    // 写入畸形 JSON，验证 list_devices 不会整表失败且回退默认配置。
    let conn = Connection::open(repo.db_path())?;
    conn.execute(
        "UPDATE devices SET default_profile_json = '{not-valid-json' WHERE id = ?1",
        params![device.id.to_string()],
    )?;
    let devices = repo.list_devices().await?;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].default_profile, StreamProfile::default());
    Ok(())
}
