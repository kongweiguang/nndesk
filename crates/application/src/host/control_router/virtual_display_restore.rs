//! 被控端控制路由：虚拟显示器三阶段全量恢复。
//!
//! @author kongweiguang

use super::{reconcile_restored_displays, require_full_control};
use crate::{
    error::AppError,
    host::{
        host_orchestrator::{HostInternalState, HostSessionOrchestrator},
        virtual_display_registry::{
            purge_detached_virtual_displays, resolve_detached_display_ids_in_topology,
        },
    },
};
use nndesk_domain::SessionId;
use nndesk_protocol::ControlMessage;

impl HostSessionOrchestrator {
    /// 还原虚拟显示器三阶段短锁实现。
    pub(super) fn handle_virtual_display_restore_3phase(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
    ) -> Result<(), AppError> {
        let port = self.virtual_display_port.clone();
        // Phase 1: 短锁校验并原子认领本会话待还原句柄。
        let (expected_gen, owned_handles, retained_handles, displays_snapshot) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let state = &mut *guard;
            let entry = state
                .sessions
                .get_mut(&session_id)
                .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
            if !entry.record.connection_purpose.allows_host_control(message) {
                return Err(AppError::PermissionDenied(
                    "该连接用途不允许此控制消息".into(),
                ));
            }
            if !entry.record.is_desktop_video_session() {
                return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
            }
            require_full_control(entry.record.granted_mode, "还原远端显示器拓扑")?;
            let expected_gen = entry.record.session_generation;
            if port.is_none() {
                return Ok(());
            }
            let owned_handles = state
                .slot_registry
                .claim_owned_handles_for_teardown(session_id, &mut entry.display_slots);
            let retained_handles = if state
                .slot_registry
                .has_other_session_virtual_displays(session_id)
            {
                Vec::new()
            } else {
                std::mem::take(&mut state.retained_virtual_displays)
            };
            (
                expected_gen,
                owned_handles,
                retained_handles,
                state.config.displays.clone(),
            )
        };

        let Some(port) = port else {
            return Ok(());
        };

        // Phase 2: 零 state 锁执行全部驱动还原调用。
        let mut detached_handles = Vec::new();
        let mut unsubscribed_ids = Vec::new();
        let mut failed_owned = Vec::new();
        let mut failed_retained = Vec::new();
        let mut first_error: Option<AppError> = None;

        let owned = owned_handles.into_iter().map(|handle| (handle, false));
        let retained = retained_handles.into_iter().map(|handle| (handle, true));
        for (mut handle, is_retained) in owned.chain(retained) {
            if is_retained {
                if handle.token.trim().is_empty() {
                    first_error.get_or_insert_with(|| {
                        AppError::InvalidState("无法确认暂存虚拟显示器身份".to_owned())
                    });
                    failed_retained.push(handle);
                    continue;
                }
                if let Some(dev) = handle.device_name()
                    && let Some(live) = displays_snapshot
                        .iter()
                        .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                {
                    handle.display_id = live.id;
                }
            }
            match port.restore_physical_topology(&handle) {
                Ok(()) | Err(AppError::NotFound(_)) => {
                    if !is_retained {
                        unsubscribed_ids.push(handle.display_id);
                    }
                    if handle.device_name().is_some() {
                        detached_handles.push(handle);
                    }
                }
                Err(err) => {
                    first_error.get_or_insert(err);
                    if is_retained {
                        failed_retained.push(handle);
                    } else {
                        failed_owned.push(handle);
                    }
                }
            }
        }

        // Phase 3: 短锁回写失败句柄、更新缓存拓扑并收敛活跃会话主流。
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &mut *guard;
        state.retained_virtual_displays.extend(failed_retained);
        let detached_ids =
            resolve_detached_display_ids_in_topology(&displays_snapshot, &detached_handles);
        purge_detached_virtual_displays(
            &mut state.config.displays,
            &state.last_physical_displays,
            &detached_ids,
        );
        if !detached_ids.is_empty() {
            HostInternalState::bump_topology_fields(
                &mut state.topology_generation,
                &mut state.topology_reset_generation,
                true,
            );
        }
        let host_caps = state.config.capabilities.clone();
        let updated_displays = state.config.displays.clone();
        if let Some(entry) = state.sessions.get_mut(&session_id)
            && entry.record.session_generation == expected_gen
        {
            for id in unsubscribed_ids {
                entry.unsubscribe_if_absent(id, &displays_snapshot);
            }
            for handle in failed_owned {
                state.slot_registry.record_attached(session_id, &handle);
                entry
                    .display_slots
                    .restore_handle_after_failed_teardown(handle);
            }
            reconcile_restored_displays(entry, &detached_ids, &host_caps, &updated_displays)?;
        } else if !failed_owned.is_empty() {
            // 会话在 Phase 2 并发断开或换代时，保留 Phase 1 已认领但卸载失败的句柄，防止成为无人追踪的孤儿屏。
            state.retained_virtual_displays.extend(failed_owned);
        }
        if let Some(err) = first_error {
            return Err(err);
        }
        Ok(())
    }
}
