//! 基于 `rusqlite`（bundled SQLite）的生产级设备簿持久化仓储实现。
//!
//! 启用 WAL 日志模式、外键级联约束与显式 schema 版本迁移表，保证设备、分组/收藏、
//! WoL 配置、默认 `StreamProfile` 与 `QuickLaunchPreset` 的事务原子读写。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{AppError, ports::storage::DeviceRepository};
use nndesk_domain::{Device, DeviceId, EndpointIdentity};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use tokio::task;

use crate::{
    error::InfraError,
    paths::DataDirLayout,
    storage::sqlite_codec::{
        encode_access_mode, encode_device_os, encode_device_status, encode_discovery_source,
        hydrate_devices, load_device_rows_with_filter, map_sqlite_write_error,
        normalize_group_name, validate_device_for_persistence,
    },
};

/// 当前设备簿 SQLite schema 版本号；打开高于此版本的库文件必须拒绝写入以防降级破坏。
pub const CURRENT_DEVICE_DB_SCHEMA_VERSION: u32 = 2;

const SCHEMA_V1_DDL: &str = r#"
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
    notes TEXT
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

CREATE INDEX IF NOT EXISTS idx_devices_endpoint_id
    ON devices(endpoint_id);
CREATE INDEX IF NOT EXISTS idx_devices_favorite_group
    ON devices(favorite DESC, group_name, name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_presets_device_order
    ON quick_launch_presets(device_id, sort_order ASC);
"#;

const SCHEMA_V2_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS device_quick_apps (
    id TEXT PRIMARY KEY,
    device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    executable_path TEXT NOT NULL,
    args_json TEXT NOT NULL,
    icon_key TEXT,
    sort_order INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_quick_apps_device_order
    ON device_quick_apps(device_id, sort_order ASC);
"#;

/// SQLite 设备簿仓储适配器，内部以互斥连接封装并在 Tokio 阻塞池中执行磁盘事务。
#[derive(Clone)]
pub struct SqliteDeviceRepository {
    db_path: PathBuf,
    conn: Arc<Mutex<Connection>>,
}

impl SqliteDeviceRepository {
    /// 按默认数据目录布局（支持 `NNDESK_CONFIG_ROOT` 覆写）打开并初始化设备簿数据库。
    pub fn open_default() -> Result<Self, InfraError> {
        let layout = DataDirLayout::resolve_default()?;
        Self::open(layout.devices_db_path())
    }

    /// 打开指定路径的 SQLite 设备簿，启用 WAL 与外键约束并执行幂等 schema 迁移。
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, InfraError> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|err| InfraError::storage_io("创建设备数据库父目录", err))?;
        }
        let mut conn = Connection::open(&db_path)
            .map_err(|err| InfraError::database("打开 SQLite 连接", err.to_string()))?;
        configure_connection(&conn)?;
        migrate_schema(&mut conn)?;
        Ok(Self {
            db_path,
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// 返回当前数据库文件路径，供诊断与测试核对隔离目录。
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// 读取当前数据库记录的 schema 版本号。
    pub async fn schema_version(&self) -> Result<u32, AppError> {
        let repo = self.clone();
        run_blocking("读取设备库 schema 版本", move || {
            let conn = repo.lock_conn()?;
            read_schema_version(&conn)
        })
        .await
    }

    /// 为指定设备设置或清空逻辑分组名称（`None` 或空白字符串视为移除分组）。
    pub async fn set_device_group(
        &self,
        id: DeviceId,
        group_name: Option<String>,
    ) -> Result<bool, AppError> {
        let repo = self.clone();
        run_blocking("更新设备分组", move || {
            let normalized = normalize_group_name(group_name)?;
            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| InfraError::database("开启设备分组事务", err.to_string()))?;
            let affected = tx
                .execute(
                    "UPDATE devices SET group_name = ?1, updated_at = ?2 WHERE id = ?3",
                    params![normalized, Utc::now().to_rfc3339(), id.to_string()],
                )
                .map_err(|err| InfraError::database("更新设备分组列", err.to_string()))?;
            tx.commit()
                .map_err(|err| InfraError::database("提交设备分组事务", err.to_string()))?;
            Ok(affected > 0)
        })
        .await
    }

    /// 查询指定设备的逻辑分组名称；设备不存在或未分组时返回 `Ok(None)`。
    pub async fn get_device_group(&self, id: DeviceId) -> Result<Option<String>, AppError> {
        let repo = self.clone();
        run_blocking("查询设备分组", move || {
            let conn = repo.lock_conn()?;
            let group: Option<Option<String>> = conn
                .query_row(
                    "SELECT group_name FROM devices WHERE id = ?1",
                    params![id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| InfraError::database("读取设备分组列", err.to_string()))?;
            Ok(group.flatten())
        })
        .await
    }

    /// 按分组名称过滤设备列表（传入 `None` 返回未分组设备），按收藏与名称稳定排序。
    pub async fn list_devices_by_group(
        &self,
        group_name: Option<String>,
    ) -> Result<Vec<Device>, AppError> {
        let repo = self.clone();
        run_blocking("按分组查询设备列表", move || {
            let normalized = normalize_group_name(group_name)?;
            let conn = repo.lock_conn()?;
            let rows = match normalized {
                Some(name) => load_device_rows_with_filter(
                    &conn,
                    "WHERE group_name = ?1",
                    Some(name.as_str()),
                )?,
                None => load_device_rows_with_filter(&conn, "WHERE group_name IS NULL", None)?,
            };
            hydrate_devices(&conn, rows)
        })
        .await
    }

    /// 返回全部已使用的非空分组名称（字典序去重），供侧栏分组筛选展示。
    pub async fn list_groups(&self) -> Result<Vec<String>, AppError> {
        let repo = self.clone();
        run_blocking("列出设备分组", move || {
            let conn = repo.lock_conn()?;
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT group_name FROM devices
                     WHERE group_name IS NOT NULL
                     ORDER BY group_name COLLATE NOCASE ASC",
                )
                .map_err(|err| InfraError::database("预编译分组查询", err.to_string()))?;
            let groups = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|err| InfraError::database("执行分组查询", err.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| InfraError::database("解析分组结果", err.to_string()))?;
            Ok(groups)
        })
        .await
    }

    /// 获取底层 SQLite 连接互斥锁，锁中毒时显式报错而不是继续读脏状态。
    fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, InfraError> {
        self.conn
            .lock()
            .map_err(|_| InfraError::database("锁定 SQLite 连接", "连接互斥锁已中毒"))
    }
}

#[async_trait::async_trait]
impl DeviceRepository for SqliteDeviceRepository {
    /// 列出全部已持久化设备及其快速启动预设，按收藏、在线优先与名称排序。
    async fn list_devices(&self) -> Result<Vec<Device>, AppError> {
        let repo = self.clone();
        run_blocking("列出全部设备", move || {
            let conn = repo.lock_conn()?;
            let rows = load_device_rows_with_filter(&conn, "", None)?;
            hydrate_devices(&conn, rows)
        })
        .await
    }

    /// 按主键查询单个设备及其全部快速启动预设。
    async fn get_device(&self, id: DeviceId) -> Result<Option<Device>, AppError> {
        let repo = self.clone();
        run_blocking("按主键读取设备", move || {
            let conn = repo.lock_conn()?;
            let id_str = id.to_string();
            let rows = load_device_rows_with_filter(&conn, "WHERE id = ?1", Some(&id_str))?;
            Ok(hydrate_devices(&conn, rows)?.into_iter().next())
        })
        .await
    }

    /// 按 `EndpointIdentity` 唯一索引查询设备，支持局域网 mDNS 去重。
    async fn find_by_endpoint(
        &self,
        endpoint_id: &EndpointIdentity,
    ) -> Result<Option<Device>, AppError> {
        let repo = self.clone();
        let endpoint = endpoint_id.as_str().to_owned();
        run_blocking("按节点标识查询设备", move || {
            let conn = repo.lock_conn()?;
            let rows =
                load_device_rows_with_filter(&conn, "WHERE endpoint_id = ?1", Some(&endpoint))?;
            Ok(hydrate_devices(&conn, rows)?.into_iter().next())
        })
        .await
    }

    /// 在单个事务内原子保存设备主体及全部快速启动预设；对重复 `endpoint_id` 返回 `AppError::Conflict`。
    async fn save_device(&self, device: &Device) -> Result<(), AppError> {
        validate_device_for_persistence(device)?;
        let repo = self.clone();
        let device = device.clone();
        run_blocking("保存设备聚合", move || {
            let lan_addresses_json = serde_json::to_string(&device.lan_addresses)
                .map_err(|err| InfraError::database("序列化局域网地址列表", err.to_string()))?;
            let default_profile_json = serde_json::to_string(&device.default_profile)
                .map_err(|err| InfraError::database("序列化默认画质配置", err.to_string()))?;
            let (wol_mac, wol_broadcast, wol_port) = match &device.wol {
                Some(wol) => (
                    Some(wol.mac_address.to_string()),
                    Some(wol.broadcast_addr.clone()),
                    Some(i64::from(wol.port)),
                ),
                None => (None, None, None),
            };

            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| InfraError::database("开启保存设备事务", err.to_string()))?;

            // 保存设备主体时保留既有的 group_name（ON CONFLICT DO UPDATE 不覆写 group_name）。
            let upsert_result = tx.execute(
                "INSERT INTO devices (
                    id, name, endpoint_id, os, status, discovery_source, favorite,
                    lan_addresses_json, last_seen_at, created_at, updated_at,
                    wol_mac, wol_broadcast_addr, wol_port, default_profile_json, notes
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                    ?8, ?9, ?10, ?11,
                    ?12, ?13, ?14, ?15, ?16
                 )
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    endpoint_id = excluded.endpoint_id,
                    os = excluded.os,
                    status = excluded.status,
                    discovery_source = excluded.discovery_source,
                    favorite = excluded.favorite,
                    lan_addresses_json = excluded.lan_addresses_json,
                    last_seen_at = excluded.last_seen_at,
                    created_at = excluded.created_at,
                    updated_at = excluded.updated_at,
                    wol_mac = excluded.wol_mac,
                    wol_broadcast_addr = excluded.wol_broadcast_addr,
                    wol_port = excluded.wol_port,
                    default_profile_json = excluded.default_profile_json,
                    notes = excluded.notes",
                params![
                    device.id.to_string(),
                    device.name,
                    device.endpoint_id.as_str(),
                    encode_device_os(device.os),
                    encode_device_status(device.status),
                    encode_discovery_source(device.discovery_source),
                    i64::from(device.favorite),
                    lan_addresses_json,
                    device.last_seen_at.map(|ts| ts.to_rfc3339()),
                    device.created_at.to_rfc3339(),
                    device.updated_at.to_rfc3339(),
                    wol_mac,
                    wol_broadcast,
                    wol_port,
                    default_profile_json,
                    device.notes,
                ],
            );
            if let Err(err) = upsert_result {
                return Err(map_sqlite_write_error("写入设备记录", err));
            }

            let device_id_str = device.id.to_string();
            tx.execute(
                "DELETE FROM quick_launch_presets WHERE device_id = ?1",
                params![device_id_str],
            )
            .map_err(|err| InfraError::database("清理旧快速启动预设", err.to_string()))?;

            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO quick_launch_presets (
                            id, device_id, sort_order, name, description,
                            profile_json, preferred_display_id, access_mode
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    )
                    .map_err(|err| InfraError::database("预编译预设插入语句", err.to_string()))?;
                for (index, preset) in device.presets.iter().enumerate() {
                    let profile_json = serde_json::to_string(&preset.profile).map_err(|err| {
                        InfraError::database("序列化预设画质配置", err.to_string())
                    })?;
                    let sort_order = i64::try_from(index)
                        .map_err(|_| InfraError::invalid_input("presets", "预设序号溢出"))?;
                    stmt.execute(params![
                        preset.id.to_string(),
                        device_id_str,
                        sort_order,
                        preset.name,
                        preset.description,
                        profile_json,
                        preset.preferred_display_id.map(i64::from),
                        encode_access_mode(preset.access_mode),
                    ])
                    .map_err(|err| map_sqlite_write_error("写入快速启动预设", err))?;
                }
            }

            tx.execute(
                "DELETE FROM device_quick_apps WHERE device_id = ?1",
                params![device_id_str],
            )
            .map_err(|err| InfraError::database("清理旧快速启动应用", err.to_string()))?;

            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO device_quick_apps (
                            id, device_id, name, executable_path, args_json, icon_key, sort_order
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )
                    .map_err(|err| {
                        InfraError::database("预编译快速启动应用插入语句", err.to_string())
                    })?;
                for (index, app) in device.quick_apps.iter().enumerate() {
                    let args_json = serde_json::to_string(&app.args).map_err(|err| {
                        InfraError::database("序列化快速启动应用参数", err.to_string())
                    })?;
                    let sort_order = i64::try_from(index)
                        .map_err(|_| InfraError::invalid_input("quick_apps", "应用序号溢出"))?;
                    stmt.execute(params![
                        app.id.to_string(),
                        device_id_str,
                        app.name,
                        app.executable_path,
                        args_json,
                        app.icon_key,
                        sort_order,
                    ])
                    .map_err(|err| map_sqlite_write_error("写入快速启动应用", err))?;
                }
            }

            tx.commit()
                .map_err(|err| InfraError::database("提交保存设备事务", err.to_string()))?;
            Ok(())
        })
        .await
    }

    /// 在事务中删除设备（通过外键 `ON DELETE CASCADE` 自动级联删除关联预设）。
    async fn delete_device(&self, id: DeviceId) -> Result<bool, AppError> {
        let repo = self.clone();
        run_blocking("删除设备", move || {
            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| InfraError::database("开启删除设备事务", err.to_string()))?;
            let affected = tx
                .execute("DELETE FROM devices WHERE id = ?1", params![id.to_string()])
                .map_err(|err| InfraError::database("删除设备记录", err.to_string()))?;
            tx.commit()
                .map_err(|err| InfraError::database("提交删除设备事务", err.to_string()))?;
            Ok(affected > 0)
        })
        .await
    }
}

