//! 自建服务器本机设备注册、重绑定对账与解绑状态更新（`account_sync::tasks` 子模块入口）。
//!
//! @author kongweiguang

mod heartbeat;
mod relay_sync;
mod session_lifecycle;

pub(in crate::account_sync) use relay_sync::urls_contain_relay;

use std::sync::atomic::Ordering;

use nndesk_application::ports::transport::TransportEndpoint;
use nndesk_domain::{AccountScope, EndpointIdentity};
use nndesk_infrastructure::cloud::is_device_unbound_error;
use tracing::debug;

use super::{AccountSyncManager, account_scope_from_session};
use crate::{
    server_client::{RegisterDeviceRequest, device_os_to_api, is_controller_device_view},
    shared_peer::{current_device_os, resolve_effective_device_name},
};

impl AccountSyncManager {
    /// 绑定本机节点并拉取完整账号设备列表；普通入口在调用时捕获上下文，待确认身份会先恢复。
    pub(super) async fn register_local_and_sync_with_rebind(
        &self,
        force_rebind: bool,
    ) -> Result<usize, String> {
        self.register_local_and_sync_with_rebind_inner(force_rebind, None, false)
            .await
    }

    /// 显式重绑定专用入口：将调用方捕获的目标 Scope/代次透传到同步锁内，禁止排队后改投新账号。
    pub(super) async fn register_local_and_sync_with_rebind_for_scope(
        &self,
        force_rebind: bool,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<usize, String> {
        self.register_local_and_sync_with_rebind_inner(
            force_rebind,
            Some((expected_scope.clone(), expected_gen)),
            false,
        )
        .await
    }

    /// 系统服务已确认外部重绑定后仅拉取新清单；清解绑必须与本次 fresh list 对账原子提交。
    pub(super) async fn register_local_and_sync_after_external_rebind_for_scope(
        &self,
        expected_scope: &AccountScope,
        expected_gen: u64,
    ) -> Result<usize, String> {
        self.register_local_and_sync_with_rebind_inner(
            false,
            Some((expected_scope.clone(), expected_gen)),
            true,
        )
        .await
    }

    /// 注册与对账的统一事务；`force_rebind` 的过期路径必须报错，普通同步才允许丢弃为 `Ok(0)`。
    /// 目标 Host 校验仅覆盖独立重绑定与委派外部确认，普通委派 Controller 登录不要求云端已存在 H。
    async fn register_local_and_sync_with_rebind_inner(
        &self,
        force_rebind: bool,
        expected_context: Option<(AccountScope, u64)>,
        external_rebind_confirmed: bool,
    ) -> Result<usize, String> {
        let _sync_guard = self.lock_sync().await;
        // 只有本次注册成功或系统服务已确认重绑定，才允许 fresh list 对账时清解绑。
        let mut rebind_confirmed = external_rebind_confirmed;
        let (sess, scope, expected_gen, local_unbound) = if let Some((expected_scope, generation)) =
            expected_context
        {
            let (sess, scope, generation) = self
                .mutation_context_for_scope(&expected_scope, generation)
                .await?;
            let local_unbound = self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .local_host_unbound;
            (sess, scope, generation, local_unbound)
        } else {
            let (sess, generation) = {
                let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let sess = guard.session.clone().ok_or_else(|| {
                    nndesk_ui::i18n::t("desktop.account.sign_in_required_to_sync").to_owned()
                })?;
                (sess, self.session_generation.load(Ordering::SeqCst))
            };
            if account_scope_from_session(&sess).is_none() {
                self.ensure_account_identity(generation).await?;
            }
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != generation {
                if force_rebind {
                    return Err(
                        nndesk_ui::i18n::t("desktop.account.session_switched_cancelled").to_owned(),
                    );
                }
                return Ok(0);
            }
            let sess = guard.session.clone().ok_or_else(|| {
                nndesk_ui::i18n::t("desktop.account.session_switched_cancelled").to_owned()
            })?;
            let scope = account_scope_from_session(&sess).ok_or_else(|| {
                nndesk_ui::i18n::t("desktop.account.identity_unconfirmed").to_owned()
            })?;
            (sess, scope, generation, guard.local_host_unbound)
        };
        if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
            return Ok(0);
        }

        // P1-A：初始登录与显式重新绑定必须先探测设备列表可读且令牌有效，再执行可能清除服务端解绑墓碑
        // 的 `rebind` 注册；列表失败时立即返回，绝不先清墓碑或改写本地 `settings.toml`。
        if force_rebind {
            if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                return Ok(0);
            }
            match self
                .api
                .list_devices_full(&sess.server_url, &sess.token)
                .await
            {
                Ok(_) => {}
                Err(err) => {
                    if err.contains("unauthorized") {
                        drop(_sync_guard);
                        let _ = self.clear_local_session_if_generation(expected_gen).await;
                    }
                    return Err(err);
                }
            }
            if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                debug!("账号设备探测响应到达时登录会话已切换，已丢弃旧代次结果");
                return Ok(0);
            }
        }

        let delegated = self.service_host.is_some();
        let mut deferred_host_name: Option<(EndpointIdentity, String)> = None;
        let local_id = self.endpoint.local_endpoint_id();
        let local_addr = self.endpoint.local_peer_address().ok();
        let direct_addrs = local_addr
            .as_ref()
            .map(|a| a.direct_addrs.clone())
            .unwrap_or_default();
        let relay_url = local_addr
            .as_ref()
            .and_then(|a| a.relay_url.clone())
            .or_else(|| sess.relay_url.clone());
        let raw_name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let effective_name = resolve_effective_device_name(&raw_name);
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = effective_name.clone();
        self.host_orchestrator.update_host_name(&effective_name);

        // 被解绑后绝不自动重注册；只有显式登录/注册/重新绑定才能恢复上绑。
        if force_rebind || !local_unbound {
            let host_endpoint_id = self
                .service_host
                .as_ref()
                .map(|service| service.endpoint_id().as_str().to_owned());
            let reg_req = RegisterDeviceRequest {
                endpoint_id: local_id.as_str().to_owned(),
                name: effective_name,
                os: device_os_to_api(current_device_os()).to_owned(),
                // 委派桌面端只注册纯主控身份 `V`，真实主机 `H` 由系统服务以 `role = "host"` 注册。
                role: Some(if delegated {
                    "controller".to_owned()
                } else {
                    "host".to_owned()
                }),
                favorite: None,
                wol_mac: None,
                wol_broadcast: None,
                wol_port: None,
                host_endpoint_id,
                client_kind: Some("desktop".to_owned()),
                // 委派模式下显式重绑定通过 `RebindLocalHost` 由系统服务 `H` 完成，桌面 `V` 始终普通注册。
                rebind: if delegated { false } else { force_rebind },
                relay_url,
                direct_addrs,
            };
            if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                return Ok(0);
            }
            match self
                .api
                .register_device(&sess.server_url, &sess.token, &reg_req)
                .await
            {
                Ok(view) => {
                    let Ok(view_endpoint) = EndpointIdentity::parse(&view.endpoint_id) else {
                        return Err(nndesk_ui::i18n::t(
                            "desktop.account.register_invalid_endpoint",
                        )
                        .to_owned());
                    };
                    if view_endpoint != local_id {
                        return Err(nndesk_ui::i18n::t(
                            "desktop.account.register_mismatched_endpoint",
                        )
                        .to_owned());
                    }
                    if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                        debug!("账号本机注册响应到达时登录会话已切换，已丢弃旧代次结果");
                        return Ok(0);
                    }
                    if force_rebind {
                        // 注册成功只确认服务端接受重绑；旧内存清单仍不得在此恢复动态信任。
                        rebind_confirmed = true;
                    }
                    if !delegated {
                        deferred_host_name = Some((view_endpoint, view.name.clone()));
                    }
                }
                Err(err) if is_device_unbound_error(&err) => {
                    self.set_local_host_unbound_if_generation(expected_gen, true)?;
                    if force_rebind {
                        return Err(nndesk_ui::i18n::tf(
                            "desktop.account.device_still_unbound",
                            &[("error", &err)],
                        ));
                    }
                }
                Err(err) => {
                    if err.contains("unauthorized") {
                        drop(_sync_guard);
                        let _ = self.clear_local_session_if_generation(expected_gen).await;
                    }
                    return Err(err);
                }
            }
        }

        if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
            return Ok(0);
        }
        // 注册后的列表必须是本次注册之后的 fresh response；失败不得回退注册前清单恢复信任。
        let cloud_resp = match self
            .api
            .list_devices_full(&sess.server_url, &sess.token)
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                if err.contains("unauthorized") {
                    drop(_sync_guard);
                    let _ = self.clear_local_session_if_generation(expected_gen).await;
                }
                return Err(err);
            }
        };
        // 普通委派登录只注册纯主控 V，不能误要求 H；独立重绑定及外部 H 重绑必须验证目标 Host。
        let require_rebind_host = rebind_confirmed && (!delegated || external_rebind_confirmed);
        let merged = if require_rebind_host {
            self.merge_cloud_devices_after_rebind(expected_gen, &cloud_resp)
                .await?
        } else {
            self.merge_cloud_devices(expected_gen, &cloud_resp).await?
        };
        if !merged {
            debug!("账号设备清单响应属于已过期会话代次，已丢弃");
            if force_rebind {
                return Err(nndesk_ui::i18n::t(
                    "desktop.account.session_switched_rebind_unconfirmed",
                )
                .to_owned());
            }
            return Ok(0);
        }
        if let Some((endpoint, name)) = deferred_host_name {
            if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
                debug!("账号设备清单对账前会话已切换，已丢弃旧代次本机回拉名称");
                return Ok(0);
            }
            let list_has_authoritative_name = cloud_resp.devices.iter().any(|device| {
                EndpointIdentity::parse(&device.endpoint_id).ok().as_ref() == Some(&endpoint)
                    && !device.name.trim().is_empty()
                    && !nndesk_application::is_placeholder_device_name(&device.name)
            });
            if !list_has_authoritative_name {
                let _ = self
                    .apply_server_pulled_host_name(&endpoint, &name, expected_gen)
                    .await;
            }
        }
        if !self.ensure_register_context(&scope, expected_gen, force_rebind)? {
            return Ok(0);
        }
        self.apply_effective_access_policy()?;
        Ok(cloud_resp
            .devices
            .iter()
            .filter(|item| !is_controller_device_view(item))
            .count())
    }

    /// 在每次 HTTP 与本地提交前复核注册上下文；显式重绑定的过期结果必须转为错误。
    fn ensure_register_context(
        &self,
        scope: &AccountScope,
        expected_gen: u64,
        force_rebind: bool,
    ) -> Result<bool, String> {
        match self.ensure_device_mutation_context(Some(scope), expected_gen) {
            Ok(()) => Ok(true),
            Err(err) if force_rebind => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// 仅在会话代次仍匹配且会话存在时写入解绑标记，并立即发布派生权限变化。
    pub(super) fn set_local_host_unbound_if_generation(
        &self,
        expected_gen: u64,
        unbound: bool,
    ) -> Result<(), String> {
        let changed = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen
                || guard.session.is_none()
                || guard.local_host_unbound == unbound
            {
                false
            } else {
                guard.local_host_unbound = unbound;
                true
            }
        };
        if changed {
            self.apply_effective_access_policy()?;
        }
        Ok(())
    }
}
