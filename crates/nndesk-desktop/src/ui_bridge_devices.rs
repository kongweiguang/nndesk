//! 主控制台本机节点状态、设备簿增删改、预设管理与会话聚焦/断开实现（`ui_bridge` 子模块）：
//! GPUI 主线程零阻塞乐观更新内存缓存并后台持久化，非 GUI 线程走有界 `await_off_gui`。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::{
    ControlMessage, RemotePowerAction, ShutdownDeadline, clean_peer_display_name_for_os,
    ports::{
        storage::DeviceRepository,
        transport::{DiscoveredLanPeer, RelayPolicy, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, AccountScope, Device, DeviceId, LocalDeviceProvenance, QuickLaunchPreset,
    WakeOnLanConfig,
};
use nndesk_ui::{
    DeviceActionContext, LocalNodeStatus,
    i18n::{t, tf},
};
use tracing::warn;

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::is_real_gui_thread,
};

/// 只在调用方给定的账号或本地投影中解析设备，绝不按当前会话二次改投同主键目标。
async fn resolve_device_in_scope(
    rt: &Arc<DesktopRuntime>,
    device_id: DeviceId,
    scope: Option<&AccountScope>,
) -> Result<Device, String> {
    if let Some(scope) = scope {
        rt.device_repo
            .get_account_device(scope, device_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| t("desktop.device.not_found").to_owned())
    } else {
        // 本地操作同样只认可见本地投影；旧弹窗或直接传入的隐藏账号行主键不得成为写入入口。
        rt.device_repo
            .list_local_devices()
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|device| device.id == device_id)
            .ok_or_else(|| t("desktop.device.not_found").to_owned())
    }
}

/// 在操作入口一次性捕获身份三态、Scope 与代次，再按该快照解析目标，绝不回退隐藏账号行。
pub(super) async fn resolve_device_for_action(
    rt: &Arc<DesktopRuntime>,
    device_id: DeviceId,
) -> Result<(Device, Option<AccountScope>, u64), String> {
    let (scope, generation) = rt.account_sync.device_mutation_context()?;
    let device = resolve_device_in_scope(rt, device_id, scope.as_ref()).await?;
    Ok((device, scope, generation))
}

/// 按弹窗打开时的完整上下文解析目标；写锁内再次调用可拒绝已经失效的会话。
async fn resolve_device_for_action_with_context(
    rt: &Arc<DesktopRuntime>,
    device_id: DeviceId,
    expected: &DeviceActionContext,
) -> Result<(Device, Option<AccountScope>, u64), String> {
    let (current_scope, generation) = rt.account_sync.device_mutation_context()?;
    if generation != expected.session_generation
        || current_scope.as_ref() != expected.account_scope.as_ref()
        || expected.signed_in != current_scope.is_some()
    {
        return Err(t("desktop.device.session_switched_reopen").to_owned());
    }
    let device = resolve_device_in_scope(rt, device_id, expected.account_scope.as_ref()).await?;
    Ok((device, expected.account_scope.clone(), generation))
}

