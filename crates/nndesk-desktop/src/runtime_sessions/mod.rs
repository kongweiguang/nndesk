//! 主控端会话注册表、具象 `IrohPeerTransport` 捕获端点包装器与优雅停机回收（`DesktopRuntime` 子模块入口）。
//!
//! @author kongweiguang

mod launch;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, ApplicationTaskExecutor, ShutdownDeadline,
    ports::{
        media::VirtualDisplayPort,
        transport::{LanDiscovery, PeerAddress, PeerTransport, RelayPolicy, TransportEndpoint},
    },
};
use nndesk_client_runtime::DirectViewerEndpoint;
use nndesk_domain::{DeviceId, EndpointIdentity, SessionId};
use nndesk_transport::PeerConnectOptions;
use tracing::warn;

use super::{CachedFileTransport, DesktopRuntime};
use crate::{
    shared_peer::{SelfLoopbackPeerTransport, SharedPeerTransport, generate_pin_entropy},
    viewer_session::LiveViewerSession,
};

/// 组合根过渡桥接：`ViewerSessionOrchestrator` 尚未切换 `PeerConn` 枚举前，
/// 通过显式持有的 `Arc<DirectViewerEndpoint>` 执行拨号（彻底移除指针偷渡槽位 hack）。
pub(super) struct OrchestratorEndpointBridge(pub(super) Arc<DirectViewerEndpoint>);

#[async_trait::async_trait]
impl TransportEndpoint for OrchestratorEndpointBridge {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.0.local_endpoint_id()
    }

    fn local_direct_addrs(&self) -> Vec<String> {
        self.0.local_direct_addrs()
    }

    async fn apply_relay_policy(&self, policy: RelayPolicy) -> Result<(), AppError> {
        self.0.endpoint().apply_relay_policy(policy).await
    }

    /// 委托 `DirectViewerEndpoint` 拨号并显式记录实际使用的中继约束。
    async fn connect(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        if self.0.should_use_self_loopback(&target) {
            let (loopback_transport, peer) =
                SelfLoopbackPeerTransport::connect_to_local(self.0.endpoint(), target, deadline)
                    .await?;
            self.0.record_peer(peer, false);
            return Ok(Box::new(loopback_transport));
        }
        let outcome = self.0.dial_remote(target, deadline).await?;
        let _ = PeerConnectOptions::new(outcome.forced_relay_applied);
        Ok(Box::new(SharedPeerTransport::new(outcome.peer)))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        self.0.endpoint().accept().await
    }

    async fn shutdown(&self, deadline: Instant) -> Result<(), AppError> {
        self.0.endpoint().shutdown(deadline).await
    }
}

