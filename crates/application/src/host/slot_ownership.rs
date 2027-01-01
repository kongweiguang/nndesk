//! 被控端交互槽位准入裁决、同账号显式接管与会话优雅退场。
//!
//! 根因设计说明：仅在同端点、同用途、同逻辑会话的新代次完成协商后原子换主；
//! 跨对端交互会话统一按 `TakeoverIntent` 与动态同账号信任边界裁决，杜绝隐式抢占。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::{EndpointIdentity, SessionId};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        control_router::reconcile_restored_displays,
        display_teardown::{CommitTopologyTransitionGuard, RestorePolicy},
        host_orchestrator::{ActiveHostSession, HostSessionOrchestrator, HostSessionRecord},
        virtual_display_registry::exclusive_snapshot,
    },
    ports::{media::VirtualDisplayHandle, transport::ConnectionPurpose},
};

/// 顶替旧会话时关闭可能已黑洞化的旧 QUIC 连接的最大等待预算，防止拖慢新连接握手。
const SUPERSEDED_TRANSPORT_CLOSE_BUDGET: Duration = Duration::from_millis(200);

/// 显式表达入站交互连接的接管意图，取代语义含糊的 `Option<bool>`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TakeoverIntent {
    /// 未请求接管，遇槽位占用直接返回冲突。
    #[default]
    None,
    /// 仅请求接管当前冲突槽位（不额外强制顶替同对端的桌面会话）。
    CheckOnly,
    /// 请求显式接管并允许同时顶替当前活跃的桌面视频会话。
    ForceReplaceDesktop,
}

impl TakeoverIntent {
    /// 返回本次请求是否携带显式接管意图。
    pub const fn is_requested(self) -> bool {
        !matches!(self, Self::None)
    }

    /// 返回是否允许同时强制顶替活跃桌面视频会话。
    pub const fn replaces_desktop(self) -> bool {
        matches!(self, Self::ForceReplaceDesktop)
    }
}

/// 槽位准入冲突详情：用于在拒绝非接管请求时向下游透传占用设备名、是否允许同账号显式接管以及错误类别。
#[derive(Clone, Debug)]
pub(crate) struct SlotAdmissionConflict {
    pub holder_name: String,
    pub takeover_allowed: bool,
    pub reason: String,
    pub permission_denied: bool,
}

impl SlotAdmissionConflict {
    pub(crate) fn into_app_error(self) -> AppError {
        if self.permission_denied {
            AppError::PermissionDenied(self.reason)
        } else {
            AppError::Conflict(self.reason)
        }
    }
}

/// 生成面向用户与日志的中文槽位冲突说明，避免把 Rust `Debug` 格式直接暴露给端上界面。
fn describe_session_conflict(active_kind: ConnectionPurpose) -> String {
    match active_kind {
        ConnectionPurpose::Desktop => "当前已有活跃的桌面远控会话占用交互槽位".to_owned(),
        ConnectionPurpose::StandaloneApp => "当前已有活跃的独立应用会话占用交互槽位".to_owned(),
    }
}