impl DesktopUiBridge {
    /// 读取设备列表（自动剔除本机自身节点）：GPUI 主线程 0ms 返回缓存并触发后台刷新，
    /// 非 GUI 线程走有界静默查询，只更新作用域缓存而不投递 UI 窗口命令，避免污染调用方的命令顺序。
    pub(super) fn devices_impl(&self) -> Vec<Device> {
        if is_real_gui_thread() {
            self.runtime.trigger_background_devices_refresh();
            return self.runtime.cached_devices();
        }
        let rt = Arc::clone(&self.runtime);
        if let Ok(fresh) = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(5),
            async move { rt.load_devices_and_update_cache().await },
        ) {
            return fresh;
        }
        self.runtime.cached_devices()
    }

    /// 读取局域网 mDNS 发现节点列表，过滤掉与本机（桌面 `V` 或委派系统服务 `H`）相同的网卡反射广播并清洗占位设备名。
    pub(super) fn discovered_lan_peers_impl(&self) -> Vec<DiscoveredLanPeer> {
        self.runtime
            .lan_discovery
            .as_ref()
            .map(|mdns| {
                mdns.discovered_peers_at(Instant::now())
                    .into_iter()
                    .filter(|p| !self.runtime.is_local_self_endpoint(&p.endpoint_id))
                    .map(|mut p| {
                        p.device_name = clean_peer_display_name_for_os(&p.device_name, p.os);
                        p
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 构建本机 P2P 节点与中继连通状态摘要（0ms 纯内存快照；委派模式下透传系统服务 `H` 状态）。
    pub(super) fn local_node_status_impl(&self) -> LocalNodeStatus {
        if let Some(ref svc) = self.runtime.service_host {
            let snap = svc.snapshot();
            let endpoint_id = snap.endpoint_id;
            let scm = self.host_service_status_impl();
            // 先于 `svc.is_online()` 校验 SCM 真实状态，避免服务被外部停止或卸载后仍残留陈旧在线提示。
            let scm_unavailable = scm.supported
                && (!scm.installed || scm.stopping || (!scm.running && !scm.starting));
            if scm_unavailable || !svc.is_online() {
                let (path_summary, detail_prefix) = if scm.supported && !scm.installed {
                    (
                        t("desktop.node.service_not_installed"),
                        t("desktop.node.service_not_installed_detail"),
                    )
                } else if scm.supported && scm.stopping {
                    (
                        t("desktop.node.service_stopping"),
                        t("desktop.node.service_stopping_detail"),
                    )
                } else if scm.supported && !scm.running && !scm.starting {
                    (
                        t("desktop.node.service_stopped"),
                        t("desktop.node.service_stopped_detail"),
                    )
                } else {
                    (
                        t("desktop.node.service_connecting"),
                        t("desktop.node.service_connecting_detail"),
                    )
                };
                return LocalNodeStatus {
                    ready: false,
                    path_summary: path_summary.to_owned(),
                    detail_tooltip: tf(
                        "desktop.node.tooltip_with_endpoint",
                        &[
                            ("detail", detail_prefix),
                            ("endpoint_id", endpoint_id.as_str()),
                        ],
                    ),
                    endpoint_id,
                };
            }
            let policy = self.runtime.cached_settings().relay_policy;
            let (ready, path_summary, detail_tooltip) = match policy {
                RelayPolicy::Disabled => (
                    true,
                    t("desktop.node.service_ready_direct").to_owned(),
                    tf(
                        "desktop.node.service_ready_direct_detail",
                        &[("endpoint_id", endpoint_id.as_str())],
                    ),
                ),
                RelayPolicy::DefaultN0 => {
                    if snap.relay_connected {
                        let host = snap
                            .relay_url
                            .as_deref()
                            .unwrap_or_else(|| t("desktop.node.relay_default_n0"));
                        let addrs = snap.observed_public_addrs.to_string();
                        (
                            true,
                            t("desktop.node.service_ready_n0").to_owned(),
                            tf(
                                "desktop.node.service_ready_n0_detail",
                                &[
                                    ("host", host),
                                    ("addrs", &addrs),
                                    ("endpoint_id", endpoint_id.as_str()),
                                ],
                            ),
                        )
                    } else if let Some(err) = snap.relay_last_error {
                        (
                            false,
                            t("desktop.node.service_n0_disconnected").to_owned(),
                            tf(
                                "desktop.node.service_n0_disconnected_detail",
                                &[("error", &err), ("endpoint_id", endpoint_id.as_str())],
                            ),
                        )
                    } else {
                        (
                            true,
                            t("desktop.node.service_connecting_n0").to_owned(),
                            tf(
                                "desktop.node.service_connecting_n0_detail",
                                &[("endpoint_id", endpoint_id.as_str())],
                            ),
                        )
                    }
                }
                RelayPolicy::Custom(_) => {
                    if snap.relay_connected {
                        let host = snap
                            .relay_url
                            .as_deref()
                            .unwrap_or_else(|| t("desktop.node.relay_custom"));
                        let addrs = snap.observed_public_addrs.to_string();
                        (
                            true,
                            t("desktop.node.service_ready_custom").to_owned(),
                            tf(
                                "desktop.node.service_ready_custom_detail",
                                &[
                                    ("host", host),
                                    ("addrs", &addrs),
                                    ("endpoint_id", endpoint_id.as_str()),
                                ],
                            ),
                        )
                    } else if let Some(err) = snap.relay_last_error {
                        (
                            false,
                            t("desktop.node.service_custom_retrying").to_owned(),
                            tf(
                                "desktop.node.service_custom_retrying_detail",
                                &[("error", &err), ("endpoint_id", endpoint_id.as_str())],
                            ),
                        )
                    } else {
                        (
                            true,
                            t("desktop.node.service_connecting_custom").to_owned(),
                            tf(
                                "desktop.node.service_connecting_custom_detail",
                                &[("endpoint_id", endpoint_id.as_str())],
                            ),
                        )
                    }
                }
            };
            return LocalNodeStatus {
                ready,
                path_summary,
                detail_tooltip,
                endpoint_id,
            };
        }

        let endpoint_id = self.runtime.endpoint.local_endpoint_id();
        if self.runtime.endpoint.is_closed() {
            return LocalNodeStatus {
                ready: false,
                path_summary: t("desktop.node.p2p_offline").to_owned(),
                detail_tooltip: tf(
                    "desktop.node.local_endpoint_tooltip",
                    &[("endpoint_id", endpoint_id.as_str())],
                ),
                endpoint_id,
            };
        }

        let policy = self.runtime.endpoint.relay_policy();
        let relay = self.runtime.endpoint.relay_connection_snapshot();
        let (ready, path_summary, detail_tooltip) = match policy {
            RelayPolicy::Disabled => (
                true,
                t("desktop.node.p2p_ready_direct").to_owned(),
                tf(
                    "desktop.node.p2p_ready_direct_detail",
                    &[("endpoint_id", endpoint_id.as_str())],
                ),
            ),
            RelayPolicy::DefaultN0 => {
                if relay.connected {
                    let host = relay
                        .home_relay_url
                        .as_deref()
                        .unwrap_or_else(|| t("desktop.node.relay_default_n0"));
                    let addrs = relay.observed_public_addrs.to_string();
                    (
                        true,
                        t("desktop.node.p2p_ready_n0").to_owned(),
                        tf(
                            "desktop.node.p2p_ready_n0_detail",
                            &[
                                ("host", host),
                                ("addrs", &addrs),
                                ("endpoint_id", endpoint_id.as_str()),
                            ],
                        ),
                    )
                } else if let Some(err) = relay.last_error {
                    (
                        false,
                        t("desktop.node.p2p_n0_disconnected").to_owned(),
                        tf(
                            "desktop.node.p2p_n0_disconnected_detail",
                            &[("error", &err), ("endpoint_id", endpoint_id.as_str())],
                        ),
                    )
                } else {
                    (
                        false,
                        t("desktop.node.p2p_connecting_n0").to_owned(),
                        tf(
                            "desktop.node.p2p_connecting_n0_detail",
                            &[("endpoint_id", endpoint_id.as_str())],
                        ),
                    )
                }
            }
            RelayPolicy::Custom(_) => {
                if relay.connected {
                    let host = relay
                        .home_relay_url
                        .as_deref()
                        .unwrap_or_else(|| t("desktop.node.relay_custom"));
                    let addrs = relay.observed_public_addrs.to_string();
                    (
                        true,
                        t("desktop.node.p2p_ready_custom").to_owned(),
                        tf(
                            "desktop.node.p2p_ready_custom_detail",
                            &[
                                ("host", host),
                                ("addrs", &addrs),
                                ("endpoint_id", endpoint_id.as_str()),
                            ],
                        ),
                    )
                } else if let Some(err) = relay.last_error {
                    (
                        false,
                        t("desktop.node.p2p_custom_retrying").to_owned(),
                        tf(
                            "desktop.node.p2p_custom_retrying_detail",
                            &[("error", &err), ("endpoint_id", endpoint_id.as_str())],
                        ),
                    )
                } else {
                    (
                        false,
                        t("desktop.node.p2p_connecting_custom").to_owned(),
                        tf(
                            "desktop.node.p2p_connecting_custom_detail",
                            &[("endpoint_id", endpoint_id.as_str())],
                        ),
                    )
                }
            }
        };

        LocalNodeStatus {
            ready,
            path_summary,
            detail_tooltip,
            endpoint_id,
        }
    }

    /// 发送局域网 WoL 幻数据包唤醒目标设备；仅在后台执行器运行并返回真实发送错误。
    pub(super) fn wake_device_impl(&self, device_id: DeviceId) -> Result<(), String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.wake_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(5),
            async move {
                let (device, _, _) = resolve_device_for_action(&rt, device_id).await?;
                let wol = device
                    .wol
                    .as_ref()
                    .ok_or_else(|| t("desktop.device.wol_mac_missing").to_owned())?;
                rt.directory.wake_wol(wol).await.map_err(|e| e.to_string())
            },
        )
    }

    /// 重命名设备：账号设备从账号投影解析并等待服务端 PATCH 确认；本地设备走目录更新并标记本地来源。
    pub(super) fn rename_device_impl(
        &self,
        device_id: DeviceId,
        new_name: String,
        context: DeviceActionContext,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.rename_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let (device, scope, generation) =
                    resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                let endpoint = device.endpoint_id.clone();
                let updated = if let Some(scope) = scope {
                    rt.account_sync
                        .rename_synced_device_for_scope(&endpoint, new_name, &scope, generation)
                        .await?
                } else {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) =
                        resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                    rt.account_sync.ensure_device_mutation_context(
                        context.account_scope.as_ref(),
                        context.session_generation,
                    )?;
                    let updated = rt
                        .directory
                        .rename_device(current.id, new_name)
                        .await
                        .map_err(|e| e.to_string())?;
                    let _ = rt
                        .device_repo
                        .set_device_provenance(current.id, LocalDeviceProvenance::ExplicitLocal)
                        .await;
                    rt.bump_devices_data_version();
                    updated
                };
                rt.refresh_devices_cache_from_source().await?;
                Ok(updated)
            },
        )
    }

    /// 切换设备收藏：账号设备仅按账号投影值 PATCH `favorite`；本地收藏标记显式本地来源。
    pub(super) fn toggle_favorite_impl(&self, device_id: DeviceId) -> Result<Device, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.favorite_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let (device, scope, generation) = resolve_device_for_action(&rt, device_id).await?;
                let updated = if let Some(scope) = scope {
                    rt.account_sync
                        .toggle_synced_device_favorite_for_scope(
                            &device.endpoint_id,
                            &scope,
                            generation,
                        )
                        .await?
                } else {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) = resolve_device_for_action(&rt, device_id).await?;
                    rt.account_sync
                        .ensure_device_mutation_context(None, generation)?;
                    let updated = rt
                        .directory
                        .set_favorite(current.id, !current.favorite)
                        .await
                        .map_err(|e| e.to_string())?;
                    let _ = rt
                        .device_repo
                        .set_device_provenance(current.id, LocalDeviceProvenance::ExplicitLocal)
                        .await;
                    rt.bump_devices_data_version();
                    updated
                };
                rt.refresh_devices_cache_from_source().await?;
                Ok(updated)
            },
        )
    }

    /// 删除设备：账号设备只按账号投影解析并等待服务端 DELETE；本地设备直接删本地记录。
    pub(super) fn remove_device_impl(
        &self,
        device_id: DeviceId,
        context: DeviceActionContext,
    ) -> Result<(), String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.delete_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let (device, scope, generation) =
                    resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                if let Some(scope) = scope {
                    rt.account_sync
                        .delete_synced_device_for_scope(&device.endpoint_id, &scope, generation)
                        .await?;
                } else {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) =
                        resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                    rt.account_sync.ensure_device_mutation_context(
                        context.account_scope.as_ref(),
                        context.session_generation,
                    )?;
                    rt.directory
                        .delete_device(current.id)
                        .await
                        .map_err(|e| e.to_string())?;
                    rt.bump_devices_data_version();
                }
                let deleted_id = device.id;
                let deleted_ep = device.endpoint_id.clone();
                let deleted_rule_ids = rt.remove_port_forward_rules_for_device(deleted_id);
                if let Err(err) = rt
                    .peer_credentials
                    .delete_unattended_password(&deleted_ep)
                    .await
                {
                    warn!(%deleted_id, "删除设备后清理已存无人值守密码失败：{err}");
                }
                let prefs = Arc::clone(&rt.prefs);
                let deleted_ep_for_prefs = deleted_ep.clone();
                if let Err(err) = tokio::task::spawn_blocking(move || {
                    let bounds_res = prefs.remove_session_window_sizes_for_device(deleted_id);
                    let media_res =
                        prefs.remove_session_device_prefs(deleted_id, Some(&deleted_ep_for_prefs));
                    let pf_res =
                        prefs.remove_port_forward_rules_for_device(deleted_id, &deleted_rule_ids);
                    bounds_res.and(media_res).and(pf_res)
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|res| res)
                {
                    warn!(%deleted_id, "删除设备后清理记忆偏好与端口映射规则失败：{err}");
                }
                rt.refresh_devices_cache_from_source().await?;
                Ok(())
            },
        )
    }

    /// 配置或清除设备 WoL：账号设备通过服务端 PATCH 确认并更新关联，本地设备更新本地资料。
    pub(super) fn configure_device_wol_impl(
        &self,
        device_id: DeviceId,
        wol: Option<WakeOnLanConfig>,
        context: DeviceActionContext,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.wol_config_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(8),
            async move {
                let (device, scope, generation) =
                    resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                let updated = if let Some(scope) = scope {
                    rt.account_sync
                        .configure_synced_device_wol_for_scope(
                            &device.endpoint_id,
                            wol,
                            &scope,
                            generation,
                        )
                        .await?
                } else {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) =
                        resolve_device_for_action_with_context(&rt, device_id, &context).await?;
                    rt.account_sync.ensure_device_mutation_context(
                        context.account_scope.as_ref(),
                        context.session_generation,
                    )?;
                    let updated = rt
                        .directory
                        .configure_wol(current.id, wol)
                        .await
                        .map_err(|e| e.to_string())?;
                    let _ = rt
                        .device_repo
                        .set_device_provenance(current.id, LocalDeviceProvenance::ExplicitLocal)
                        .await;
                    rt.bump_devices_data_version();
                    updated
                };
                rt.refresh_devices_cache_from_source().await?;
                Ok(updated)
            },
        )
    }

    /// 显式重新绑定本机主机；委派模式通过系统服务会话 IPC 传递一次性授权。
    pub(super) fn rebind_local_host_impl(&self) -> Result<(), String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.rebind_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        // 必须严格大于系统服务 IPC 的 15s 重绑定预算，避免桌面端先于服务端真实确认超时。
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(20),
            async move { rt.account_sync.rebind_local_host().await },
        )
    }

    /// 新增或更新设备快捷启动预设。
    pub(super) fn upsert_preset_impl(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.preset_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                let (_, scope, generation) = resolve_device_for_action(&rt, device_id).await?;
                let updated = {
                    let _guards = rt.account_sync.lock_local_device_mutation().await;
                    let (current, _, _) = resolve_device_for_action(&rt, device_id).await?;
                    rt.account_sync
                        .ensure_device_mutation_context(scope.as_ref(), generation)?;
                    rt.directory
                        .upsert_quick_launch_preset(current.id, preset)
                        .await
                        .map_err(|e| e.to_string())?
                };
                rt.bump_devices_data_version();
                rt.refresh_devices_cache_from_source().await?;
                Ok(updated)
            },
        )
    }

    /// 向已连接设备的远端会话发送电源或安全组合键指令。
    pub(super) fn send_power_action_impl(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String> {
        let session = self
            .runtime
            .find_viewer_session_for_effective_device(device_id)
            .ok_or_else(|| t("desktop.device.power_requires_session").to_owned())?;
        if session.snapshot().access_mode == AccessMode::ViewOnly {
            return Err(t("desktop.device.power_forbidden_view_only").to_owned());
        }
        let transport = session
            .active_transport()
            .ok_or_else(|| t("desktop.device.session_not_connected").to_owned())?;
        self.runtime.runtime_handle.spawn(async move {
            if let Err(err) = transport
                .send_control(&ControlMessage::PowerAction(action))
                .await
            {
                warn!("异步下发远端电源指令失败：{err}");
            }
        });
        Ok(())
    }

    /// 激活前置目标设备的活跃远控窗口。
    pub(super) fn focus_device_session_impl(&self, device_id: DeviceId) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        let session = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep)
            .into_iter()
            .last()
            .ok_or_else(|| t("desktop.device.active_window_not_found").to_owned())?;
        let _ = self
            .runtime
            .window_command_sender()
            .send(WindowCommand::FocusSessionWindow {
                session_id: session.session_id(),
            });
        Ok(())
    }

    /// 断开并关闭目标设备的全部远控窗口及缓存的免视频轻量 Plane 0+3 连接。
    pub(super) fn disconnect_device_sessions_impl(
        &self,
        device_id: DeviceId,
    ) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        let sessions = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep);
        let evicted_lightweight = self
            .runtime
            .force_evict_file_transport_for_device(device_id);
        if sessions.is_empty() && evicted_lightweight == 0 {
            return Err(t("desktop.device.no_active_sessions").to_owned());
        }
        let tx = self.runtime.window_command_sender();
        for session in sessions {
            let sid = session.session_id();
            self.runtime.remove_viewer_session(sid);
            let _ = tx.send(WindowCommand::CloseSessionWindow { session_id: sid });
            self.runtime.runtime_handle.spawn(async move {
                let _ = session
                    .disconnect_and_stop(
                        t("desktop.device.disconnect_reason_console"),
                        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                    )
                    .await;
            });
        }
        Ok(())
    }

    /// 零阻塞判断指定设备是否为本地显式保存的跨网/外部设备（不属当前账号同步范围）。
    pub(super) fn is_explicit_local_device_impl(&self, device_id: &DeviceId) -> bool {
        let Some(dev) = self.runtime.resolve_device_record(*device_id) else {
            return false;
        };
        if dev.discovery_source == nndesk_domain::DeviceDiscoverySource::LanMdns {
            return false;
        }
        let account_state = self.runtime.account_sync.account_identity_state();
        match account_state {
            crate::account_sync::AccountIdentityState::SignedOut { .. } => true,
            crate::account_sync::AccountIdentityState::PendingIdentity { .. } => false,
            crate::account_sync::AccountIdentityState::Confirmed { .. } => {
                let guard = self
                    .runtime
                    .account_sync
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                !guard.synced_endpoints.contains(&dev.endpoint_id)
            }
        }
    }

    /// 零阻塞查询指定设备是否在 `SecretVault` 内存存在性缓存中存有记忆密码。
    pub(super) fn has_saved_peer_password_impl(&self, device_id: &DeviceId) -> bool {
        let Some(dev) = self.runtime.resolve_device_record(*device_id) else {
            return false;
        };
        self.runtime
            .peer_credentials
            .has_saved_password_cached(&dev.endpoint_id)
    }

    /// 清除指定设备在 `SecretVault` 中保存的无人值守访问密码并即时刷新控制台快照。
    pub(super) fn clear_saved_peer_password_impl(&self, device_id: DeviceId) -> Result<(), String> {
        if is_real_gui_thread() {
            return Err(t("desktop.device.delete_requires_background").to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                let dev = rt
                    .resolve_device_record(device_id)
                    .ok_or_else(|| t("desktop.device.not_found").to_owned())?;
                rt.peer_credentials
                    .delete_unattended_password(&dev.endpoint_id)
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
                Ok(())
            },
        )
    }
}
