//! SQLite 设备仓储端口实现，集中管理 trait 适配与事务入口。
//!
//! @author kongweiguang

use chrono::{DateTime, Utc};
use nndesk_proto::{
    AccountHostSnapshot, AccountScope, Device, DeviceId, EndpointIdentity, LocalDeviceProvenance,
    QuickAppLaunchMode, QuickLaunchApp, StreamProfile,
};
use nndesk_session_core::{AppError, ports::storage::DeviceRepository};
use rusqlite::params;
use uuid::Uuid;

use super::{SqliteDeviceRepository, apps, run_blocking};
use crate::{
    error::InfraError,
    storage::sqlite_codec::{hydrate_devices, load_device_rows_with_filter},
};

#[async_trait::async_trait]
impl DeviceRepository for SqliteDeviceRepository {
    /// 列出全部已持久化设备及其快速启动资料。
    async fn list_devices(&self) -> Result<Vec<Device>, AppError> {
        let repo = self.clone();
        run_blocking("列出全部设备", move || {
            let conn = repo.lock_conn()?;
            let rows = load_device_rows_with_filter(&conn, "", None)?;
            hydrate_devices(&conn, rows)
        })
        .await
    }

    /// 按主键读取设备并水合本地预设与快速启动应用。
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

    /// 按节点唯一标识查找设备，供目录去重与主键复用。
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

    /// 在一个写事务内完整保存设备主体与快速启动子表。
    async fn save_device(&self, device: &Device) -> Result<(), AppError> {
        self.save_scoped(device, super::SaveScope::Full)
            .await
            .map(|_| ())
    }

    /// 更新设备普通资料时避免用旧快照覆盖快速启动应用。
    async fn save_device_details(&self, device: &Device) -> Result<(), AppError> {
        self.save_scoped(device, super::SaveScope::Details)
            .await
            .map(|_| ())
    }

    /// 在同一写事务内插入本地设备或提升隐藏账号行，提交后回读完整本地扩展资料。
    async fn save_explicit_local_device(&self, device: &Device) -> Result<Device, AppError> {
        let id = self
            .save_scoped(device, super::SaveScope::ExplicitLocal)
            .await?;
        self.get_device(id)
            .await?
            .ok_or_else(|| AppError::NotFound("保存后读取显式本地设备失败".into()))
    }

    /// 按节点幂等认领临时发现设备，避免并发首次保存产生重复项。
    async fn ensure_device_persisted(&self, device: &Device) -> Result<DeviceId, AppError> {
        self.save_scoped(device, super::SaveScope::Ensure).await
    }

    /// 通过共享事务逻辑原子添加单个或批量快速启动应用。
    async fn batch_add_quick_apps_atomic(
        &self,
        id: DeviceId,
        items: Vec<QuickLaunchApp>,
    ) -> Result<Device, AppError> {
        self.edit_apps(id, apps::Edit::Upsert(items)).await
    }

    /// 删除一条快速启动应用并压紧对应模式的序号。
    async fn remove_quick_app_atomic(
        &self,
        id: DeviceId,
        app_id: Uuid,
    ) -> Result<Device, AppError> {
        self.edit_apps(id, apps::Edit::Remove(app_id)).await
    }

    /// 持锁核对快速启动应用完整排列后原子更新顺序。
    async fn reorder_quick_apps_atomic(
        &self,
        id: DeviceId,
        mode: QuickAppLaunchMode,
        ids: &[Uuid],
    ) -> Result<Device, AppError> {
        self.edit_apps(id, apps::Edit::Reorder(mode, ids.to_vec()))
            .await
    }

    /// 只更新设备记忆页签，不重写并发维护的应用列表。
    async fn set_device_last_app_tab_atomic(
        &self,
        id: DeviceId,
        tab: QuickAppLaunchMode,
    ) -> Result<Device, AppError> {
        self.edit_apps(id, apps::Edit::Tab(tab)).await
    }

