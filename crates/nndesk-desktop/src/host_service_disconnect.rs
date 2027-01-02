//! 桌面内嵌被控端入站会话快照与主动断开实现（拆离自 `host_service_controllers.rs`）。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc, time::Duration};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, ControlMessage, ShutdownDeadline, clean_peer_display_name_for_os,
    ports::transport::PeerTransport,
};
use nndesk_domain::SessionId;
use nndesk_transport::IrohPeerTransport;
use nndesk_ui::IncomingControllerSession;

use super::HostRuntimeService;

impl HostRuntimeService {
    /// 读取当前所有活跃桌面远控/观看入站会话只读快照（排除免视频轻量连接与已发起踢出的会话，按 `accepted_at` 升序排列）。
    pub fn incoming_controller_snapshots(&self) -> Vec<IncomingControllerSession> {
        let now = Utc::now();
        let disconnecting: HashSet<SessionId> = self
            .disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut records: Vec<_> = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .filter(|rec| {
                is_incoming_desktop_session(rec) && !disconnecting.contains(&rec.session_id)
            })
            .collect();
        records.sort_by_key(|rec| rec.accepted_at);
        records
            .into_iter()
            .map(|record| {
                let connected_secs = now
                    .signed_duration_since(record.accepted_at)
                    .num_seconds()
                    .max(0) as u64;
                IncomingControllerSession {
                    session_id: record.session_id,
                    peer_endpoint: record.peer_endpoint.clone(),
                    client_name: clean_peer_display_name_for_os(
                        &record.client_name,
                        record.client_os,
                    ),
                    client_os: record.client_os,
                    access_mode: record.granted_mode,
                    same_account: record.auth_method == AuthMethod::TrustedPeerKey,
                    connected_secs,
                }
            })
            .collect()
    }

    /// 主动断开单个正在远控本机的入站会话，停掉其采集编码管线并按需释放防休眠。
    pub async fn disconnect_incoming_session(
        &self,
        session_id: SessionId,
        reason: &str,
    ) -> Result<bool, AppError> {
        let requested_session_id = session_id;
        let session_id = self
            .deps
            .orchestrator
            .revoke_standalone_session(session_id)
            .await
            .unwrap_or(session_id);
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session_id);
        let peer_opt: Option<Arc<IrohPeerTransport>> = {
            let guard = self.active_sessions.lock().await;
            guard
                .get(&session_id)
                .map(|s| Arc::clone(s.peer()))
                .or_else(|| {
                    self.starting_peers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&session_id)
                        .cloned()
                })
        };
        if let Some(peer) = peer_opt {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                peer.send_control(&ControlMessage::SessionClosing {
                    reason: reason.to_owned(),
                }),
            )
            .await;
        }
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let orch_res = self
            .deps
            .orchestrator
            .revoke_session(session_id, reason, deadline)
            .await;
        let pump_removed = self.reclaim_session(session_id).await;
        if requested_session_id != session_id {
            self.reclaim_session(requested_session_id).await;
        }
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&requested_session_id);
        let orch_removed = orch_res?;
        if orch_removed && !pump_removed {
            self.notify_sessions_changed();
        }
        Ok(orch_removed || pump_removed)
    }

    /// 主动断开全部正在远控本机的桌面入站会话，返回成功踢出的会话数量。
    pub async fn disconnect_all_incoming_sessions(&self, reason: &str) -> Result<usize, AppError> {
        let ids: Vec<SessionId> = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .filter(is_incoming_desktop_session)
            .map(|record| record.session_id)
            .collect();
        let (count, errors) =
            run_disconnect_all_sessions(ids, &self.disconnecting_ids, |session_id| {
                self.disconnect_incoming_session(session_id, reason)
            })
            .await;
        if count > 0 || !errors.is_empty() {
            self.notify_sessions_changed();
        }
        if !errors.is_empty() {
            return Err(AppError::Internal(format!(
                "断开全部入站远控连接失败：{}",
                errors.join("；")
            )));
        }
        Ok(count)
    }
}

/// 桌面视频或独占交互槽的独立应用会话都视为入站远控，统一用于标记、快照与全量断开。
pub(super) fn is_incoming_desktop_session(record: &nndesk_application::HostSessionRecord) -> bool {
    record.owns_interactive_slot()
}

/// 离开作用域（含取消或异常）时统一清除乐观断开标记，避免任何会话永久卡在断开中。
struct DisconnectingIdsGuard<'a> {
    ids: &'a std::sync::Mutex<HashSet<SessionId>>,
    pending: Vec<SessionId>,
}

impl Drop for DisconnectingIdsGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self
            .ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for session_id in &self.pending {
            guard.remove(session_id);
        }
    }
}

/// 先标记全部目标，再逐个尝试断开并收集所有失败，最后清除每个目标的乐观断开标记。
async fn run_disconnect_all_sessions<F, Fut>(
    ids: Vec<SessionId>,
    disconnecting_ids: &std::sync::Mutex<HashSet<SessionId>>,
    mut disconnect_one: F,
) -> (usize, Vec<String>)
where
    F: FnMut(SessionId) -> Fut,
    Fut: std::future::Future<Output = Result<bool, AppError>>,
{
    let cleanup = {
        let mut guard = disconnecting_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.extend(ids.iter().copied());
        DisconnectingIdsGuard {
            ids: disconnecting_ids,
            pending: ids.clone(),
        }
    };

    let mut count = 0;
    let mut errors = Vec::new();
    for &session_id in &ids {
        match disconnect_one(session_id).await {
            Ok(true) => count += 1,
            Ok(false) => {}
            Err(error) => errors.push(error.to_string()),
        }
    }

    drop(cleanup);
    (count, errors)
}

#[cfg(test)]
#[path = "../tests/units/host_service_controller_disconnect.rs"]
mod tests;
