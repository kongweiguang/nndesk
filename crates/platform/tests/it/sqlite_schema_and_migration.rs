//! 真实文件 SQLite Schema v5 并发初始化与旧版 v1~v4 无损收敛回归测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    path::Path,
    sync::{Arc, Barrier},
};

use nndesk_core::ports::storage::DeviceRepository;
use nndesk_platform::{CURRENT_DEVICE_DB_SCHEMA_VERSION, SqliteDeviceRepository};
use nndesk_proto::QuickAppLaunchMode;
use rusqlite::{Connection, params};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

const NOW: &str = "2026-12-30T10:00:00Z";
const DEFAULT_PROFILE_JSON: &str = r#"{"target_fps":60,"max_bitrate_kbps":12000,"codec":"auto","chroma":"yuv420","bitrate_mode":"vbr","enable_audio":true,"enable_hdr":false,"color_depth":8,"scale_percent":100}"#;

/// 辅助函数：检查指定 SQLite 索引是否存在。
fn has_index(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

/// 辅助函数：读取指定索引的列定义顺序，用于核验旧 2 列索引已升级为 3 列索引。
fn index_columns(conn: &Connection, name: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA index_info({name})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(2))?;
    rows.collect()
}

/// 构造真实旧版 `v4`（`v0.1.61` 及 Mobile `v0.1.30`）设备簿：含冗余索引、
/// `'legacy_unknown'` 存量来源、预设、双模式快速应用与账号投影关联。
fn seed_legacy_v4_database(path: &Path) -> TestResult {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE schema_migrations (
            version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at TEXT NOT NULL
        );
        INSERT INTO schema_migrations VALUES (1, 'v1', '2026-11-01T00:00:00Z');
        INSERT INTO schema_migrations VALUES (2, 'v2', '2026-11-10T00:00:00Z');
        INSERT INTO schema_migrations VALUES (3, 'v3', '2026-11-20T00:00:00Z');
        INSERT INTO schema_migrations VALUES (4, 'v4', '2026-12-01T00:00:00Z');
        CREATE TABLE devices (
            id TEXT PRIMARY KEY, name TEXT NOT NULL, endpoint_id TEXT NOT NULL UNIQUE,
            os TEXT NOT NULL, status TEXT NOT NULL, discovery_source TEXT NOT NULL,
            favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
            group_name TEXT, lan_addresses_json TEXT NOT NULL, last_seen_at TEXT,
            created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
            wol_mac TEXT, wol_broadcast_addr TEXT, wol_port INTEGER,
            default_profile_json TEXT NOT NULL, notes TEXT,
            last_app_tab TEXT NOT NULL DEFAULT 'desktop_quick',
            local_provenance TEXT NOT NULL DEFAULT 'legacy_unknown'
        );
        CREATE TABLE quick_launch_presets (
            id TEXT PRIMARY KEY, device_id TEXT NOT NULL, sort_order INTEGER NOT NULL,
            name TEXT NOT NULL, description TEXT NOT NULL, profile_json TEXT NOT NULL,
            preferred_display_id INTEGER, access_mode TEXT NOT NULL,
            FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
        );
        CREATE TABLE device_quick_apps (
            id TEXT PRIMARY KEY, device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
            name TEXT NOT NULL, executable_path TEXT NOT NULL, args_json TEXT NOT NULL,
            icon_key TEXT, sort_order INTEGER NOT NULL,
            launch_mode TEXT NOT NULL DEFAULT 'desktop_quick', app_id TEXT
        );
        CREATE TABLE account_devices (
            server_url TEXT NOT NULL, user_id TEXT NOT NULL, endpoint_id TEXT NOT NULL,
            device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
            name TEXT NOT NULL, os TEXT NOT NULL,
            favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
            wol_mac TEXT, wol_broadcast_addr TEXT, wol_port INTEGER,
            relay_url TEXT, direct_addrs_json TEXT NOT NULL DEFAULT '[]',
            last_seen_at TEXT, online INTEGER NOT NULL DEFAULT 0 CHECK (online IN (0, 1)),
            synced_at TEXT NOT NULL,
            PRIMARY KEY (server_url, user_id, endpoint_id)
        );
        CREATE INDEX idx_devices_endpoint_id ON devices(endpoint_id);
        CREATE INDEX idx_devices_favorite_group ON devices(favorite DESC, group_name, name COLLATE NOCASE);
        CREATE INDEX idx_presets_device_order ON quick_launch_presets(device_id, sort_order ASC);
        CREATE INDEX idx_quick_apps_device_order ON device_quick_apps(device_id, launch_mode, sort_order ASC);
        CREATE INDEX idx_account_devices_scope ON account_devices(server_url, user_id);
        PRAGMA user_version = 4;",
    )?;
    for (id, name, ep, provenance, notes, tab) in [
        (
            "00000000-0000-0000-0000-000000000001",
            "Legacy-Unknown",
            "legacy-ep-0001",
            "legacy_unknown",
            Some("keep-legacy-notes"),
            "standalone_app",
        ),
        (
            "00000000-0000-0000-0000-000000000002",
            "Explicit-Local",
            "local-ep-0002",
            "local",
            Some("keep-local-notes"),
            "desktop_quick",
        ),
        (
            "00000000-0000-0000-0000-000000000003",
            "Account-Only",
            "acct-ep-0003",
            "account_only",
            None,
            "desktop_quick",
        ),
    ] {
        conn.execute(
            "INSERT INTO devices (
                id, name, endpoint_id, os, status, discovery_source, favorite, group_name,
                lan_addresses_json, last_seen_at, created_at, updated_at,
                wol_mac, wol_broadcast_addr, wol_port, default_profile_json, notes,
                last_app_tab, local_provenance
             ) VALUES (?1, ?2, ?3, 'windows', 'offline', 'saved', 0, NULL, '[]', NULL, ?4, ?4,
                       NULL, NULL, NULL, ?5, ?6, ?7, ?8)",
            params![
                id,
                name,
                ep,
                NOW,
                DEFAULT_PROFILE_JSON,
                notes,
                tab,
                provenance
            ],
        )?;
    }
    conn.execute(
        "INSERT INTO quick_launch_presets VALUES (?1, ?2, 0, '工作预设', 'desc', ?3, 1, 'full_control')",
        params![
            "10000000-0000-0000-0000-000000000001",
            "00000000-0000-0000-0000-000000000001",
            DEFAULT_PROFILE_JSON,
        ],
    )?;
    conn.execute(
        "INSERT INTO device_quick_apps VALUES (?1, ?2, 'Legacy-App', 'C:/app.exe', '[]', NULL, 0, 'standalone_app', 'saved.app')",
        params![
            "20000000-0000-0000-0000-000000000001",
            "00000000-0000-0000-0000-000000000001",
        ],
    )?;
    conn.execute(
        "INSERT INTO account_devices VALUES (
            'https://server.example', 'u1', 'acct-ep-0003',
            '00000000-0000-0000-0000-000000000003',
            'Account-Only', 'windows', 0, NULL, NULL, NULL, NULL, '[]', NULL, 0, ?1
         )",
        params![NOW],
    )?;
    Ok(())
}

