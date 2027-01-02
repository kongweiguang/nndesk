//! 30s 周期心跳与设备/主控白名单后台拉取任务（`account_sync::tasks` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::ports::transport::TransportEndpoint;
use nndesk_infrastructure::cloud::is_device_unbound_error;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::super::{AccountSyncManager, HEARTBEAT_INTERVAL};
use crate::server_client::HeartbeatDeviceRequest;

impl AccountSyncManager {
    /// 重启 30s 周期心跳与设备/主控白名单拉取任务，先取消旧任务防重复并发。
    pub(in crate::account_sync) async fn restart_heartbeat_task(self: &Arc<Self>) {
        let next_cancel = CancellationToken::new();
        {
            let mut guard = self.heartbeat_cancel.lock().await;
            if let Some(old) = guard.replace(next_cancel.clone()) {
                old.cancel();
            }
        }

        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = next_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let expected_gen = {
                            let guard = mgr
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            if guard.session.is_none() {
                                break;
                            }
                            mgr.session_generation.load(Ordering::SeqCst)
                        };
                        // 心跳与手动同步共用身份恢复 helper；已确认时仅读内存，待确认离线则留待下轮重试。
                        if let Err(err) = mgr.ensure_account_identity(expected_gen).await {
                            if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                                break;
                            }
                            debug!("心跳身份确认暂未完成，保留会话并下轮重试：{err}");
                            continue;
                        }
                        let (sess, local_unbound) = {
                            let guard = mgr.state.lock().unwrap_or_else(|p| p.into_inner());
                            let Some(sess) = guard.session.clone() else {
                                break;
                            };
                            (sess, guard.local_host_unbound)
                        };
                        let local_id = mgr.endpoint.local_endpoint_id();
                        let local_addr = mgr.endpoint.local_peer_address().ok();
                        // 已解绑主机不得再自动心跳或重注册，但仍拉取设备列表以保留账号可见性。
                        if !local_unbound {
                            let hb_req = HeartbeatDeviceRequest {
                                endpoint_id: local_id.as_str().to_owned(),
                                relay_url: local_addr
                                    .as_ref()
                                    .and_then(|a| a.relay_url.clone())
                                    .or_else(|| sess.relay_url.clone()),
                                direct_addrs: local_addr
                                    .map(|a| a.direct_addrs)
                                    .unwrap_or_default(),
                            };
                            match mgr
                                .api
                                .heartbeat_device(&sess.server_url, &sess.token, &hb_req)
                                .await
                            {
                                Ok(_) => {}
                                Err(err) if err.contains("unauthorized") => {
                                    warn!("30s 心跳检测到账号会话令牌已失效，自动切回未登录态：{err}");
                                    if let Err(clear_err) = mgr
                                        .clear_local_session_if_generation(expected_gen)
                                        .await
                                    {
                                        warn!("心跳失效会话清理本地凭据失败：{clear_err}");
                                    }
                                    break;
                                }
                                Err(err) if is_device_unbound_error(&err) => {
                                    warn!("30s 心跳发现本机主机已被账号解绑，停止自动重绑：{err}");
                                    if let Err(policy_err) =
                                        mgr.set_local_host_unbound_if_generation(expected_gen, true)
                                    {
                                        warn!("解绑后立即撤销动态信任失败：{policy_err}");
                                    }
                                }
                                Err(err) if err.contains("not_found") => {
                                    let _ = mgr.register_local_and_sync_with_rebind(false).await;
                                    continue;
                                }
                                Err(err) => {
                                    debug!("自建服务器 30s 心跳上报失败：{err}");
                                    continue;
                                }
                            }
                        }
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            debug!("心跳成功响应到达时账号会话已切换，停止旧心跳循环");
                            break;
                        }

                        let _sync_guard = mgr.lock_sync().await;
                        if mgr.session_generation.load(Ordering::SeqCst) != expected_gen {
                            break;
                        }
                        match mgr
                            .api
                            .list_devices_full(&sess.server_url, &sess.token)
                            .await
                        {
                            Ok(cloud_resp) => {
                                if matches!(
                                    mgr.merge_cloud_devices(expected_gen, &cloud_resp).await,
                                    Ok(true)
                                ) && let Err(err) = mgr.apply_effective_access_policy()
                                {
                                    warn!("心跳同步后发布有效访问策略失败：{err}");
                                }
                            }
                            Err(err) if err.contains("unauthorized") => {
                                warn!("心跳设备同步检测到账号令牌失效，自动切回未登录态：{err}");
                                drop(_sync_guard);
                                if let Err(clear_err) = mgr
                                    .clear_local_session_if_generation(expected_gen)
                                    .await
                                {
                                    warn!("心跳失效会话清理本地凭据失败：{clear_err}");
                                }
                                break;
                            }
                            Err(err) => {
                                debug!("心跳拉取账号设备清单失败：{err}");
                            }
                        }
                    }
                }
            }
        });
    }
}
