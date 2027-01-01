//! 虚拟显示器卸载、物理拓扑恢复、暂存交接与受控拓扑围栏守卫。
//!
//! 设计约束：凡同时涉及硬件拓扑操作与内存状态更新时，统一遵循
//! `virtual_display_op_lock -> state` 单向锁序，且绝不跨 `.await` 持有同步互斥锁。
//!
//! @author kongweiguang

use nndesk_domain::{AccessMode, EndpointIdentity, SessionId};
use nndesk_protocol::DisplayDescriptor;

use crate::{
    error::AppError,
    host::{
        control_router::reconcile_restored_displays,
        host_orchestrator::{ActiveHostSession, HostInternalState, HostSessionOrchestrator},
        virtual_display_registry::{
            exclusive_snapshot, purge_detached_virtual_displays,
            resolve_detached_display_ids_in_topology, retain_unique,
        },
    },
    ports::media::VirtualDisplayHandle,
};

/// `commit_admission` 卸载被顶替会话虚拟屏期间的受控拓扑围栏守卫，防止后台漂移探测抢跑。
///
/// 约束：仅在释放 `self.state` 锁后构造，并在重新获取 `self.state` 锁之前析构，避免同锁重入死锁。
pub(super) struct CommitTopologyTransitionGuard<'a> {
    pub(super) orchestrator: &'a HostSessionOrchestrator,
}

impl Drop for CommitTopologyTransitionGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self
            .orchestrator
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.controlled_topology_transitions =
            guard.controlled_topology_transitions.saturating_sub(1);
    }
}

pub(super) enum RestorePolicy {
    RetainOnFailure,
    ForceRevoke,
    Reconnect(SessionId),
}

impl HostSessionOrchestrator {
    /// 先锁硬件再摘除会话，避免重连在旧屏尚未暂存时抢先纳管。清理失败也返回旧连接供调用方关闭。
    pub(crate) fn remove_session_and_restore(
        &self,
        session_id: SessionId,
        force_restore: bool,
    ) -> Option<(ActiveHostSession, Result<(), AppError>)> {
        let vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let (session, handles, snapshot) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let mut session = guard.remove_session(session_id)?;
            let handles = guard
                .slot_registry
                .claim_owned_handles_for_teardown(session_id, &mut session.display_slots);
            if !force_restore && guard.keep_virtual_displays_on_disconnect {
                retain_unique(&mut guard.retained_virtual_displays, handles);
                return Some((session, Ok(())));
            }
            let snapshot = exclusive_snapshot(&handles, &guard.config.displays);
            (session, handles, snapshot)
        };
        let policy = if force_restore {
            RestorePolicy::ForceRevoke
        } else {
            RestorePolicy::RetainOnFailure
        };
        let result = self
            .restore_claimed_displays(&vdd_guard, handles, policy, snapshot)
            .map(|_| ());
        Some((session, result))
    }

    /// 失败句柄已按策略隔离入队，记录重试原因但不拒绝无关的新连接。常驻开关只影响普通暂存屏。
    pub(crate) fn cleanup_retained_virtual_displays_if_disabled(&self) {
        let vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let (revoked, retained) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let revoked = std::mem::take(&mut guard.slot_registry.pending_revocations);
            let retained = if guard.keep_virtual_displays_on_disconnect {
                Vec::new()
            } else {
                std::mem::take(&mut guard.retained_virtual_displays)
            };
            (revoked, retained)
        };
        let revoke_result =
            self.restore_claimed_displays(&vdd_guard, revoked, RestorePolicy::ForceRevoke, None);
        let retained_result = self.restore_claimed_displays(
            &vdd_guard,
            retained,
            RestorePolicy::RetainOnFailure,
            None,
        );
        if let Err(err) = revoke_result {
            tracing::warn!(%err, "强制撤销的虚拟屏仍待清理，已隔离等待重试");
        }
        if let Err(err) = retained_result {
            tracing::warn!(%err, "暂存虚拟屏清理失败，已保留句柄等待重试");
        }
    }

    /// 不带状态锁调用驱动，按最新设备名对账。重连回滚时只清理已卸载设备的订阅，包括尚未进入拓扑的临时屏。
    /// 旧端口仅有不透明令牌时，只有刚认领的唯一独占主屏明确卸载成功且完整快照未变，才能回填物理屏。
    pub(super) fn restore_claimed_displays(
        &self,
        _vdd_guard: &std::sync::MutexGuard<'_, ()>,
        handles: Vec<VirtualDisplayHandle>,
        policy: RestorePolicy,
        exclusive_snapshot: Option<DisplayDescriptor>,
    ) -> Result<Vec<u16>, AppError> {
        if handles.is_empty() {
            return Ok(Vec::new());
        }
        let mut detached_handles = Vec::with_capacity(handles.len());
        let mut retry_handles = Vec::new();
        let mut first_error: Option<AppError> = None;
        let mut restored_exclusive = None;
        for handle in handles {
            let result = match self.virtual_display_port.as_deref() {
                None => Err(AppError::InvalidState(
                    "当前主机未启用虚拟显示器能力".to_owned(),
                )),
                Some(_) if handle.token.trim().is_empty() => Err(AppError::InvalidState(
                    "无法确认待卸载虚拟显示器身份".to_owned(),
                )),
                Some(port) => port.restore_physical_topology(&handle),
            };
            match result {
                Ok(()) => {
                    restored_exclusive = exclusive_snapshot.as_ref();
                    detached_handles.push(handle);
                }
                Err(AppError::NotFound(_)) => detached_handles.push(handle),
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    retry_handles.push(handle);
                }
            }
        }

        let resolved_detached_ids = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let mut detached_ids =
                resolve_detached_display_ids_in_topology(&guard.config.displays, &detached_handles);
            if detached_ids.is_empty()
                && let Some(snapshot) = restored_exclusive
                && guard.config.displays == std::slice::from_ref(snapshot)
            {
                detached_ids.push(snapshot.id);
            }
            let last_physical = guard.last_physical_displays.clone();
            purge_detached_virtual_displays(
                &mut guard.config.displays,
                &last_physical,
                &detached_ids,
            );
            if !detached_ids.is_empty() {
                // 会话断线/撤销卸载虚拟屏并恢复物理拓扑时，与缓存回填同锁推进注入器重置代际。
                guard.bump_topology_generation_with_reset(true);
            }
            let state = &mut *guard;
            match policy {
                RestorePolicy::Reconnect(id) if let Some(owner) = state.sessions.get_mut(&id) => {
                    for handle in retry_handles {
                        state.slot_registry.record_attached(id, &handle);
                        owner
                            .display_slots
                            .restore_handle_after_failed_teardown(handle);
                    }
                    if first_error.is_some() && !detached_handles.is_empty() {
                        for handle in &detached_handles {
                            owner.unsubscribe_if_absent(handle.display_id, &state.config.displays);
                        }
                        reconcile_restored_displays(
                            owner,
                            &detached_ids,
                            &state.config.capabilities,
                            &state.config.displays,
                        )?;
                    }
                }
                RestorePolicy::RetainOnFailure => {
                    retain_unique(&mut state.retained_virtual_displays, retry_handles);
                }
                RestorePolicy::ForceRevoke | RestorePolicy::Reconnect(_) => {
                    retain_unique(&mut state.slot_registry.pending_revocations, retry_handles);
                }
            }
            detached_ids
        };

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(resolved_detached_ids)
        }
    }
}

