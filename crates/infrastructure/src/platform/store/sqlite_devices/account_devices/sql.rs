//! 账号设备事务的 SQL 行映射与服务端快照写入。
//!
//! @author kongweiguang

use chrono::{DateTime, Utc};
use nndesk_domain::{
    AccountHostSnapshot, AccountScope, Device, DeviceId, DeviceStatus, LocalDeviceProvenance,
};
use rusqlite::{OptionalExtension, Transaction, params};
use uuid::Uuid;

use crate::{
    error::InfraError,
    storage::sqlite_codec::{
        RawDeviceRow, encode_device_os, encode_device_status, validate_device_for_persistence,
    },
};

/// 按节点复用设备行，再将账号归属与服务端权威列放入同一事务。
pub(super) fn upsert_account_host_tx(
    tx: &Transaction<'_>,
    scope: &AccountScope,
    host: &AccountHostSnapshot,
    now: DateTime<Utc>,
) -> Result<DeviceId, InfraError> {
    let mut canonical = Device::new(host.name.clone(), host.endpoint_id.clone(), host.os, now)
        .map_err(|err| InfraError::invalid_input("account_host", err.to_string()))?;
    canonical.wol = host.wol.clone();
    validate_device_for_persistence(&canonical)
        .map_err(|err| InfraError::invalid_input("account_host", err.to_string()))?;
    let name = canonical.name.clone();
    let direct_addrs_json = serde_json::to_string(&host.direct_addrs)
        .map_err(|err| InfraError::database("序列化账号主机地址", err.to_string()))?;
    let (wol_mac, wol_broadcast, wol_port) = host.wol.as_ref().map_or((None, None, None), |wol| {
        (
            Some(wol.mac_address.to_string()),
            Some(wol.broadcast_addr.clone()),
            Some(i64::from(wol.port)),
        )
    });
    let status = if host.online {
        DeviceStatus::Online
    } else {
        DeviceStatus::Offline
    };
    let now_text = now.to_rfc3339();
    let last_seen_at = host
        .last_seen_at
        .as_ref()
        .map(|timestamp| timestamp.to_rfc3339());
    let endpoint_id = host.endpoint_id.as_str();

    let existing_id: Option<String> = tx
        .query_row(
            "SELECT id FROM devices WHERE endpoint_id = ?1",
            params![endpoint_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| InfraError::database("查找账号主机设备行", err.to_string()))?;
    let device_id = if let Some(id) = existing_id {
        // 已存在的设备行可能是本地保存设备；账号同步只写 account_devices 关联表，
        // 绝不回写 devices 行，避免账号名称、收藏、在线状态与 WoL 配置污染本地目录。
        Uuid::parse_str(&id)
            .map(DeviceId)
            .map_err(|err| InfraError::database("解析账号主机设备主键", err.to_string()))?
    } else {
        let profile_json = serde_json::to_string(&canonical.default_profile)
            .map_err(|err| InfraError::database("序列化账号主机默认画质", err.to_string()))?;
        tx.execute(
            "INSERT INTO devices (
                id, name, endpoint_id, os, status, discovery_source, favorite,
                lan_addresses_json, last_seen_at, created_at, updated_at,
                wol_mac, wol_broadcast_addr, wol_port, default_profile_json,
                notes, last_app_tab, local_provenance
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, 'saved', ?6,
                ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                NULL, 'desktop_quick', ?15
             )",
            params![
                canonical.id.to_string(),
                name,
                endpoint_id,
                encode_device_os(host.os),
                encode_device_status(status),
                i64::from(host.favorite),
                direct_addrs_json,
                last_seen_at,
                canonical.created_at.to_rfc3339(),
                canonical.updated_at.to_rfc3339(),
                wol_mac,
                wol_broadcast,
                wol_port,
                profile_json,
                LocalDeviceProvenance::AccountOnly.as_str(),
            ],
        )
        .map_err(|err| InfraError::database("创建账号主机设备行", err.to_string()))?;
        canonical.id
    };

    tx.execute(
        "INSERT INTO account_devices (
            server_url, user_id, endpoint_id, device_id, name, os, favorite,
            wol_mac, wol_broadcast_addr, wol_port, relay_url, direct_addrs_json,
            last_seen_at, online, synced_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(server_url, user_id, endpoint_id) DO UPDATE SET
            device_id = excluded.device_id,
            name = excluded.name,
            os = excluded.os,
            favorite = excluded.favorite,
            wol_mac = excluded.wol_mac,
            wol_broadcast_addr = excluded.wol_broadcast_addr,
            wol_port = excluded.wol_port,
            relay_url = excluded.relay_url,
            direct_addrs_json = excluded.direct_addrs_json,
            last_seen_at = excluded.last_seen_at,
            online = excluded.online,
            synced_at = excluded.synced_at",
        params![
            scope.server_url,
            scope.user_id,
            endpoint_id,
            device_id.to_string(),
            name,
            encode_device_os(host.os),
            i64::from(host.favorite),
            wol_mac,
            wol_broadcast,
            wol_port,
            host.relay_url,
            direct_addrs_json,
            last_seen_at,
            i64::from(host.online),
            now_text,
        ],
    )
    .map_err(|err| InfraError::database("写入账号主机关联", err.to_string()))?;
    Ok(device_id)
}