#[test]
fn concurrent_canonical_v1_initialization_is_idempotent() {
    for round in 0..8 {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("canonical-concurrent.sqlite");
        let barrier = Arc::new(Barrier::new(4));
        let mut workers = Vec::new();
        for _ in 0..3 {
            let barrier = Arc::clone(&barrier);
            let path = path.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                nndesk_platform::SqliteDeviceRepository::open(&path)
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            }));
        }
        barrier.wait();
        for worker in workers {
            let result = worker.join().expect("init worker panic");
            assert!(
                result.is_ok(),
                "规范 Schema v5 第 {round} 轮并发建库失败：{:?}",
                result.err()
            );
        }

        let conn = Connection::open(&path).expect("open initialized database");
        let actual_version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read version");
        assert_eq!(actual_version, CURRENT_DEVICE_DB_SCHEMA_VERSION);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
                [CURRENT_DEVICE_DB_SCHEMA_VERSION],
                |row| row.get(0),
            )
            .expect("count migration");
        assert_eq!(count, 1, "规范 Schema v5 迁移记录必须只写入一次");
    }
}

/// 回归验证旧 `v4` 数据库升级至 `v5`：保留全部数据、将 `'legacy_unknown'` 归一化为 `'local'`、
/// 清理冗余索引并补齐 `idx_account_devices_device_id`。
#[tokio::test]
async fn upgrades_legacy_v4_database_preserving_data_and_normalizing_provenance() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("legacy-v4.sqlite");
    seed_legacy_v4_database(&path)?;

    let repo = SqliteDeviceRepository::open(&path)?;
    assert_eq!(
        repo.schema_version().await?,
        CURRENT_DEVICE_DB_SCHEMA_VERSION
    );

    let local_devices = repo.list_local_devices().await?;
    let mut local_names: Vec<_> = local_devices.iter().map(|d| d.name.as_str()).collect();
    local_names.sort_unstable();
    assert_eq!(local_names, vec!["Explicit-Local", "Legacy-Unknown"]);

    let legacy = local_devices
        .iter()
        .find(|d| d.name == "Legacy-Unknown")
        .ok_or("legacy device missing after upgrade")?;
    assert_eq!(legacy.notes.as_deref(), Some("keep-legacy-notes"));
    assert_eq!(legacy.last_app_tab, QuickAppLaunchMode::StandaloneApp);
    assert_eq!(legacy.presets.len(), 1);
    assert_eq!(legacy.quick_apps.len(), 1);
    assert_eq!(legacy.quick_apps[0].app_id.as_deref(), Some("saved.app"));
    drop(repo);

    let conn = Connection::open(&path)?;
    let p_legacy: String = conn.query_row(
        "SELECT local_provenance FROM devices WHERE endpoint_id = 'legacy-ep-0001'",
        [],
        |row| row.get(0),
    )?;
    let p_acct: String = conn.query_row(
        "SELECT local_provenance FROM devices WHERE endpoint_id = 'acct-ep-0003'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(p_legacy, "local");
    assert_eq!(p_acct, "account_only");
    assert!(!has_index(&conn, "idx_devices_endpoint_id")?);
    assert!(!has_index(&conn, "idx_account_devices_scope")?);
    assert!(has_index(&conn, "idx_account_devices_device_id")?);
    let acct_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM account_devices", [], |row| row.get(0))?;
    assert_eq!(acct_count, 1);
    Ok(())
}