/// 统一在 Tokio 阻塞池中执行同步 SQLite 事务并将错误映射为 `AppError`。
async fn run_blocking<T, F>(task_name: &'static str, work: F) -> Result<T, AppError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, InfraError> + Send + 'static,
{
    task::spawn_blocking(work)
        .await
        .map_err(|err| InfraError::TaskJoin {
            reason: format!("{task_name}：{err}"),
        })?
        .map_err(AppError::from)
}

/// 初始化连接级运行参数：开启 WAL、外键约束与合理忙等待超时，提升并发读与崩溃安全性。
fn configure_connection(conn: &Connection) -> Result<(), InfraError> {
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|err| InfraError::database("设置 SQLite busy_timeout", err.to_string()))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;",
    )
    .map_err(|err| InfraError::database("配置 WAL 与外键 PRAGMA", err.to_string()))?;
    Ok(())
}

/// 检查 `user_version` 并以事务方式应用增量迁移（v0 -> v1 -> v2）；拒绝高于当前支持上限的未知未来 schema。
fn migrate_schema(conn: &mut Connection) -> Result<(), InfraError> {
    let mut version = read_schema_version(conn)?;
    if version > CURRENT_DEVICE_DB_SCHEMA_VERSION {
        return Err(InfraError::UnsupportedSchemaVersion {
            target: "设备簿 SQLite 数据库",
            found: version,
            supported: CURRENT_DEVICE_DB_SCHEMA_VERSION,
        });
    }
    if version == 0 {
        let tx = conn
            .transaction()
            .map_err(|err| InfraError::database("开启 schema v1 迁移事务", err.to_string()))?;
        tx.execute_batch(SCHEMA_V1_DDL)
            .map_err(|err| InfraError::database("执行 schema v1 DDL", err.to_string()))?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_migrations (version, description, applied_at)
             VALUES (?1, ?2, ?3)",
            params![
                1i64,
                "initial devices and quick_launch_presets schema with WAL and FK",
                Utc::now().to_rfc3339(),
            ],
        )
        .map_err(|err| InfraError::database("记录 schema v1 迁移历史", err.to_string()))?;
        tx.pragma_update(None, "user_version", 1u32)
            .map_err(|err| InfraError::database("更新 user_version 至 v1", err.to_string()))?;
        tx.commit()
            .map_err(|err| InfraError::database("提交 schema v1 迁移事务", err.to_string()))?;
        version = 1;
    }
    if version == 1 {
        let tx = conn
            .transaction()
            .map_err(|err| InfraError::database("开启 schema v2 迁移事务", err.to_string()))?;
        tx.execute_batch(SCHEMA_V2_DDL)
            .map_err(|err| InfraError::database("执行 schema v2 DDL", err.to_string()))?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_migrations (version, description, applied_at)
             VALUES (?1, ?2, ?3)",
            params![
                2i64,
                "add device_quick_apps table for remote quick-launch apps",
                Utc::now().to_rfc3339(),
            ],
        )
        .map_err(|err| InfraError::database("记录 schema v2 迁移历史", err.to_string()))?;
        tx.pragma_update(None, "user_version", CURRENT_DEVICE_DB_SCHEMA_VERSION)
            .map_err(|err| InfraError::database("更新 user_version 至 v2", err.to_string()))?;
        tx.commit()
            .map_err(|err| InfraError::database("提交 schema v2 迁移事务", err.to_string()))?;
    }
    validate_schema_tables(conn)?;
    Ok(())
}

/// 核验已标记为当前版本的库文件中核心表结构均存在，拒绝残缺或伪造版本号的损坏数据库。
fn validate_schema_tables(conn: &Connection) -> Result<(), InfraError> {
    for table in [
        "schema_migrations",
        "devices",
        "quick_launch_presets",
        "device_quick_apps",
    ] {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                params![table],
                |row| row.get(0),
            )
            .map_err(|err| InfraError::database("核验数据表结构", err.to_string()))?;
        if !exists {
            return Err(InfraError::database(
                "核验数据表结构",
                format!("数据库标记为 v{CURRENT_DEVICE_DB_SCHEMA_VERSION} 但缺少核心表 {table}"),
            ));
        }
    }
    Ok(())
}

/// 读取 SQLite `PRAGMA user_version` 并拒绝负值等损坏版本标记。
fn read_schema_version(conn: &Connection) -> Result<u32, InfraError> {
    let raw: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|err| InfraError::database("读取 user_version", err.to_string()))?;
    u32::try_from(raw)
        .map_err(|_| InfraError::database("读取 user_version", format!("非法负版本号 {raw}")))
}
