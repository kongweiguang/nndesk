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
pub(super) async fn resolve_device_for_action_with_context(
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

}
