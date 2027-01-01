//! SQLite 账号主机同步的事务编排入口。
//!
//! @author kongweiguang

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use nndesk_application::AppError;
use nndesk_domain::{
    AccountHostSnapshot, AccountScope, Device, DeviceId, EndpointIdentity, LocalDeviceProvenance,
};
use rusqlite::{TransactionBehavior, params};

use super::{SqliteDeviceRepository, run_blocking};
use crate::{
    error::InfraError,
    storage::sqlite_codec::{hydrate_devices, load_device_rows_with_filter},
};

#[path = "sqlite_account_device_sql.rs"]
mod sql;

impl SqliteDeviceRepository {
    /// 在一个写事务内同步服务端主机快照并剪除当前账号已解绑的关联。
    pub(super) async fn reconcile_account_hosts_impl(
        &self,
        scope: &AccountScope,
        hosts: &[AccountHostSnapshot],
        now: DateTime<Utc>,
    ) -> Result<Vec<Device>, AppError> {
        let repo = self.clone();
        let scope = scope.clone();
        let hosts = hosts.to_vec();
        run_blocking("对账账号设备", move || {
            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| InfraError::database("开启账号设备对账事务", err.to_string()))?;
            for host in &hosts {
                sql::upsert_account_host_tx(&tx, &scope, host, now)?;
            }

            let retained: HashSet<_> = hosts
                .iter()
                .map(|host| host.endpoint_id.as_str().to_owned())
                .collect();
            for endpoint_id in sql::account_endpoint_ids(&tx, &scope)? {
                if !retained.contains(&endpoint_id) {
                    tx.execute(
                        "DELETE FROM account_devices
                         WHERE server_url = ?1 AND user_id = ?2 AND endpoint_id = ?3",
                        params![scope.server_url, scope.user_id, endpoint_id],
                    )
                    .map_err(|err| InfraError::database("剪除已解绑账号主机", err.to_string()))?;
                }
            }
            sql::cleanup_orphan_account_only_devices_tx(&tx)?;

            let rows = sql::load_account_device_rows(&tx, &scope)?;
            let devices = hydrate_devices(&tx, rows)?;
            tx.commit()
                .map_err(|err| InfraError::database("提交账号设备对账事务", err.to_string()))?;
            Ok(devices)
        })
        .await
    }

    /// 通过关联表筛选账号并用该账号快照覆盖服务端可控字段。
    pub(super) async fn list_account_devices_impl(
        &self,
        scope: &AccountScope,
    ) -> Result<Vec<Device>, AppError> {
        let repo = self.clone();
        let scope = scope.clone();
        run_blocking("列出账号设备", move || {
            let conn = repo.lock_conn()?;
            let rows = sql::load_account_device_rows(&conn, &scope)?;
            hydrate_devices(&conn, rows)
        })
        .await
    }

    /// 按账号范围与主键读取单台账号主机，服务端字段取关联表，本地扩展字段取设备主表。
    pub(super) async fn get_account_device_impl(
        &self,
        scope: &AccountScope,
        device_id: DeviceId,
    ) -> Result<Option<Device>, AppError> {
        let repo = self.clone();
        let scope = scope.clone();
        run_blocking("按账号读取设备", move || {
            let conn = repo.lock_conn()?;
            let Some(row) = sql::load_account_device_row_by_id(&conn, &scope, device_id)? else {
                return Ok(None);
            };
            Ok(hydrate_devices(&conn, vec![row])?.into_iter().next())
        })
        .await
    }

    /// 按来源过滤本机设备，排除仅因账号绑定而创建的设备行。
    pub(super) async fn list_local_devices_impl(&self) -> Result<Vec<Device>, AppError> {
        let repo = self.clone();
        run_blocking("列出本地设备", move || {
            let conn = repo.lock_conn()?;
            let rows = load_device_rows_with_filter(
                &conn,
                "WHERE local_provenance = ?1",
                Some(LocalDeviceProvenance::ExplicitLocal.as_str()),
            )?;
            hydrate_devices(&conn, rows)
        })
        .await
    }

    /// 清理账号关联记录，并在同一写事务内回收无任何本地资料残留的孤儿 `account_only` 设备行。
    pub(super) async fn clear_account_scope_impl(
        &self,
        scope: &AccountScope,
    ) -> Result<(), AppError> {
        let repo = self.clone();
        let scope = scope.clone();
        run_blocking("清理账号设备范围", move || {
            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| InfraError::database("开启清理账号范围事务", err.to_string()))?;
            tx.execute(
                "DELETE FROM account_devices WHERE server_url = ?1 AND user_id = ?2",
                params![scope.server_url, scope.user_id],
            )
            .map_err(|err| InfraError::database("清理账号设备关联", err.to_string()))?;
            sql::cleanup_orphan_account_only_devices_tx(&tx)?;
            tx.commit()
                .map_err(|err| InfraError::database("提交清理账号范围事务", err.to_string()))?;
            Ok(())
        })
        .await
    }

    /// 在单个事务内更新一台主机，保留已有设备主键与用户维护的本地资料。
    pub(super) async fn upsert_single_account_host_impl(
        &self,
        scope: &AccountScope,
        host: &AccountHostSnapshot,
        now: DateTime<Utc>,
    ) -> Result<Device, AppError> {
        let repo = self.clone();
        let scope = scope.clone();
        let host = host.clone();
        run_blocking("增量同步账号主机", move || {
            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| InfraError::database("开启账号主机事务", err.to_string()))?;
            let device_id = sql::upsert_account_host_tx(&tx, &scope, &host, now)?;
            let rows = sql::load_account_device_rows(&tx, &scope)?;
            let device = hydrate_devices(&tx, rows)?
                .into_iter()
                .find(|item| item.id == device_id)
                .ok_or_else(|| InfraError::database("读取已同步账号主机", "关联行未写入"))?;
            tx.commit()
                .map_err(|err| InfraError::database("提交账号主机事务", err.to_string()))?;
            Ok(device)
        })
        .await
    }

    /// 移除一个账号的主机关联行，并回收无本地资料且无其他账号引用的孤儿 `account_only` 设备行。
    pub(super) async fn remove_single_account_host_impl(
        &self,
        scope: &AccountScope,
        endpoint_id: &EndpointIdentity,
    ) -> Result<bool, AppError> {
        let repo = self.clone();
        let scope = scope.clone();
        let endpoint_id = endpoint_id.as_str().to_owned();
        run_blocking("移除账号主机关联", move || {
            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| InfraError::database("开启移除账号主机事务", err.to_string()))?;
            let removed = tx
                .execute(
                    "DELETE FROM account_devices
                     WHERE server_url = ?1 AND user_id = ?2 AND endpoint_id = ?3",
                    params![scope.server_url, scope.user_id, endpoint_id],
                )
                .map_err(|err| InfraError::database("移除账号主机关联", err.to_string()))?;
            if removed > 0 {
                sql::cleanup_orphan_account_only_devices_tx(&tx)?;
            }
            tx.commit()
                .map_err(|err| InfraError::database("提交移除账号主机事务", err.to_string()))?;
            Ok(removed > 0)
        })
        .await
    }

    /// 更新单台设备的来源标记，不重写设备聚合或任何关联快速启动资料。
    pub(super) async fn set_device_provenance_impl(
        &self,
        id: DeviceId,
        provenance: LocalDeviceProvenance,
    ) -> Result<(), AppError> {
        let repo = self.clone();
        run_blocking("更新设备来源", move || {
            let conn = repo.lock_conn()?;
            conn.execute(
                "UPDATE devices SET local_provenance = ?1 WHERE id = ?2",
                params![provenance.as_str(), id.to_string()],
            )
            .map_err(|err| InfraError::database("更新设备来源标记", err.to_string()))?;
            Ok(())
        })
        .await
    }

    /// 用主键范围查询账号归属，不依赖设备簿中可被其他账号刷新覆盖的共享字段。
    pub(super) async fn is_device_in_account_scope_impl(
        &self,
        scope: &AccountScope,
        endpoint_id: &EndpointIdentity,
    ) -> Result<bool, AppError> {
        let repo = self.clone();
        let scope = scope.clone();
        let endpoint_id = endpoint_id.as_str().to_owned();
        run_blocking("核对账号设备归属", move || {
            let conn = repo.lock_conn()?;
            conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM account_devices
                    WHERE server_url = ?1 AND user_id = ?2 AND endpoint_id = ?3
                 )",
                params![scope.server_url, scope.user_id, endpoint_id],
                |row| row.get(0),
            )
            .map_err(|err| InfraError::database("查询账号设备归属", err.to_string()))
        })
        .await
    }
}