    /// 原子对账一个账号范围并清理服务器已解绑的关联行。
    async fn reconcile_account_hosts(
        &self,
        scope: &AccountScope,
        hosts: &[AccountHostSnapshot],
        now: DateTime<Utc>,
    ) -> Result<Vec<Device>, AppError> {
        self.reconcile_account_hosts_impl(scope, hosts, now).await
    }

    /// 按服务器和用户隔离读取账号主机，并保留本地扩展资料。
    async fn list_account_devices(&self, scope: &AccountScope) -> Result<Vec<Device>, AppError> {
        self.list_account_devices_impl(scope).await
    }

    /// 按账号范围与主键读取单台账号主机，避免回退全局设备行泄露其他账号字段。
    async fn get_account_device(
        &self,
        scope: &AccountScope,
        device_id: DeviceId,
    ) -> Result<Option<Device>, AppError> {
        self.get_account_device_impl(scope, device_id).await
    }

    /// 读取显式本地设备与迁移前来源未知的旧设备。
    async fn list_local_devices(&self) -> Result<Vec<Device>, AppError> {
        self.list_local_devices_impl().await
    }

    /// 清空账号关联，不删除设备簿主体或用户保存的快速启动数据。
    async fn clear_account_scope(&self, scope: &AccountScope) -> Result<(), AppError> {
        self.clear_account_scope_impl(scope).await
    }

    /// 增量更新一台账号主机并返回完整设备聚合。
    async fn upsert_single_account_host(
        &self,
        scope: &AccountScope,
        host: &AccountHostSnapshot,
        now: DateTime<Utc>,
    ) -> Result<Device, AppError> {
        self.upsert_single_account_host_impl(scope, host, now).await
    }

    /// 只删除账号关联记录，保留对应设备主键及本地资料。
    async fn remove_single_account_host(
        &self,
        scope: &AccountScope,
        endpoint_id: &EndpointIdentity,
    ) -> Result<bool, AppError> {
        self.remove_single_account_host_impl(scope, endpoint_id)
            .await
    }

    /// 更新设备来源标记而不重写设备聚合或关联子表。
    async fn set_device_provenance(
        &self,
        id: DeviceId,
        provenance: LocalDeviceProvenance,
    ) -> Result<(), AppError> {
        self.set_device_provenance_impl(id, provenance).await
    }

    /// 核对端点是否仍属于服务器与用户共同限定的账号范围。
    async fn is_device_in_account_scope(
        &self,
        scope: &AccountScope,
        endpoint_id: &EndpointIdentity,
    ) -> Result<bool, AppError> {
        self.is_device_in_account_scope_impl(scope, endpoint_id)
            .await
    }

    /// 按节点标识单列原子更新设备默认画质配置，避免整行保存覆盖并发编辑。
    async fn update_device_default_profile(
        &self,
        endpoint_id: &EndpointIdentity,
        profile: &StreamProfile,
    ) -> Result<bool, AppError> {
        profile.validate()?;
        let repo = self.clone();
        let endpoint = endpoint_id.as_str().to_owned();
        let profile = profile.clone();
        run_blocking("原子更新设备默认画质配置", move || {
            let profile_json = serde_json::to_string(&profile)
                .map_err(|err| InfraError::database("序列化默认画质配置", err.to_string()))?;
            let conn = repo.lock_conn()?;
            let updated = conn
                .execute(
                    "UPDATE devices SET default_profile_json = ?1, updated_at = ?2 WHERE endpoint_id = ?3",
                    params![profile_json, Utc::now().to_rfc3339(), endpoint],
                )
                .map_err(|err| InfraError::database("更新设备默认画质配置列", err.to_string()))?;
            Ok(updated > 0)
        })
        .await
    }

    /// 删除设备行并由外键级联清除其账号关联及本地子表。
    async fn delete_device(&self, id: DeviceId) -> Result<bool, AppError> {
        let repo = self.clone();
        run_blocking("删除设备", move || {
            let conn = repo.lock_conn()?;
            let affected = conn
                .execute("DELETE FROM devices WHERE id = ?1", params![id.to_string()])
                .map_err(|err| InfraError::database("删除设备记录", err.to_string()))?;
            Ok(affected > 0)
        })
        .await
    }
}
