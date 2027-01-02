//! 桌面端账号设备服务端优先串行变更与账号来源投影（`account_sync` 子模块）。
//!
//! 设计约束：所有账号设备的改名、收藏、WoL 与删除必须先等待服务端成功，再提交本地 SQLite 与缓存；
//! 服务端失败时本地保持不变。动作与同步共用 `sync_lock` 并在提交前后校验会话代次。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use chrono::Utc;
use nndesk_proto::{AccountScope, Device, EndpointIdentity, WakeOnLanConfig};
use nndesk_session_core::ports::storage::DeviceRepository;
use tracing::warn;

use super::{AccountSyncManager, StoredAccountSession, account_scope_from_session};
use crate::{
    runtime::WindowCommand,
    server_client::{PatchDeviceRequest, ServerDeviceView, server_device_to_host_snapshot},
};

impl AccountSyncManager {
    /// 获取当前账号会话、范围与代次；身份待确认是可恢复错误，不再歧义为未登录。
    async fn mutation_context(&self) -> Result<(StoredAccountSession, AccountScope, u64), String> {
        let (sess, scope, generation) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let sess = guard
                .session
                .clone()
                .ok_or_else(|| "请先登录自建服务器账号后再修改账号设备".to_owned())?;
            let user_id = sess
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "账号身份尚未确认，请联网同步后重试".to_owned())?;
            let scope = AccountScope::new(&sess.server_url, user_id);
            (sess, scope, self.session_generation.load(Ordering::SeqCst))
        };
        if !self.session_generation_matches_for_mutation(&scope, generation) {
            return Err("账号会话已切换，请重试".to_owned());
        }
        Ok((sess, scope, generation))
    }

    /// 在锁内核验操作入口捕获的 Scope 与代次，并仅返回仍属于该上下文的会话。
    pub(super) async fn mutation_context_for_scope(
        &self,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<(StoredAccountSession, AccountScope, u64), String> {
        let (sess, scope, generation) = self.mutation_context().await?;
        if generation != expected_gen || scope != *expected_scope {
            return Err("账号会话已切换，请重试".to_owned());
        }
        Ok((sess, scope, generation))
    }

    /// 在同一状态锁内同时校验账号范围、代次与登录态，供 HTTP 前和本地提交前复用。
    fn session_generation_matches_for_mutation(
        &self,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.session_generation.load(Ordering::SeqCst) == expected_gen
            && guard
                .session
                .as_ref()
                .and_then(account_scope_from_session)
                .as_ref()
                == Some(expected_scope)
    }

    /// 确认目标端点确在当前账号范围中，否则拒绝向服务端发起跨账号 PATCH/DELETE。
    async fn ensure_device_in_scope(
        &self,
        scope: &AccountScope,
        endpoint_id: &EndpointIdentity,
    ) -> Result<(), String> {
        let in_scope = self
            .device_repo
            .is_device_in_account_scope(scope, endpoint_id)
            .await
            .map_err(|err| format!("核对账号设备归属失败：{err}"))?;
        if !in_scope {
            return Err("目标设备不在当前账号的设备范围内".to_owned());
        }
        Ok(())
    }

    /// 将服务端接受的单台主机视图提交到 SQLite；失败时安排后台对账并返回明确说明。
    async fn commit_server_host_view(
        self: &Arc<Self>,
        scope: &AccountScope,
        endpoint_id: &EndpointIdentity,
        view: &ServerDeviceView,
        expected_gen: u64,
    ) -> Result<Device, String> {
        let Some(snapshot) = server_device_to_host_snapshot(view) else {
            self.schedule_background_reconcile();
            return Err(
                "服务器已接受变更，但返回的设备记录无法解析；已安排后台重新同步".to_owned(),
            );
        };
        if snapshot.endpoint_id != *endpoint_id {
            self.schedule_background_reconcile();
            return Err("服务器返回的设备端点与请求不一致；已安排后台重新同步".to_owned());
        }
        let write_result = {
            // 与会话安装/注销共用 session_op_lock，保证检查和 SQLite 提交之间不能插入切号。
            let _op_guard = self.session_op_lock.lock().await;
            if !self.session_generation_matches_for_mutation(scope, expected_gen) {
                return Err(
                    "账号会话已切换，服务器已接受变更但未写入本地；请刷新当前账号设备".to_owned(),
                );
            }
            self.device_repo
                .upsert_single_account_host(scope, &snapshot, Utc::now())
                .await
        };
        match write_result {
            Ok(device) => {
                self.refresh_account_cache(scope, device.clone(), expected_gen)
                    .await;
                Ok(device)
            }
            Err(err) => {
                self.schedule_background_reconcile();
                Err(format!(
                    "服务器已接受变更，但写入本地设备簿失败：{err}；已安排后台重新同步"
                ))
            }
        }
    }

    /// 立即从账号范围重读并以代次门禁刷新运行期缓存，同时唤醒主控制台快照。
    async fn refresh_account_cache(
        &self,
        scope: &AccountScope,
        fallback: Device,
        expected_gen: u64,
    ) {
        if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
            let devices = self
                .device_repo
                .list_account_devices(scope)
                .await
                .unwrap_or_else(|_| vec![fallback]);
            if rt.set_cached_devices_for_current_session(Some(scope.clone()), expected_gen, devices)
            {
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            }
        }
    }

    /// 后台调度一次非重绑定账号对账，修复“服务端已成功、本地写入失败”的短时分歧。
    fn schedule_background_reconcile(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            if let Err(err) = mgr.register_local_and_sync_with_rebind(false).await {
                warn!("设备变更本地提交失败后的后台对账未完成：{err}");
            }
        });
    }

    /// 远端请求返回 401 时在释放同步锁后清理失效会话，统一转为向上的中文错误字符串。
    async fn handle_mutation_error(
        &self,
        err: nndesk_platform::cloud::ServerApiError,
        generation: u64,
        action: &str,
    ) -> String {
        if err.is_unauthorized()
            && let Err(clear_err) = self.clear_local_session_if_generation(generation).await
        {
            warn!("{action}发现失效令牌，但清理本地会话失败：{clear_err}");
        }
        err.to_string()
    }

    /// 在 `sync_lock` 与 Scope/代次双重约束下执行单台主机 PATCH 并在成功后提交本地视图。
    async fn patch_device_and_commit(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        req: PatchDeviceRequest,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<Device, String> {
        let _guard = self.lock_sync().await;
        let (sess, scope, generation) = self
            .mutation_context_for_scope(expected_scope, expected_gen)
            .await?;
        self.ensure_device_in_scope(&scope, endpoint_id).await?;
        self.ensure_device_mutation_context(Some(expected_scope), expected_gen)?;
        let view = match self
            .api
            .patch_device(&sess.server_url, &sess.token, endpoint_id.as_str(), &req)
            .await
        {
            Ok(view) => view,
            Err(err) => {
                drop(_guard);
                return Err(self
                    .handle_mutation_error(err, generation, "变更账号设备")
                    .await);
            }
        };
        self.commit_server_host_view(&scope, endpoint_id, &view, generation)
            .await
    }

    /// 服务端优先重命名账号主机；兼容入口在调用时捕获上下文，再进入统一的 Scope 约束路径。
    pub async fn rename_synced_device(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        new_name: String,
    ) -> Result<Device, String> {
        let (_, scope, generation) = self.mutation_context().await?;
        self.rename_synced_device_for_scope(endpoint_id, new_name, &scope, generation)
            .await
    }

    /// 在调用方捕获的 Scope/代次约束下重命名，排队切号后不得重读新会话并发出旧请求。
    pub async fn rename_synced_device_for_scope(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        new_name: String,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<Device, String> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err("设备名称不能为空".to_owned());
        }
        let name: String = trimmed.chars().take(64).collect();
        let req = PatchDeviceRequest {
            name: Some(name),
            ..PatchDeviceRequest::default()
        };
        self.patch_device_and_commit(endpoint_id, req, expected_scope, expected_gen)
            .await
    }

    /// 服务端优先切换收藏状态；兼容入口同样在排队前捕获账号上下文。
    pub async fn set_synced_device_favorite(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        favorite: bool,
    ) -> Result<Device, String> {
        let (_, scope, generation) = self.mutation_context().await?;
        self.set_synced_device_favorite_for_scope(endpoint_id, favorite, &scope, generation)
            .await
    }

    /// 仅发送 `favorite`，并在锁内及 HTTP 前复核原始 Scope/代次，绝不携带设备名。
    pub async fn set_synced_device_favorite_for_scope(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        favorite: bool,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<Device, String> {
        let req = PatchDeviceRequest {
            favorite: Some(favorite),
            ..PatchDeviceRequest::default()
        };
        self.patch_device_and_commit(endpoint_id, req, expected_scope, expected_gen)
            .await
    }

    /// 在 `sync_lock` 内先核验账号范围与代次，再读取服务端权威收藏值并反转提交。
    /// 设计约束：收藏值不能在排队等待 `sync_lock` 前预读，避免账号切换后把旧账号计算值发往新账号。
    pub async fn toggle_synced_device_favorite_for_scope(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<Device, String> {
        let _guard = self.lock_sync().await;
        let (sess, scope, generation) = self
            .mutation_context_for_scope(expected_scope, expected_gen)
            .await?;
        let current = self
            .device_repo
            .list_account_devices(expected_scope)
            .await
            .map_err(|err| format!("读取账号设备列表失败：{err}"))?
            .into_iter()
            .find(|device| device.endpoint_id == *endpoint_id)
            .ok_or_else(|| "目标设备不在当前账号的设备范围内，无法切换收藏".to_owned())?;
        let next_favorite = !current.favorite;
        self.ensure_device_mutation_context(Some(expected_scope), expected_gen)?;
        let req = PatchDeviceRequest {
            favorite: Some(next_favorite),
            ..PatchDeviceRequest::default()
        };
        let view = match self
            .api
            .patch_device(&sess.server_url, &sess.token, endpoint_id.as_str(), &req)
            .await
        {
            Ok(view) => view,
            Err(err) => {
                drop(_guard);
                return Err(self
                    .handle_mutation_error(err, generation, "变更账号设备")
                    .await);
            }
        };
        if !self.session_generation_matches_for_mutation(&scope, expected_gen) {
            return Err(
                "账号会话已切换，服务器已接受变更但未写入本地；请刷新当前账号设备".to_owned(),
            );
        }
        self.commit_server_host_view(&scope, endpoint_id, &view, generation)
            .await
    }

    /// 服务端优先设置或清除 WoL；兼容入口在排队前捕获 Scope 与代次。
    pub async fn configure_synced_device_wol(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        wol: Option<WakeOnLanConfig>,
    ) -> Result<Device, String> {
        let (_, scope, generation) = self.mutation_context().await?;
        self.configure_synced_device_wol_for_scope(endpoint_id, wol, &scope, generation)
            .await
    }

    /// 显式三态发送 MAC、广播与端口，并在原始账号约束下执行，避免清除时保留旧端口或跨账号误写。
    pub async fn configure_synced_device_wol_for_scope(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        wol: Option<WakeOnLanConfig>,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<Device, String> {
        let req = match &wol {
            Some(config) => {
                config.validate().map_err(|err| err.to_string())?;
                PatchDeviceRequest {
                    wol_mac: Some(Some(config.mac_address.to_string())),
                    wol_broadcast: Some(Some(config.broadcast_addr.clone())),
                    wol_port: Some(Some(config.port)),
                    ..PatchDeviceRequest::default()
                }
            }
            None => PatchDeviceRequest {
                wol_mac: Some(None),
                wol_broadcast: Some(None),
                wol_port: Some(None),
                ..PatchDeviceRequest::default()
            },
        };
        self.patch_device_and_commit(endpoint_id, req, expected_scope, expected_gen)
            .await
    }

    /// 服务端优先解绑删除账号主机；兼容入口同样使用调用时的账号上下文。
    pub async fn delete_synced_device(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
    ) -> Result<(), String> {
        let (_, scope, generation) = self.mutation_context().await?;
        self.delete_synced_device_for_scope(endpoint_id, &scope, generation)
            .await
    }

    /// 成功后移除原始 Scope 的账号关联并立即撤销动态信任；过期上下文不得向新账号发 DELETE。
    pub async fn delete_synced_device_for_scope(
        self: &Arc<Self>,
        endpoint_id: &EndpointIdentity,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<(), String> {
        let _guard = self.lock_sync().await;
        let (sess, scope, generation) = self
            .mutation_context_for_scope(expected_scope, expected_gen)
            .await?;
        self.ensure_device_in_scope(&scope, endpoint_id).await?;
        self.ensure_device_mutation_context(Some(expected_scope), expected_gen)?;
        if let Err(err) = self
            .api
            .delete_device(&sess.server_url, &sess.token, endpoint_id.as_str())
            .await
        {
            drop(_guard);
            return Err(self
                .handle_mutation_error(err, generation, "删除账号设备")
                .await);
        }
        let _op_guard = self.session_op_lock.lock().await;
        if !self.session_generation_matches_for_mutation(&scope, generation) {
            return Err("账号会话已切换，服务器已接受删除但未修改当前设备簿".to_owned());
        }
        if let Err(err) = self
            .device_repo
            .remove_single_account_host(&scope, endpoint_id)
            .await
        {
            drop(_op_guard);
            self.schedule_background_reconcile();
            return Err(format!(
                "服务器已接受删除，但移除本地关联失败：{err}；已安排后台重新同步"
            ));
        }
        {
            // 内存清理与代次/Scope 核验必须位于同一状态锁内，避免旧 DELETE 清掉新账号的信任端点。
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let current_scope = guard.session.as_ref().and_then(account_scope_from_session);
            if self.session_generation.load(Ordering::SeqCst) != generation
                || current_scope.as_ref() != Some(&scope)
            {
                drop(_op_guard);
                self.schedule_background_reconcile();
                return Err("账号会话已切换，旧删除已完成但未清理当前会话状态".to_string());
            }
            guard.synced_endpoints.retain(|ep| ep != endpoint_id);
            guard.peer_hints.remove(endpoint_id.as_str());
        }
        drop(_op_guard);
        self.apply_effective_access_policy()?;
        if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
            let devices = self
                .device_repo
                .list_account_devices(&scope)
                .await
                .unwrap_or_default();
            if rt.set_cached_devices_for_current_session(Some(scope.clone()), generation, devices) {
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            }
        }
        Ok(())
    }

    /// 用户显式触发本机主机重新绑定：独立桌面直接 `rebind: true` 注册；
    /// 委派桌面通过显式 `RebindLocalHost` IPC 由系统服务 `H` 完成并等待真实确认快照。
    pub async fn rebind_local_host(self: &Arc<Self>) -> Result<(), String> {
        // 在任何等待前捕获目标账号与代次；独立模式与委派模式共用同一约束。
        let (sess, scope, expected_gen) = self.mutation_context().await?;
        if let Some(svc) = &self.service_host {
            let fresh_result = svc
                .rebind_local_host(&sess.server_url, sess.user_id.as_deref())
                .await;
            let fresh_snapshot = fresh_result?;
            if !self.session_generation_matches_for_mutation(&scope, expected_gen) {
                return Err("账号会话已切换，重绑定已取消".to_owned());
            }
            if fresh_snapshot.local_host_binding_state
                != Some(nndesk_platform::HostCloudBindingStateDto::Bound)
            {
                return Err("系统服务尚未确认本机已恢复账号绑定状态，请稍后重试".to_owned());
            }
            self.ensure_device_mutation_context(Some(&scope), expected_gen)
                .map_err(|_| "账号会话已切换，重绑定已取消".to_string())?;
            // 系统服务已经确认 H 重绑定；桌面端必须等 fresh list 对账后再原子清解绑。
            self.register_local_and_sync_after_external_rebind_for_scope(&scope, expected_gen)
                .await?;
            self.ensure_device_mutation_context(Some(&scope), expected_gen)
                .map_err(|_| "账号会话已切换，重绑定已取消".to_string())?;
            if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
                let _ = rt.refresh_devices_cache_from_source().await;
            }
            return Ok(());
        }
        // 注册事务内部双重核验并仅在真实成功后清解绑标记；此处绝不能把 Ok(0) 再清成成功。
        self.register_local_and_sync_with_rebind_for_scope(true, &scope, expected_gen)
            .await?;
        self.ensure_device_mutation_context(Some(&scope), expected_gen)
            .map_err(|_| "账号会话已切换，重绑定已取消".to_string())?;
        if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
            let _ = rt.refresh_devices_cache_from_source().await;
        }
        Ok(())
    }
}