/// 回归验证旧 `v1`、`v0.1.62` 规范 `v1`、旧 `v2` 与旧 `v3` 均能无损收敛至 `v5` 并重建规范索引。
#[tokio::test]
async fn upgrades_legacy_v1_v2_v3_and_canonical_v1_databases_to_v5() -> TestResult {
    let dir = tempdir()?;

    // 1. 早期 v1（无 device_quick_apps / account_devices，devices 缺 last_app_tab 与 local_provenance）
    let v1_path = dir.path().join("legacy-v1.sqlite");
    {
        let conn = Connection::open(&v1_path)?;
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at TEXT NOT NULL);
             CREATE TABLE devices (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL, endpoint_id TEXT NOT NULL UNIQUE,
                 os TEXT NOT NULL, status TEXT NOT NULL, discovery_source TEXT NOT NULL,
                 favorite INTEGER NOT NULL DEFAULT 0, group_name TEXT, lan_addresses_json TEXT NOT NULL,
                 last_seen_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                 wol_mac TEXT, wol_broadcast_addr TEXT, wol_port INTEGER,
                 default_profile_json TEXT NOT NULL, notes TEXT
             );
             CREATE TABLE quick_launch_presets (
                 id TEXT PRIMARY KEY, device_id TEXT NOT NULL, sort_order INTEGER NOT NULL,
                 name TEXT NOT NULL, description TEXT NOT NULL, profile_json TEXT NOT NULL,
                 preferred_display_id INTEGER, access_mode TEXT NOT NULL,
                 FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
             );
             CREATE INDEX idx_devices_endpoint_id ON devices(endpoint_id);
             PRAGMA user_version = 1;",
        )?;
        conn.execute(
            "INSERT INTO devices VALUES (
                '00000000-0000-0000-0000-000000000011', 'Old-V1', 'old-v1-ep',
                'linux', 'offline', 'saved', 0, NULL, '[]', NULL, ?1, ?1,
                NULL, NULL, NULL, ?2, 'v1-notes'
             )",
            params![NOW, DEFAULT_PROFILE_JSON],
        )?;
    }

    // 2. v0.1.62 新建的规范 v1（5 张表已存在，user_version = 1）
    let canonical_v1_path = dir.path().join("canonical-v1.sqlite");
    seed_legacy_v4_database(&canonical_v1_path)?;
    {
        let conn = Connection::open(&canonical_v1_path)?;
        conn.execute_batch(
            "UPDATE devices SET local_provenance = 'local' WHERE local_provenance = 'legacy_unknown';
             PRAGMA user_version = 1;",
        )?;
    }

    // 3. 旧 v2（旧 2 列 idx_quick_apps_device_order，缺 launch_mode / app_id / last_app_tab / local_provenance）
    let v2_path = dir.path().join("legacy-v2.sqlite");
    {
        let conn = Connection::open(&v2_path)?;
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at TEXT NOT NULL);
             CREATE TABLE devices (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL, endpoint_id TEXT NOT NULL UNIQUE,
                 os TEXT NOT NULL, status TEXT NOT NULL, discovery_source TEXT NOT NULL,
                 favorite INTEGER NOT NULL DEFAULT 0, group_name TEXT, lan_addresses_json TEXT NOT NULL,
                 last_seen_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                 wol_mac TEXT, wol_broadcast_addr TEXT, wol_port INTEGER,
                 default_profile_json TEXT NOT NULL, notes TEXT
             );
             CREATE TABLE quick_launch_presets (
                 id TEXT PRIMARY KEY, device_id TEXT NOT NULL, sort_order INTEGER NOT NULL,
                 name TEXT NOT NULL, description TEXT NOT NULL, profile_json TEXT NOT NULL,
                 preferred_display_id INTEGER, access_mode TEXT NOT NULL,
                 FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
             );
             CREATE TABLE device_quick_apps (
                 id TEXT PRIMARY KEY, device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
                 name TEXT NOT NULL, executable_path TEXT NOT NULL, args_json TEXT NOT NULL,
                 icon_key TEXT, sort_order INTEGER NOT NULL
             );
             CREATE INDEX idx_quick_apps_device_order ON device_quick_apps(device_id, sort_order ASC);
             PRAGMA user_version = 2;",
        )?;
        conn.execute(
            "INSERT INTO devices VALUES (
                '00000000-0000-0000-0000-000000000022', 'Old-V2', 'old-v2-ep',
                'windows', 'offline', 'saved', 0, NULL, '[]', NULL, ?1, ?1,
                NULL, NULL, NULL, ?2, 'v2-notes'
             )",
            params![NOW, DEFAULT_PROFILE_JSON],
        )?;
        conn.execute(
            "INSERT INTO device_quick_apps VALUES (
                '20000000-0000-0000-0000-000000000022',
                '00000000-0000-0000-0000-000000000022',
                'V2-App', 'C:/v2.exe', '[]', NULL, 0
             )",
            [],
        )?;
    }

    // 4. 旧 v3（含双模式快速应用，缺 local_provenance 与 account_devices）
    let v3_path = dir.path().join("legacy-v3.sqlite");
    {
        let conn = Connection::open(&v3_path)?;
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at TEXT NOT NULL);
             CREATE TABLE devices (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL, endpoint_id TEXT NOT NULL UNIQUE,
                 os TEXT NOT NULL, status TEXT NOT NULL, discovery_source TEXT NOT NULL,
                 favorite INTEGER NOT NULL DEFAULT 0, group_name TEXT, lan_addresses_json TEXT NOT NULL,
                 last_seen_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                 wol_mac TEXT, wol_broadcast_addr TEXT, wol_port INTEGER,
                 default_profile_json TEXT NOT NULL, notes TEXT,
                 last_app_tab TEXT NOT NULL DEFAULT 'desktop_quick'
             );
             CREATE TABLE quick_launch_presets (
                 id TEXT PRIMARY KEY, device_id TEXT NOT NULL, sort_order INTEGER NOT NULL,
                 name TEXT NOT NULL, description TEXT NOT NULL, profile_json TEXT NOT NULL,
                 preferred_display_id INTEGER, access_mode TEXT NOT NULL,
                 FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
             );
             CREATE TABLE device_quick_apps (
                 id TEXT PRIMARY KEY, device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
                 name TEXT NOT NULL, executable_path TEXT NOT NULL, args_json TEXT NOT NULL,
                 icon_key TEXT, sort_order INTEGER NOT NULL,
                 launch_mode TEXT NOT NULL DEFAULT 'desktop_quick', app_id TEXT
             );
             CREATE INDEX idx_quick_apps_device_order ON device_quick_apps(device_id, launch_mode, sort_order ASC);
             PRAGMA user_version = 3;",
        )?;
        conn.execute(
            "INSERT INTO devices VALUES (
                '00000000-0000-0000-0000-000000000033', 'Old-V3', 'old-v3-ep',
                'macos', 'offline', 'saved', 0, NULL, '[]', NULL, ?1, ?1,
                NULL, NULL, NULL, ?2, 'v3-notes', 'standalone_app'
             )",
            params![NOW, DEFAULT_PROFILE_JSON],
        )?;
    }

    for (label, path, expected_name) in [
        ("v1", &v1_path, "Old-V1"),
        ("canonical_v1", &canonical_v1_path, "Legacy-Unknown"),
        ("v2", &v2_path, "Old-V2"),
        ("v3", &v3_path, "Old-V3"),
    ] {
        let repo = SqliteDeviceRepository::open(path)?;
        assert_eq!(
            repo.schema_version().await?,
            CURRENT_DEVICE_DB_SCHEMA_VERSION,
            "{label} 应升级至 v5"
        );
        let devices = repo.list_local_devices().await?;
        assert!(
            devices.iter().any(|d| d.name == expected_name),
            "{label} 升级后必须保留设备 {expected_name}"
        );
        if label == "v2" {
            let v2_dev = devices
                .iter()
                .find(|d| d.name == "Old-V2")
                .ok_or("missing Old-V2")?;
            assert_eq!(v2_dev.quick_apps.len(), 1);
            assert_eq!(v2_dev.quick_apps[0].name, "V2-App");
            assert_eq!(
                v2_dev.quick_apps[0].launch_mode,
                QuickAppLaunchMode::DesktopQuick
            );
        }
        drop(repo);

        let conn = Connection::open(path)?;
        assert!(has_index(&conn, "idx_account_devices_device_id")?);
        assert!(!has_index(&conn, "idx_devices_endpoint_id")?);
        assert_eq!(
            index_columns(&conn, "idx_quick_apps_device_order")?,
            vec!["device_id", "launch_mode", "sort_order"]
        );
    }
    Ok(())
}