impl DesktopRuntime {
    /// 按 `SessionId` 精确查找活跃主控端会话（支持一次性远程协助无 `device_id` 场景零串台定位）。
    pub fn find_viewer_session_by_id(
        &self,
        session_id: SessionId,
    ) -> Option<Arc<LiveViewerSession>> {
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|s| s.session_id() == session_id && !s.snapshot().phase.is_terminal())
            .cloned()
    }

    /// 按对端 `EndpointIdentity` 字符串查找最新一条处于非终态且具备活跃传输的主控端会话句柄。
    pub fn find_viewer_session_by_endpoint(
        &self,
        endpoint: &str,
    ) -> Option<Arc<LiveViewerSession>> {
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|s| {
                let snap = s.snapshot();
                snap.target_endpoint.as_str() == endpoint
                    && !snap.phase.is_terminal()
                    && s.active_transport().is_some()
            })
            .cloned()
    }

    /// 按有效 `DeviceId`（含一次性远程协助映射的 `DeviceId(session_id.0)`）优先定位活跃主控会话。
    pub fn find_viewer_session_for_effective_device(
        &self,
        device_id: DeviceId,
    ) -> Option<Arc<LiveViewerSession>> {
        let ep_hint = self
            .cached_devices()
            .into_iter()
            .find(|d| d.id == device_id)
            .map(|d| d.endpoint_id.as_str().to_owned())
            .unwrap_or_default();
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|s| {
                let snap = s.snapshot();
                !snap.phase.is_terminal()
                    && s.active_transport().is_some()
                    && (s.effective_device_id() == device_id
                        || s.device_id() == Some(device_id)
                        || (!ep_hint.is_empty() && snap.target_endpoint.as_str() == ep_hint))
            })
            .cloned()
    }

    /// 返回匹配指定设备主键或对端 `EndpointIdentity` 的全部非终态活跃主控会话。
    pub fn active_sessions_for_device(
        &self,
        device_id: DeviceId,
        endpoint: &str,
    ) -> Vec<Arc<LiveViewerSession>> {
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|s| {
                let snap = s.snapshot();
                !snap.phase.is_terminal()
                    && (s.effective_device_id() == device_id
                        || s.device_id() == Some(device_id)
                        || (!endpoint.is_empty() && snap.target_endpoint.as_str() == endpoint))
            })
            .cloned()
            .collect()
    }

    /// 按会话主键从注册表摘除已关闭的主控端会话。
    pub fn remove_viewer_session(&self, session_id: SessionId) -> bool {
        let mut guard = self
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let before = guard.len();
        guard.retain(|s| s.session_id() != session_id);
        guard.len() != before
    }

    /// 返回当前注册表中登记的主控端会话数量。
    pub fn viewer_session_count(&self) -> usize {
        self.viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 立即唤醒全部非终态活跃主控会话窗口（主窗与独立副屏窗），用于端口映射徽章等跨窗状态 0ms 刷新。
    pub fn notify_all_session_windows(&self) {
        let sessions: Vec<Arc<LiveViewerSession>> = self
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|s| !s.snapshot().phase.is_terminal())
            .cloned()
            .collect();
        for session in sessions {
            session.notify_all_session_windows();
        }
    }

    /// 返回当前有效的 6 位临时访问 PIN；委派模式直接 0ms 读取系统服务缓存快照，单进程模式自动续签。
    pub fn temporary_pin(&self) -> String {
        if let Some(ref svc) = self.service_host {
            return svc.temporary_pin();
        }
        if let Ok(entropy) = generate_pin_entropy()
            && let Ok(pin) = self
                .host_orchestrator
                .ensure_fresh_temporary_pin(entropy, Utc::now())
        {
            let code = pin.code().to_owned();
            *self.current_pin.lock().unwrap_or_else(|p| p.into_inner()) = code.clone();
            return code;
        }
        self.current_pin
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 刷新 6 位临时访问 PIN。
    pub fn rotate_pin(&self) -> Result<String, AppError> {
        let pin = self
            .host_orchestrator
            .rotate_temporary_pin_with_policy(generate_pin_entropy()?, Utc::now())?;
        let code = pin.code().to_owned();
        *self.current_pin.lock().unwrap_or_else(|p| p.into_inner()) = code.clone();
        Ok(code)
    }

    /// 按统一绝对 `ShutdownDeadline` 有界回收所有主控会话、缓存通道、终端池、端口映射、被控宿主服务与传输层。
    /// 退出前先有界排空待写设置队列，确保末尾设置同步仍可借助 `service_host` 完成下发。
    pub async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let drain_budget = deadline.remaining().min(Duration::from_secs(3));
        if tokio::time::timeout(drain_budget, self.wait_for_settings_saves_idle())
            .await
            .is_err()
        {
            warn!("停机时排空设置保存队列超时，可能存在未落盘设置");
        }
        self.pin_watchdog_cancel.cancel();
        if let Some(ref svc) = self.service_host {
            svc.shutdown();
        }
        self.update_manager.shutdown();
        self.account_sync.shutdown().await;
        self.port_forward_runtime.shutdown_all().await;
        self.prefs.reset_sleep_state();
        let _ = self.terminal_port.kill_all_sessions();
        let _ = self.audio_endpoint.restore_original_default_mic();
        let standalone: Vec<_> = self
            .standalone_sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        for session in &standalone {
            session.cancel();
        }
        for session in standalone {
            session.shutdown(deadline.as_instant()).await;
        }
        let cached_files: Vec<CachedFileTransport> = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in cached_files {
            entry.cancel.cancel();
            let _ = entry
                .transport
                .close("app exit", deadline.as_instant())
                .await;
        }
        let sessions = std::mem::take(
            &mut *self
                .viewer_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for session in sessions {
            let _ = session.disconnect_and_stop("app exit", deadline).await;
        }
        let _ = self.host_service.shutdown(deadline).await;
        if let Some(mdns) = &self.lan_discovery {
            let _ = mdns.stop_advertising().await;
        }
        let _ = self.endpoint.shutdown(deadline.as_instant()).await;
        let _ = self.virtual_display.restore_all();
        self.executor.shutdown(deadline).await
    }
}
