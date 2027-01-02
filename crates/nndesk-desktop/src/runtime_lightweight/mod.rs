//! 免视频流轻量 Plane 0+3 会话池回收与应用目录查询（`DesktopRuntime` 子模块入口）。
//!
//! @author kongweiguang

mod connect;

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    InstalledAppDescriptor, ShutdownDeadline,
    ports::{system::RemoteAppCatalogEntry, transport::PeerTransport},
};
use nndesk_domain::{DeviceId, EndpointIdentity};

use super::{CachedFileTransport, DesktopRuntime};

impl DesktopRuntime {
    /// 驱逐并回收指定节点的缓存轻量 Plane 0+3 连接。
    pub fn evict_file_transport(&self, endpoint_id: &EndpointIdentity) {
        let removed = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(endpoint_id);
        if let Some(entry) = removed {
            entry.cancel.cancel();
            let transport = entry.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = transport
                    .close("evict lightweight transport", deadline.as_instant())
                    .await;
            });
        }
    }

    /// 按设备主键检查 4 类消费者（活跃端口映射监听/启用规则、打开态终端窗、打开态文件传输窗、进行中文件传输任务）：
    /// 当全部消费者均为空时，立即关闭并驱逐该设备缓存的免视频轻量 `CachedFileTransport`。
    pub fn reclaim_idle_file_transport(&self, device_id: DeviceId) {
        let has_active_pf_listener = self
            .port_forward_runtime
            .active_count_for_session(nndesk_domain::SessionId(device_id.0), Some(device_id))
            > 0;
        if has_active_pf_listener {
            return;
        }
        let has_enabled_pf_rule = {
            let owners = self
                .port_forward_owners
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.port_forward
                .list_rules()
                .into_iter()
                .any(|rule| rule.enabled && owners.get(&rule.id) == Some(&device_id))
        };
        if has_enabled_pf_rule {
            return;
        }
        if self
            .active_terminal_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&device_id)
        {
            return;
        }
        if self
            .active_transfer_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&device_id)
        {
            return;
        }
        if self
            .transfer_manager
            .has_active_transfers_for_device(device_id)
        {
            return;
        }
        self.app_resources.with_idle_device(device_id, || {
            self.force_evict_file_transport_for_device(device_id);
            true
        });
    }

    /// 兼容入口：委托调用 `reclaim_idle_file_transport` 执行多消费者感知的空闲轻量连接回收。
    pub fn evict_file_transport_for_device(&self, device_id: DeviceId) {
        self.reclaim_idle_file_transport(device_id);
    }

    /// 强制驱逐并关闭指定设备的全部缓存免视频轻量连接，返回实际驱逐条数（供用户显式断开设备连接时使用）。
    pub fn force_evict_file_transport_for_device(&self, device_id: DeviceId) -> usize {
        let removed: Vec<CachedFileTransport> = {
            let mut guard = self
                .file_transports
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let matched_keys: Vec<EndpointIdentity> = guard
                .iter()
                .filter(|(_, entry)| entry.device_id == device_id)
                .map(|(ep, _)| ep.clone())
                .collect();
            matched_keys
                .into_iter()
                .filter_map(|ep| guard.remove(&ep))
                .collect()
        };
        let count = removed.len();
        for entry in removed {
            entry.cancel.cancel();
            let transport = entry.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = transport
                    .close("lightweight transport evicted", deadline.as_instant())
                    .await;
            });
        }
        count
    }

    /// 零阻塞读取指定设备在轻量 Plane 0+3 缓存连接中已获取的远端已安装应用列表。
    pub fn cached_lightweight_installed_apps(
        &self,
        device_id: DeviceId,
    ) -> Vec<InstalledAppDescriptor> {
        self.cached_lightweight_apps_v2(device_id)
            .into_iter()
            .map(Into::into)
            .collect()
    }

    /// 读取当前轻量连接的完整快照，断线后不复用已取消代次。
    pub fn cached_lightweight_apps_v2(&self, device_id: DeviceId) -> Vec<RemoteAppCatalogEntry> {
        let guard = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard
            .values()
            .find(|entry| entry.device_id == device_id && !entry.cancel.is_cancelled())
            .map(|entry| entry.catalog.cached())
            .unwrap_or_default()
    }

    /// 未开启远程桌面窗口时通过免视频轻量 Plane 0+3 会话查询目标设备已安装应用列表。
    pub async fn query_installed_apps_via_lightweight(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        Ok(self
            .query_apps_v2(device_id)
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// 按实际返回的连接选择接收泵，不能因存在非活跃会话而把轻量响应送错等待队列。
    pub async fn query_apps_v2(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        let _guard = self.app_resources.for_device(device_id).await;
        self.with_catalog(device_id, |catalog, transport| {
            Box::pin(async move { catalog.query(transport.as_ref()).await })
        })
        .await
    }

    /// 复用设备连接与目录锁，使单应用目录请求不会与其他应用查询相互回收。
    pub async fn query_standalone_apps(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        let _guard = self.app_resources.for_device(device_id).await;
        self.with_catalog(device_id, |catalog, transport| {
            Box::pin(async move { catalog.query_standalone(transport.as_ref()).await })
        })
        .await
    }

    /// 缓存命中不拨号；一次建链服务所有缺失图标批次。
    pub async fn query_app_icons(
        self: &Arc<Self>,
        device_id: DeviceId,
        paths: Vec<String>,
    ) -> Result<crate::app_catalog::Icons, String> {
        let mut cache = self.app_resources.for_device(device_id).await;
        crate::app_catalog::cached_icons(&mut cache, paths, |missing| async move {
            self.with_catalog(device_id, move |catalog, transport| {
                Box::pin(async move {
                    catalog
                        .request_icons(missing, |request| {
                            let transport = transport.clone();
                            async move { transport.send_control(&request).await }
                        })
                        .await
                })
            })
            .await
        })
        .await
    }

    /// 把请求绑定到实际接收泵，确保两类查询在失败时也回收空闲轻量连接。
    async fn with_catalog<Output>(
        self: &Arc<Self>,
        device_id: DeviceId,
        query: impl for<'request> FnOnce(
            &'request crate::app_catalog::AppCatalog,
            Arc<dyn PeerTransport>,
        ) -> std::pin::Pin<
            Box<dyn Future<Output = Result<Output, String>> + Send + 'request>,
        >,
    ) -> Result<Output, String> {
        let _lease = self.app_resource_lease(device_id);
        let (endpoint_id, transport, lightweight) = self
            .get_or_connect_file_transport(device_id)
            .await
            .map_err(|err| format!("无法连接远端应用目录：{err}"))?;
        if !lightweight {
            let session = self
                .find_viewer_session_for_effective_device(device_id)
                .into_iter()
                .chain(self.active_sessions_for_device(device_id, endpoint_id.as_str()))
                .find(|session| {
                    session
                        .active_transport()
                        .is_some_and(|active| Arc::ptr_eq(&active, &transport))
                })
                .ok_or_else(|| "桌面会话已断开".to_owned())?;
            session.catalog.capabilities.send_replace(
                session
                    .orchestrator
                    .remote_capabilities_ext()
                    .map(|info| info.feature_bits),
            );
            return query(&session.catalog, transport).await;
        }

        async {
            let catalog = {
                let guard = self
                    .file_transports
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let entry = guard
                    .get(&endpoint_id)
                    .filter(|entry| {
                        !entry.cancel.is_cancelled() && Arc::ptr_eq(&entry.transport, &transport)
                    })
                    .ok_or_else(|| "轻量会话连接已断开，请重试或手动填写应用路径".to_owned())?;
                Arc::clone(&entry.catalog)
            };
            query(&catalog, transport).await
        }
        .await
    }

    /// 查询取消时仍归还借用并尝试空闲回收，不让异常路径遗留轻量连接。
    pub(crate) fn app_resource_lease(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> crate::app_catalog::AppResourceLease {
        let runtime = Arc::downgrade(self);
        self.app_resources.lease(device_id, move || {
            if let Some(runtime) = runtime.upgrade() {
                runtime.reclaim_idle_file_transport(device_id);
            }
        })
    }
}