/// 回收不再被任何账号引用且无本地备注、预设或快速应用的孤儿 `account_only` 设备行，防止登出与解绑后持续泄漏。
pub(super) fn cleanup_orphan_account_only_devices_tx(
    tx: &Transaction<'_>,
) -> Result<usize, InfraError> {
    tx.execute(
        "DELETE FROM devices
         WHERE local_provenance = ?1
           AND NOT EXISTS (SELECT 1 FROM account_devices ad WHERE ad.device_id = devices.id)
           AND (notes IS NULL OR TRIM(notes) = '')
           AND NOT EXISTS (SELECT 1 FROM quick_launch_presets p WHERE p.device_id = devices.id)
           AND NOT EXISTS (SELECT 1 FROM device_quick_apps a WHERE a.device_id = devices.id)",
        params![LocalDeviceProvenance::AccountOnly.as_str()],
    )
    .map_err(|err| InfraError::database("清理孤儿账号设备行", err.to_string()))
}

/// 读取指定账号关联端点，为事务内剪除缺失行提供稳定快照。
pub(super) fn account_endpoint_ids(
    conn: &rusqlite::Connection,
    scope: &AccountScope,
) -> Result<Vec<String>, InfraError> {
    let mut stmt = conn
        .prepare(
            "SELECT endpoint_id FROM account_devices
             WHERE server_url = ?1 AND user_id = ?2",
        )
        .map_err(|err| InfraError::database("预编译账号主机集合查询", err.to_string()))?;
    let rows = stmt
        .query_map(params![scope.server_url, scope.user_id], |row| row.get(0))
        .map_err(|err| InfraError::database("查询账号主机集合", err.to_string()))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|err| InfraError::database("读取账号主机集合", err.to_string()))
}

/// 账号设备查询统一投影：服务端权威列一律取自 `account_devices`，本地扩展列取自 `devices`。
const ACCOUNT_DEVICE_SELECT: &str = "SELECT d.id, ad.name, ad.endpoint_id, ad.os,
        CASE WHEN ad.online = 1 THEN 'online' ELSE 'offline' END,
        d.discovery_source, ad.favorite, ad.direct_addrs_json,
        ad.last_seen_at, d.created_at, ad.synced_at,
        ad.wol_mac, ad.wol_broadcast_addr, ad.wol_port,
        d.default_profile_json, d.notes, d.last_app_tab
 FROM account_devices ad
 JOIN devices d ON d.id = ad.device_id";

/// 将账号关联查询行解码为 `RawDeviceRow`，避免列表与单条查询出现列顺序分叉。
fn map_account_device_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawDeviceRow> {
    Ok(RawDeviceRow {
        id: row.get(0)?,
        name: row.get(1)?,
        endpoint_id: row.get(2)?,
        os: row.get(3)?,
        status: row.get(4)?,
        discovery_source: row.get(5)?,
        favorite: row.get(6)?,
        lan_addresses_json: row.get(7)?,
        last_seen_at: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        wol_mac: row.get(11)?,
        wol_broadcast_addr: row.get(12)?,
        wol_port: row.get(13)?,
        default_profile_json: row.get(14)?,
        notes: row.get(15)?,
        last_app_tab: row.get(16)?,
    })
}

/// 按账号范围读取服务端权威字段，同时从设备主体读取本地扩展字段。
pub(super) fn load_account_device_rows(
    conn: &rusqlite::Connection,
    scope: &AccountScope,
) -> Result<Vec<RawDeviceRow>, InfraError> {
    let sql = format!(
        "{ACCOUNT_DEVICE_SELECT}
         WHERE ad.server_url = ?1 AND ad.user_id = ?2
         ORDER BY ad.favorite DESC, ad.online DESC, LOWER(ad.name) ASC, ad.endpoint_id ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|err| InfraError::database("预编译账号设备列表", err.to_string()))?;
    let rows = stmt
        .query_map(
            params![scope.server_url, scope.user_id],
            map_account_device_row,
        )
        .map_err(|err| InfraError::database("执行账号设备列表", err.to_string()))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|err| InfraError::database("读取账号设备列表", err.to_string()))
}

/// 按账号范围与主键读取单台账号主机；不在该账号关联内时返回 `None`，绝不回退全局设备行。
pub(super) fn load_account_device_row_by_id(
    conn: &rusqlite::Connection,
    scope: &AccountScope,
    device_id: DeviceId,
) -> Result<Option<RawDeviceRow>, InfraError> {
    let sql = format!(
        "{ACCOUNT_DEVICE_SELECT}
         WHERE ad.server_url = ?1 AND ad.user_id = ?2 AND ad.device_id = ?3"
    );
    conn.query_row(
        &sql,
        params![scope.server_url, scope.user_id, device_id.to_string()],
        map_account_device_row,
    )
    .optional()
    .map_err(|err| InfraError::database("读取单台账号设备", err.to_string()))
}