/// 模拟桌面主程序与 `NNDeskHostService` 同时并发打开旧 `v4` 数据库时的幂等升级。
#[test]
fn concurrent_v4_to_v5_upgrade_is_idempotent() -> TestResult {
    for round in 0..8 {
        let dir = tempdir()?;
        let path = dir.path().join("concurrent-v4.sqlite");
        seed_legacy_v4_database(&path)?;

        let barrier = Arc::new(Barrier::new(4));
        let mut workers = Vec::new();
        for _ in 0..3 {
            let barrier = Arc::clone(&barrier);
            let path = path.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                SqliteDeviceRepository::open(&path)
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            }));
        }
        barrier.wait();
        for worker in workers {
            let result = worker.join().expect("upgrade worker panic");
            assert!(
                result.is_ok(),
                "v4→v5 第 {round} 轮并发升级失败：{:?}",
                result.err()
            );
        }

        let conn = Connection::open(&path)?;
        let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        assert_eq!(version, CURRENT_DEVICE_DB_SCHEMA_VERSION);
        let migration_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
            [CURRENT_DEVICE_DB_SCHEMA_VERSION],
            |row| row.get(0),
        )?;
        assert_eq!(migration_count, 1, "v5 迁移记录必须只写入一次");
    }
    Ok(())
}