impl HostSessionOrchestrator {
    /// 校验交互槽位归属，并按同账号动态信任边界与显式接管意图裁定待顶替的旧会话集合。
    ///
    /// 安全约束：
    /// 1. 仅当被控端开启 `allow_same_account_takeover` 且入站端与被顶替端均为同账号动态信任设备
    ///    （或同一对端僵死会话）时，才允许显式接管；
    /// 2. 临时 PIN、无人值守密码与本地手动信任的外部设备严禁抢占任何活跃交互会话；
    /// 3. 单应用撤权记录即使携带接管请求也绝不允许绕过。
    pub(crate) fn check_slot_owner_with_takeover(
        &self,
        peer_id: &EndpointIdentity,
        purpose: ConnectionPurpose,
        claim: Option<(uuid::Uuid, u64)>,
        is_same_account_trusted: bool,
        takeover_intent: TakeoverIntent,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<SessionId>, SlotAdmissionConflict> {
        let guard = self.state.lock().expect("host state mutex poisoned");
        // 持锁复核动态同账号信任，消除认证通过到槽位准入之间的策略热撤销 TOCTOU。
        let is_same_account_trusted =
            is_same_account_trusted && guard.policy.is_same_account_trusted_peer(peer_id, now);
        if purpose == ConnectionPurpose::StandaloneApp
            && let Some((id, _)) = claim
            && guard
                .revoked_app_claims
                .iter()
                .any(|(peer, revoked)| peer == peer_id && *revoked == id)
        {
            return Err(SlotAdmissionConflict {
                holder_name: String::new(),
                takeover_allowed: false,
                reason: "单应用会话已由被控端撤权".into(),
                permission_denied: true,
            });
        }

        let takeover_policy_enabled = guard.policy.allow_same_account_takeover;
        if takeover_intent.is_requested() && (!takeover_policy_enabled || !is_same_account_trusted)
        {
            return Err(SlotAdmissionConflict {
                holder_name: String::new(),
                takeover_allowed: false,
                reason: "被控端未开启同账号接管或当前设备非同账号受信任设备，禁止接管".into(),
                permission_denied: true,
            });
        }

        let mut replaced = Vec::new();
        for entry in guard
            .sessions
            .values()
            .filter(|entry| entry.record.owns_interactive_slot())
        {
            let owner = &entry.record;
            let same_peer = owner.peer_endpoint == *peer_id;

            if same_peer {
                if owner.connection_purpose != purpose {
                    if takeover_intent.replaces_desktop() && owner.is_desktop_video_session() {
                        replaced.push(owner.session_id);
                    }
                    continue;
                }
                if claim.is_some_and(|(id, generation)| {
                    id == owner.logical_session_id && generation > owner.session_generation
                }) {
                    replaced.push(owner.session_id);
                    continue;
                }
                if takeover_intent.is_requested() {
                    replaced.push(owner.session_id);
                    continue;
                }
                return Err(SlotAdmissionConflict {
                    holder_name: owner.client_name.clone(),
                    takeover_allowed: takeover_policy_enabled && is_same_account_trusted,
                    reason: describe_session_conflict(owner.connection_purpose),
                    permission_denied: false,
                });
            }

            // 跨对端交互会话统一互斥：Windows 被控端每会话独立调用 IDXGIOutput1::DuplicateOutput，
            // 普通物理屏与独占虚拟屏均不可免接管并发，统一进入冲突与同账号显式接管裁决。
            if takeover_intent.is_requested() {
                if owner.is_same_account_trusted {
                    replaced.push(owner.session_id);
                    continue;
                }
                return Err(SlotAdmissionConflict {
                    holder_name: owner.client_name.clone(),
                    takeover_allowed: false,
                    reason: "当前占用交互桌面的会话不属于同账号受信任设备，禁止抢占".into(),
                    permission_denied: true,
                });
            }

            let allow_cross_peer_takeover =
                takeover_policy_enabled && is_same_account_trusted && owner.is_same_account_trusted;
            return Err(SlotAdmissionConflict {
                holder_name: owner.client_name.clone(),
                takeover_allowed: allow_cross_peer_takeover,
                reason: describe_session_conflict(owner.connection_purpose),
                permission_denied: false,
            });
        }
        Ok(replaced)
    }

    /// 桌面协商成功后才交接常驻屏或还原旧屏。跨设备接管与 `StandaloneApp` 接管持有虚拟屏的桌面会话均先彻底释放/还原旧屏，
    /// 避免 DXGI 句柄冲突或 `slot_registry` 永久残留。
    pub(crate) fn commit_admission(
        &self,
        replaced: &[SessionId],
        mut incoming: ActiveHostSession,
    ) -> Result<(HostSessionRecord, Vec<ActiveHostSession>), AppError> {
        let hardware =
            (incoming.record.is_desktop_video_session() || !replaced.is_empty()).then(|| {
                self.virtual_display_op_lock
                    .lock()
                    .expect("virtual display op mutex poisoned")
            });
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        if let Some(hardware) = &hardware {
            let single_same_peer =
                guard.is_single_same_peer_replacement(replaced, &incoming.record.peer_endpoint);
            if guard.keep_virtual_displays_on_disconnect
                && incoming.record.is_desktop_video_session()
                && (replaced.is_empty() || single_same_peer)
            {
                let state = &mut *guard;
                state.handover_retained_displays(replaced.first().copied(), &mut incoming)?;
            } else {
                let mut torn_down_sessions: Vec<(SessionId, Vec<VirtualDisplayHandle>, Vec<u16>)> =
                    Vec::new();
                for &id in replaced {
                    let teardown = {
                        let state = &mut *guard;
                        state.sessions.get_mut(&id).map(|owner| {
                            let handles = state
                                .slot_registry
                                .claim_owned_handles_for_teardown(id, &mut owner.display_slots);
                            let snapshot = exclusive_snapshot(&handles, &state.config.displays);
                            (handles, snapshot)
                        })
                    };
                    if let Some((handles, snapshot)) = teardown
                        && !handles.is_empty()
                    {
                        let detached_snapshot = handles.clone();
                        guard.controlled_topology_transitions =
                            guard.controlled_topology_transitions.saturating_add(1);
                        drop(guard);
                        let _topology_fence = CommitTopologyTransitionGuard { orchestrator: self };
                        let restore_res = self.restore_claimed_displays(
                            hardware,
                            handles,
                            RestorePolicy::Reconnect(id),
                            snapshot,
                        );
                        drop(_topology_fence);
                        guard = self.state.lock().expect("host state mutex poisoned");
                        match restore_res {
                            Ok(resolved_detached_ids) => {
                                torn_down_sessions.push((
                                    id,
                                    detached_snapshot,
                                    resolved_detached_ids,
                                ));
                            }
                            Err(err) => {
                                let state = &mut *guard;
                                for (prev_id, prev_handles, prev_detached_ids) in torn_down_sessions
                                {
                                    if let Some(owner) = state.sessions.get_mut(&prev_id) {
                                        for handle in &prev_handles {
                                            owner.unsubscribe_if_absent(
                                                handle.display_id,
                                                &state.config.displays,
                                            );
                                        }
                                        let _ = reconcile_restored_displays(
                                            owner,
                                            &prev_detached_ids,
                                            &state.config.capabilities,
                                            &state.config.displays,
                                        );
                                    }
                                }
                                return Err(err);
                            }
                        }
                    }
                }
            }
        }
        let mut evicted = Vec::new();
        for &id in replaced {
            if let Some(stale) = guard.remove_session(id) {
                evicted.push(stale);
            }
        }
        let record = incoming.record.clone();
        guard.sessions.insert(record.session_id, incoming);
        Ok((record, evicted))
    }

    /// 优雅通知并关闭所有已被原子摘出的旧连接；跨设备接管时下发 `SessionTakenOver`（或兼容 `SessionClosing`）以抑制旧端自动重连。
    pub(crate) async fn retire_evicted_sessions(
        evicted: Vec<ActiveHostSession>,
        incoming_peer: &EndpointIdentity,
        by_client_name: &str,
        deadline: ShutdownDeadline,
    ) {
        use nndesk_protocol::{
            ControlMessage, FEAT_SAME_ACCOUNT_TAKEOVER, MAX_TAKEOVER_NAME_BYTES,
            truncate_utf8_bytes,
        };

        for stale in evicted {
            let is_cross_peer = stale.record.peer_endpoint != *incoming_peer;
            let close_until = deadline
                .as_instant()
                .min(Instant::now() + SUPERSEDED_TRANSPORT_CLOSE_BUDGET);
            if is_cross_peer {
                let by_client_name = truncate_utf8_bytes(by_client_name, MAX_TAKEOVER_NAME_BYTES);
                let reason = format!("会话已被您的另一台设备（{by_client_name}）接管");
                let supports_takeover = stale
                    .peer_capabilities_ext
                    .as_ref()
                    .is_some_and(|ext| (ext.feature_bits & FEAT_SAME_ACCOUNT_TAKEOVER) != 0);
                let notice = if supports_takeover {
                    ControlMessage::SessionTakenOver {
                        by_client_name,
                        reason,
                    }
                } else {
                    ControlMessage::SessionClosing { reason }
                };
                let _ = tokio::time::timeout(
                    SUPERSEDED_TRANSPORT_CLOSE_BUDGET,
                    stale.transport.send_control(&notice),
                )
                .await;
            }
            let close_label = if is_cross_peer {
                "taken over by same-account trusted device"
            } else {
                "superseded by authenticated reconnect"
            };
            let _ = tokio::time::timeout(
                SUPERSEDED_TRANSPORT_CLOSE_BUDGET,
                stale.transport.close(close_label, close_until),
            )
            .await;
        }
    }
}