impl HostInternalState {
    /// 判断本次准入是否仅替换同一对端的单个旧会话，与 `commit_admission` 共用唯一判定口径。
    ///
    /// 设计原因：防止 `displays_for_admission` 在多会话替换（`replaced.len() > 1`）中继续广告同对端
    /// 旧会话的虚拟屏，而 `commit_admission` 实际将其全部卸载，造成首帧拓扑与真实状态失配。
    pub(super) fn is_single_same_peer_replacement(
        &self,
        replaced: &[SessionId],
        incoming_peer: &EndpointIdentity,
    ) -> bool {
        replaced.len() == 1
            && self
                .sessions
                .get(&replaced[0])
                .is_some_and(|owner| owner.record.peer_endpoint == *incoming_peer)
    }

    /// 协商写完前不能拆旧屏，只从拓扑副本中排除即将卸载的设备，保留其他桌面会话的在线屏幕。
    pub(crate) fn displays_for_admission(
        &self,
        replaced: &[SessionId],
        incoming_peer: &EndpointIdentity,
    ) -> Vec<DisplayDescriptor> {
        let mut displays = self.config.displays.clone();
        if self.keep_virtual_displays_on_disconnect
            && self.is_single_same_peer_replacement(replaced, incoming_peer)
        {
            return displays;
        }
        for &id in replaced {
            let Some(owner) = self.sessions.get(&id) else {
                continue;
            };
            let handles = owner.display_slots.active_handles();
            let mut detached = resolve_detached_display_ids_in_topology(&displays, &handles);
            if let Some(snapshot) = exclusive_snapshot(&handles, &displays) {
                detached.push(snapshot.id);
            }
            purge_detached_virtual_displays(&mut displays, &self.last_physical_displays, &detached);
        }
        displays
    }

    /// 在副本上合并旧连接和暂存池，按实时设备名核验并完成全部订阅后再发布归属，避免失败时丢失旧槽位。
    pub(super) fn handover_retained_displays(
        &mut self,
        replaced: Option<SessionId>,
        incoming: &mut ActiveHostSession,
    ) -> Result<(), AppError> {
        let mut registry = self.slot_registry.clone();
        let mut retained = self.retained_virtual_displays.clone();
        if let Some(id) = replaced
            && let Some(owner) = self.sessions.get(&id)
        {
            let mut slots = owner.display_slots.clone();
            let owned = registry.claim_owned_handles_for_teardown(id, &mut slots);
            retain_unique(&mut retained, owned);
        }
        if incoming.record.granted_mode == AccessMode::FullControl && !retained.is_empty() {
            let id = incoming.record.session_id;
            let (adopted, remaining, discarded) = incoming.display_slots.adopt_retained_handles(
                retained,
                &self.config.displays,
                &registry.occupied_slots_excluding(id),
                registry.has_other_session_super_screen(id),
                registry.has_other_session_virtual_displays(id),
            );
            for handle in adopted {
                incoming.display_slots.subscribe_display(
                    handle.display_id,
                    incoming.record.current_profile.clone(),
                )?;
                registry.record_attached(id, &handle);
            }
            incoming.record.subscribed_displays =
                incoming.display_slots.subscribed_displays().clone();
            self.discarded_retained_displays.extend(discarded);
            retained = remaining;
        }
        self.slot_registry = registry;
        self.retained_virtual_displays = retained;
        Ok(())
    }
}
