//! 账号云同步、快速启动远端应用与自更新桥接实现（`ui_bridge` 子模块）：
//! - GPUI 主线程不等待 I/O，应用编辑只发布已提交的设备快照；
//! - 在后台执行器或无头测试线程执行时通过 `sync_channel` 有界等待完成（全文件零 `block_on`）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_proto::{
    AccessMode, Device, DeviceDiscoverySource, DeviceId, QuickAppLaunchMode, QuickLaunchApp,
    RegistrationError,
};
use nndesk_session_core::{
    ControlMessage, InstalledAppDescriptor, ports::system::RemoteAppCatalogEntry,
};
use nndesk_ui::{AccountSessionSnapshot, ServerProbeResult, SessionLaunchRequest, i18n::t};
use tracing::warn;
use uuid::Uuid;

mod app_edit_wait;

use super::{DesktopUiBridge, await_off_gui, devices::resolve_device_for_action};
use crate::{runtime::WindowCommand, session_bridge::is_real_gui_thread};

/// 快速应用编辑在写入前准备的目标；新 mDNS 行必须先进入可取消边界才能持久化。
enum PreparedAppTarget {
    Existing(DeviceId),
    PersistLocal(Box<Device>),
}

impl DesktopUiBridge {
    pub(super) fn login_account_impl(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        let res = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move { sync.login(&url, &user, &pass).await },
        )?;
        self.runtime.trigger_background_devices_refresh();
        Ok(res)
    }

    pub(super) fn register_account_impl(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
        invite_code: Option<&str>,
    ) -> Result<AccountSessionSnapshot, RegistrationError> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        let invite = invite_code.map(str::to_owned);
        let res = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move { sync.register(&url, &user, &pass, invite.as_deref()).await },
        )?;
        self.runtime.trigger_background_devices_refresh();
        Ok(res)
    }

    pub(super) fn logout_account_impl(&self) -> Result<(), String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move { sync.logout().await },
        )
    }

    pub(super) fn sync_account_devices_impl(&self) -> Result<usize, String> {
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move {
                let count = rt.account_sync.sync_devices().await?;
                rt.refresh_devices_cache_from_source().await?;
                Ok(count)
            },
        )
    }

    pub(super) fn test_server_connection_impl(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move { sync.test_server_connection(&url).await },
        )
    }

    pub(super) fn probe_server_registration_policy_impl(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move { sync.probe_server_registration_policy(&url).await },
        )
    }

    /// 单选和多选共享认领与提交逻辑，避免 LAN 条目因缺少父行而消失。
    pub(super) fn upsert_quick_app_impl(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<Device, String> {
        self.batch_add_quick_apps(device_id, app.launch_mode, vec![app])
    }

    /// 没有该行时向调用者返回真实错误，不把缓存中的缺失当作删除成功。
    pub(super) fn remove_quick_app_impl(
        &self,
        device_id: DeviceId,
        app_id: Uuid,
    ) -> Result<Device, String> {
        self.persist_apps(device_id, async move |directory, id| {
            directory.remove_quick_launch_app(id, app_id).await
        })
    }

    /// 多选按一笔事务处理，非法参数在投递前同步返回，避免无效输入触发设备认领。
    pub fn batch_add_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, String> {
        for app in &apps {
            if app.launch_mode != mode
                || (mode == QuickAppLaunchMode::StandaloneApp
                    && app.app_id.as_deref().is_none_or(|id| id.trim().is_empty()))
            {
                return Err(t("desktop.apps.mode_mismatch_or_missing_id").to_owned());
            }
            app.validate().map_err(|err| err.to_string())?;
        }
        self.persist_apps(device_id, async move |directory, id| {
            directory.batch_add_quick_apps(id, apps).await
        })
    }

    /// 拖动只传目标模式及其有序行号，避免搬运旧设备快照。
    pub fn reorder_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        ordered_ids: Vec<Uuid>,
    ) -> Result<Device, String> {
        self.persist_apps(device_id, async move |directory, id| {
            directory.reorder_quick_apps(id, mode, &ordered_ids).await
        })
    }

    /// 页签切换单独提交，不依赖任何一页已有条目。
    pub fn set_device_last_app_tab(
        &self,
        device_id: DeviceId,
        tab: QuickAppLaunchMode,
    ) -> Result<(), String> {
        self.persist_apps(device_id, async move |directory, id| {
            directory.set_device_last_app_tab(id, tab).await
        })
        .map(|_| ())
    }

    /// 等待锁时允许取消，开始写入后等待实际结果，避免超时后仍悄悄提交。
    fn persist_apps<F, Fut>(&self, device_id: DeviceId, apply: F) -> Result<Device, String>
    where
        F: FnOnce(Arc<nndesk_session_core::DeviceDirectoryService>, DeviceId) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = Result<Device, nndesk_session_core::AppError>> + Send + 'static,
    {
        self.persist_apps_with_timeout(device_id, Duration::from_secs(12), apply)
    }

    /// 以短超时驱动真实编辑路径的确定性回归测试，生产入口仍固定使用 12 秒预算。
    #[doc(hidden)]
    pub fn persist_apps_with_timeout_for_test<F, Fut>(
        &self,
        device_id: DeviceId,
        timeout: Duration,
        apply: F,
    ) -> Result<Device, String>
    where
        F: FnOnce(Arc<nndesk_session_core::DeviceDirectoryService>, DeviceId) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = Result<Device, nndesk_session_core::AppError>> + Send + 'static,
    {
        self.persist_apps_with_timeout(device_id, timeout, apply)
    }

    /// 在锁等待、目标解析和身份复核之后才占用写入资格，确保首次 DB 写入前仍可取消。
    fn persist_apps_with_timeout<F, Fut>(
        &self,
        device_id: DeviceId,
        timeout: Duration,
        apply: F,
    ) -> Result<Device, String>
    where
        F: FnOnce(Arc<nndesk_session_core::DeviceDirectoryService>, DeviceId) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = Result<Device, nndesk_session_core::AppError>> + Send + 'static,
    {
        if is_real_gui_thread() {
            return Err(t("desktop.bridge.gui_thread_io_blocked").to_owned());
        }
        let (expected_scope, expected_gen) = self.runtime.account_sync.device_mutation_context()?;
        let discovered = self
            .runtime
            .resolve_device_record(device_id)
            .filter(|dev| dev.discovery_source == DeviceDiscoverySource::LanMdns);
        let rt = Arc::clone(&self.runtime);
        let work = move |state: Arc<std::sync::atomic::AtomicU8>| async move {
            let _guard = rt.app_edit_lock.lock().await;
            let _mutation_guards = rt.account_sync.lock_local_device_mutation().await;
            let target = match discovered {
                Some(_) if expected_scope.is_some() => {
                    let (visible, _, _) = resolve_device_for_action(&rt, device_id).await?;
                    PreparedAppTarget::Existing(visible.id)
                }
                Some(device) => {
                    rt.account_sync
                        .ensure_device_mutation_context(None, expected_gen)?;
                    PreparedAppTarget::PersistLocal(Box::new(device))
                }
                None => {
                    let (visible, _, _) = resolve_device_for_action(&rt, device_id).await?;
                    PreparedAppTarget::Existing(visible.id)
                }
            };
            rt.account_sync
                .ensure_device_mutation_context(expected_scope.as_ref(), expected_gen)?;
            // 新 mDNS 行在首次落盘前没有可解析的本地主键；其余目标此处已完成全部解析与校验。
            if !app_edit_wait::begin_edit(&state) {
                return Err(t("desktop.bridge.async_timeout").to_owned());
            }
            let id = match target {
                PreparedAppTarget::Existing(id) => id,
                PreparedAppTarget::PersistLocal(device) => {
                    let persisted_id = rt
                        .directory
                        .ensure_device_persisted(device.as_ref())
                        .await
                        .map_err(|err| err.to_string())?;
                    let (visible, _, _) = resolve_device_for_action(&rt, persisted_id).await?;
                    visible.id
                }
            };
            // 首次落盘后再次复核，避免持久化与业务 apply 之间发生会话切换。
            rt.account_sync
                .ensure_device_mutation_context(expected_scope.as_ref(), expected_gen)?;
            let updated = apply(rt.directory.clone(), id)
                .await
                .map_err(|err| err.to_string())?;
            let mut cache = rt
                .cached_devices
                .write()
                .unwrap_or_else(|err| err.into_inner());
            if let Some(entry) = cache
                .devices
                .iter_mut()
                .find(|entry| entry.endpoint_id == updated.endpoint_id)
            {
                entry.id = updated.id;
                entry.discovery_source = updated.discovery_source;
                entry.quick_apps.clone_from(&updated.quick_apps);
                entry.last_app_tab = updated.last_app_tab;
                entry.updated_at = updated.updated_at;
            } else {
                cache.devices.push(updated.clone());
            }
            Ok(updated)
        };
        app_edit_wait::wait_for_edit(&self.runtime.runtime_handle, timeout, work)
    }

    /// 旧界面继续使用基础描述符，底层仍优先请求增强目录。
    pub(super) fn list_remote_installed_apps_impl(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        Ok(self
            .list_remote_apps_v2(device_id)?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// 后台执行器负责建链和协议回退，GUI 仅可读取已发布的目录。
    pub fn list_remote_apps_v2(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        if is_real_gui_thread() {
            if let Some(session) = self
                .runtime
                .find_viewer_session_for_effective_device(device_id)
            {
                let cached = session.cached_apps_catalog_v2();
                if !cached.is_empty() {
                    return Ok(cached);
                }
            }
            let light_cached = self.runtime.cached_lightweight_apps_v2(device_id);
            if !light_cached.is_empty() {
                return Ok(light_cached);
            }
            return Err(t("desktop.apps.scan_installed_requires_background").to_owned());
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(28),
            async move { rt.query_apps_v2(device_id).await },
        )
    }

    /// 网络查询必须离开 GUI 线程，失败不能回退到普通应用目录。
    pub fn list_remote_standalone_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.apps.scan_standalone_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(28),
            async move { rt.query_standalone_apps(device_id).await },
        )
    }

    /// 设备级注册表串行复用连接，避免重复点击并发创建多个鉴权会话；
    /// 同一已验证对端的桌面远控与单应用连接按用途独立并存，由被控端输入归属协调器仲裁前台输入。
    pub fn launch_standalone_app(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<(), String> {
        if app.app_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
            return Err(t("desktop.apps.missing_stable_id").to_owned());
        }
        let mut sessions = self
            .runtime
            .standalone_sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(session) = sessions.get(&device_id) {
            return session.launch(app);
        }
        let session =
            crate::standalone_viewer::Session::start(Arc::clone(&self.runtime), device_id, app);
        sessions.insert(device_id, session);
        Ok(())
    }
    /// 图标属于可选资源，网络等待与批量缓存命中都只在后台执行。
    pub fn fetch_remote_app_icons(
        &self,
        device_id: DeviceId,
        paths: Vec<String>,
    ) -> Result<std::collections::HashMap<String, Vec<u8>>, String> {
        let runtime = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(28),
            async move { runtime.query_app_icons(device_id, paths).await },
        )
    }

    pub(super) fn launch_quick_app_impl(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        if let Some(session) = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep)
            .into_iter()
            .rev()
            .find(|s| {
                s.snapshot().access_mode == AccessMode::FullControl
                    && s.active_transport().is_some()
            })
            && let Some(transport) = session.active_transport()
        {
            let _ = self
                .runtime
                .window_command_sender()
                .send(WindowCommand::FocusSessionWindow {
                    session_id: session.session_id(),
                });
            self.runtime.runtime_handle.spawn(async move {
                if let Err(err) = transport
                    .send_control(&ControlMessage::LaunchRemoteApp {
                        name: app.name,
                        executable_path: app.executable_path,
                        args: app.args,
                    })
                    .await
                {
                    warn!("向活跃远控会话发送快速启动应用指令失败：{err}");
                }
            });
            return Ok(());
        }

        let device = self
            .runtime
            .resolve_device_record(device_id)
            .ok_or_else(|| t("desktop.apps.device_not_found_for_launch").to_owned())?;
        let request = SessionLaunchRequest {
            device_id: Some(device.id),
            target_input: device.endpoint_id.as_str().to_owned(),
            credential: None,
            access_mode: AccessMode::FullControl,
            profile: device.default_profile,
            preferred_display_id: None,
        };
        self.runtime
            .launch_viewer_session_with_app(request, Some(app))
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}
