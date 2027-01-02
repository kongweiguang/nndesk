//! 设备簿 SQLite Schema v5 初始化、旧版 v1~v4 无损收敛与结构校验。
//!
//! 设计取舍：`v0.1.62` 曾将版本号从 `v4` 回调至 `v1` 导致旧库被误判为未来版本拒绝打开；
//! 现统一推进至 `v5`（`PRAGMA user_version = 5`），在单一写锁事务内幂等补齐缺失表/列、
//! 归一化旧 `v4` 遗留的 `'legacy_unknown'` 来源值并清理冗余索引，同时仍严格拒绝 `> 5` 的未来版本。
//!
//! @author kongweiguang

use std::path::Path;

use chrono::Utc;
use rusqlite::{Connection, TransactionBehavior};

use super::{CURRENT_DEVICE_DB_SCHEMA_VERSION, InfraError};

const CANONICAL_TABLES_DDL: &str = "
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    description TEXT NOT NULL,
    applied_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS devices (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    endpoint_id TEXT NOT NULL UNIQUE,
    os TEXT NOT NULL,
    status TEXT NOT NULL,
    discovery_source TEXT NOT NULL,
    favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
    group_name TEXT,
    lan_addresses_json TEXT NOT NULL,
    last_seen_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    wol_mac TEXT,
    wol_broadcast_addr TEXT,
    wol_port INTEGER,
    default_profile_json TEXT NOT NULL,
    notes TEXT,
    last_app_tab TEXT NOT NULL DEFAULT 'desktop_quick',
    local_provenance TEXT NOT NULL DEFAULT 'local'
);
CREATE TABLE IF NOT EXISTS quick_launch_presets (
    id TEXT PRIMARY KEY,
    device_id TEXT NOT NULL,
    sort_order INTEGER NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    profile_json TEXT NOT NULL,
    preferred_display_id INTEGER,
    access_mode TEXT NOT NULL,
    FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS device_quick_apps (
    id TEXT PRIMARY KEY,
    device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    executable_path TEXT NOT NULL,
    args_json TEXT NOT NULL,
    icon_key TEXT,
    sort_order INTEGER NOT NULL,
    launch_mode TEXT NOT NULL DEFAULT 'desktop_quick',
    app_id TEXT
);
CREATE TABLE IF NOT EXISTS account_devices (
    server_url TEXT NOT NULL,
    user_id TEXT NOT NULL,
    endpoint_id TEXT NOT NULL,
    device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    os TEXT NOT NULL,
    favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
    wol_mac TEXT,
    wol_broadcast_addr TEXT,
    wol_port INTEGER,
    relay_url TEXT,
    direct_addrs_json TEXT NOT NULL DEFAULT '[]',
    last_seen_at TEXT,
    online INTEGER NOT NULL DEFAULT 0 CHECK (online IN (0, 1)),
    synced_at TEXT NOT NULL,
    PRIMARY KEY (server_url, user_id, endpoint_id)
);";

const CANONICAL_INDEXES_DDL: &str = "
CREATE INDEX IF NOT EXISTS idx_devices_favorite_group
    ON devices(favorite DESC, group_name, name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_presets_device_order
    ON quick_launch_presets(device_id, sort_order ASC);
CREATE INDEX IF NOT EXISTS idx_quick_apps_device_order
    ON device_quick_apps(device_id, launch_mode, sort_order ASC);
CREATE INDEX IF NOT EXISTS idx_account_devices_device_id
    ON account_devices(device_id);";

const CORE_TABLES: &[&str] = &[
    "schema_migrations",
    "devices",
    "quick_launch_presets",
    "device_quick_apps",
    "account_devices",
];

/// 检查版本先于修改 WAL 模式，避免降级打开改写未来版本的库文件。
pub(super) fn read_schema_version(conn: &Connection) -> Result<u32, InfraError> {
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(migration_error)?;
    if version > CURRENT_DEVICE_DB_SCHEMA_VERSION {
        return Err(InfraError::UnsupportedSchemaVersion {
            target: "设备簿 SQLite 数据库",
            found: version,
            supported: CURRENT_DEVICE_DB_SCHEMA_VERSION,
        });
    }
    Ok(version)
}

/// 在写锁事务内初始化或无损收敛旧版 v1~v4 至规范 Schema v5，并核验全部核心表与关键列存在。
///
/// 并发约束：先设置 `busy_timeout` 再只读检查 `user_version`（拒绝未来版本前不修改库文件），
/// 且对首次冷启动建库时 `PRAGMA journal_mode=WAL` 可能瞬时返回的 `SQLITE_BUSY` 做有界重试。
pub(super) fn migrate_schema(conn: &mut Connection, _path: &Path) -> Result<(), InfraError> {
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(migration_error)?;
    let initial = read_schema_version(conn)?;
    let mut wal_ready = false;
    for attempt in 0..20u32 {
        match conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;",
        ) {
            Ok(()) => {
                wal_ready = true;
                break;
            }
            Err(rusqlite::Error::SqliteFailure(ffi_err, _))
                if matches!(
                    ffi_err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) && attempt < 19 =>
            {
                std::thread::sleep(std::time::Duration::from_millis(
                    10 * u64::from(attempt + 1),
                ));
            }
            Err(err) => return Err(migration_error(err)),
        }
    }
    if !wal_ready {
        return Err(InfraError::database(
            "设备库启用 WAL 模式",
            "并发建库等待写锁超时",
        ));
    }
    if initial < CURRENT_DEVICE_DB_SCHEMA_VERSION {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(migration_error)?;
        if read_schema_version(&tx)? < CURRENT_DEVICE_DB_SCHEMA_VERSION {
            converge_schema_to_current(&tx)?;
        }
        tx.commit().map_err(migration_error)?;
    }

    // 最终校验在写锁事务内执行，确保多连接并发首次建库时 WAL 视图已同步看到完整 DDL。
    let validation_tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(migration_error)?;
    validate_schema_tables(&validation_tx)?;
    validation_tx.commit().map_err(migration_error)?;
    conn.prepare("SELECT last_app_tab, local_provenance FROM devices")
        .map_err(migration_error)?;
    conn.prepare("SELECT launch_mode, app_id FROM device_quick_apps")
        .map_err(migration_error)?;
    conn.prepare(
        "SELECT server_url, user_id, endpoint_id, device_id, name, os, favorite,
                wol_mac, wol_broadcast_addr, wol_port, relay_url, direct_addrs_json,
                last_seen_at, online, synced_at FROM account_devices",
    )
    .map_err(migration_error)?;
    Ok(())
}

/// 将新库（v0）或历史存量库（旧 v1~v4 与 v0.1.62 规范 v1）原子收敛至规范 Schema v5。
///
/// 顺序约束：必须先补齐缺失表与列、归一化旧 `v4` 的 `'legacy_unknown'` 来源值，
/// 再移除旧 2 列/冗余索引并重建规范索引，避免对缺列 `device_quick_apps` 创建 3 列索引失败。
fn converge_schema_to_current(tx: &rusqlite::Transaction<'_>) -> Result<(), InfraError> {
    tx.execute_batch(CANONICAL_TABLES_DDL)
        .map_err(migration_error)?;

    for (table, column, alter_sql) in [
        (
            "devices",
            "last_app_tab",
            "ALTER TABLE devices ADD COLUMN last_app_tab TEXT NOT NULL DEFAULT 'desktop_quick';",
        ),
        (
            "devices",
            "local_provenance",
            "ALTER TABLE devices ADD COLUMN local_provenance TEXT NOT NULL DEFAULT 'local';",
        ),
        (
            "device_quick_apps",
            "launch_mode",
            "ALTER TABLE device_quick_apps ADD COLUMN launch_mode TEXT NOT NULL DEFAULT 'desktop_quick';",
        ),
        (
            "device_quick_apps",
            "app_id",
            "ALTER TABLE device_quick_apps ADD COLUMN app_id TEXT;",
        ),
    ] {
        if !table_has_column(tx, table, column)? {
            tx.execute_batch(alter_sql).map_err(migration_error)?;
        }
    }

    // 旧 v3→v4 迁移将存量行写入了 'legacy_unknown'，当前二态来源仅允许 'local' 与 'account_only'。
    tx.execute_batch(
        "UPDATE devices
         SET local_provenance = 'local'
         WHERE local_provenance NOT IN ('local', 'account_only');
         DROP INDEX IF EXISTS idx_devices_endpoint_id;
         DROP INDEX IF EXISTS idx_account_devices_scope;
         DROP INDEX IF EXISTS idx_quick_apps_device_order;",
    )
    .map_err(migration_error)?;
    tx.execute_batch(CANONICAL_INDEXES_DDL)
        .map_err(migration_error)?;

    tx.execute(
        "INSERT OR IGNORE INTO schema_migrations(version, description, applied_at)
         VALUES (?1, ?2, ?3)",
        rusqlite::params![
            CURRENT_DEVICE_DB_SCHEMA_VERSION,
            "canonical devices schema v5 with seamless v1..v4 upgrade and two-state provenance",
            Utc::now().to_rfc3339(),
        ],
    )
    .map_err(migration_error)?;
    tx.pragma_update(None, "user_version", CURRENT_DEVICE_DB_SCHEMA_VERSION)
        .map_err(migration_error)?;
    Ok(())
}

/// 参数化查询 `pragma_table_info` 检查指定列是否已存在，保证跨版本补列幂等可重入。
fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, InfraError> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE LOWER(name) = LOWER(?2))",
            rusqlite::params![table, column],
            |row| row.get(0),
        )
        .map_err(migration_error)?;
    Ok(exists)
}

/// 直接查询 `sqlite_master` 核验全部核心表存在，防止瞬时错误被元数据 API 误判为缺失表。
fn validate_schema_tables(conn: &Connection) -> Result<(), InfraError> {
    for table in CORE_TABLES {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1
                 )",
                [table],
                |row| row.get(0),
            )
            .map_err(migration_error)?;
        if !exists {
            return Err(InfraError::database(
                "核验数据表结构",
                format!("缺少核心表 {table}"),
            ));
        }
    }
    Ok(())
}

/// 将 SQL 失败统一包装为可追踪的设备库 schema 初始化故障。
fn migration_error(error: rusqlite::Error) -> InfraError {
    InfraError::database("设备库版本校验与初始化", error.to_string())
}
