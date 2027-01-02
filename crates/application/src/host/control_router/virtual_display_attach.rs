//! 被控端控制路由：虚拟显示器三阶段挂载与定向拔除。
//!
//! @author kongweiguang

use super::{
    VirtualDisplayAttachRequest, recompute_session_negotiation, require_full_control,
    select_fallback_display,
};
use crate::{
    error::AppError,
    host::{
        display_slots::AUTO_VIRTUAL_DISPLAY_SLOT,
        host_orchestrator::{HostInternalState, HostSessionOrchestrator},
        virtual_display_registry::purge_detached_virtual_displays,
    },
    ports::media::{VirtualDisplayHandle, VirtualDisplaySpec},
};
use nndesk_domain::{AccessMode, SessionId, VirtualDisplayMode};
use nndesk_protocol::ControlMessage;

impl HostSessionOrchestrator {
    /// 独立处理虚拟显示器控制消息（三阶段短锁设计，彻底解耦 `input_injector` 与 `self.state`）。
    ///
    /// 锁序与并发约束：
    /// - 全程仅持有 `virtual_display_op_lock` 串行化硬件驱动操作，**绝不持有 `input_injector` 锁**；
    /// - Phase 1 短持 `self.state` 校验权限/槽位并拷贝快照后立即释放；
    /// - Phase 2 仅持 `virtual_display_op_lock` 执行可能阻塞数秒的驱动 attach/detach/restore，
    ///   期间 `displays()`、`active_sessions()` 与键鼠输入 `InputReliable` 完全不被阻塞；
    /// - Phase 3 短持 `self.state` 复核会话代次并原子提交变更；若 `attach` 在 Phase 2 返回后会话已断开
    ///   或被新代次替换，立即在释放 `self.state` 后调用 `detach_virtual_display` 回收幽灵虚拟屏。
    pub fn handle_virtual_display_control(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
    ) -> Result<(), AppError> {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match message {
            ControlMessage::AttachVirtualDisplay {
                slot,
                width,
                height,
                refresh_hz,
                mode,
            } => {
                let hz = u16::try_from((*refresh_hz).clamp(1, u32::from(u16::MAX))).unwrap_or(60);
                self.handle_virtual_display_attach_3phase(VirtualDisplayAttachRequest {
                    session_id,
                    message,
                    requested_slot: *slot,
                    width: *width,
                    height: *height,
                    refresh_hz: hz,
                    mode: *mode,
                    make_primary: *mode == VirtualDisplayMode::SuperScreenExclusive,
                    permission_label: "挂载远端虚拟显示器",
                })
            }
            ControlMessage::RequestVirtualDisplay {
                width,
                height,
                refresh_hz,
                make_primary,
            } => {
                let (requested_slot, mode) = if *make_primary {
                    (0, VirtualDisplayMode::SuperScreenExclusive)
                } else {
                    (AUTO_VIRTUAL_DISPLAY_SLOT, VirtualDisplayMode::Extend)
                };
                self.handle_virtual_display_attach_3phase(VirtualDisplayAttachRequest {
                    session_id,
                    message,
                    requested_slot,
                    width: *width,
                    height: *height,
                    refresh_hz: *refresh_hz,
                    mode,
                    make_primary: *make_primary,
                    permission_label: "变更远端显示器拓扑",
                })
            }
            ControlMessage::DetachVirtualDisplay { display_id } => {
                self.handle_virtual_display_detach_3phase(session_id, message, *display_id)
            }
            ControlMessage::RestoreDisplays => {
                self.handle_virtual_display_restore_3phase(session_id, message)
            }
            _ => Err(AppError::InvalidState(
                "非虚拟显示器控制消息不得路由至 handle_virtual_display_control".to_owned(),
            )),
        }
    }

    /// 虚拟屏挂载 / 原地改分辨率三阶段短锁实现（供 `AttachVirtualDisplay` 与 `RequestVirtualDisplay` 复用）。
    fn handle_virtual_display_attach_3phase(
        &self,
        req: VirtualDisplayAttachRequest<'_>,
    ) -> Result<(), AppError> {
        let VirtualDisplayAttachRequest {
            session_id,
            message,
            requested_slot,
            width,
            height,
            refresh_hz,
            mode,
            make_primary,
            permission_label,
        } = req;
        // Phase 1: 短持 state 锁完成权限、配额校验与端口可用性检查，克隆槽位工作副本后立即释放。
        let (port, expected_gen, resolved_slot, phys_plus_other, mut slots_work) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let entry = guard
                .sessions
                .get(&session_id)
                .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
            if !entry.record.connection_purpose.allows_host_control(message) {
                return Err(AppError::PermissionDenied(
                    "该连接用途不允许此控制消息".into(),
                ));
            }
            if !entry.record.is_desktop_video_session() {
                return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
            }
            require_full_control(entry.record.granted_mode, permission_label)?;
            let port = self
                .virtual_display_port
                .clone()
                .ok_or_else(|| AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned()))?;
            let resolved_slot = guard.slot_registry.resolve_slot_for_session(
                &entry.display_slots,
                session_id,
                requested_slot,
                mode,
            )?;
            let physical_count = guard
                .config
                .displays
                .iter()
                .filter(|d| !d.is_virtual)
                .count();
            let other_virtual_count = guard
                .slot_registry
                .occupied_slots_excluding(session_id)
                .len();
            (
                port,
                entry.record.session_generation,
                resolved_slot,
                physical_count.saturating_add(other_virtual_count),
                entry.display_slots.clone(),
            )
        };

        // Phase 2: 仅持 virtual_display_op_lock 执行硬件阻塞操作（零 state 锁、零 injector 锁）。
        let (attach_res, detached_handles) = slots_work.attach_virtual_display_recording_detached(
            port.as_ref(),
            phys_plus_other,
            VirtualDisplaySpec {
                slot: resolved_slot,
                width,
                height,
                refresh_hz,
                make_primary,
                mode,
            },
        );

        // Phase 3: 短持 state 锁清理途中已拆旧屏、复核会话代次并原子提交新句柄；
        // 若会话已断开或换代，先释放 state 锁再回收刚刚新建的幽灵虚拟屏。
        let reclaim_ghost: Option<VirtualDisplayHandle> = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let state = &mut *guard;
            let same_gen_or_gone = state
                .sessions
                .get(&session_id)
                .is_none_or(|entry| entry.record.session_generation == expected_gen);
            if let Some(entry) = state.sessions.get_mut(&session_id)
                && entry.record.session_generation == expected_gen
            {
                entry
                    .display_slots
                    .apply_detached_handles_locked(&detached_handles);
            }
            if same_gen_or_gone {
                for old in &detached_handles {
                    state.slot_registry.release_detached_handle(session_id, old);
                }
            }
            match attach_res {
                Ok((handle, op)) => {
                    let is_in_place = matches!(
                        op,
                        crate::host::display_slots::VirtualDisplayAttachOp::InPlaceResize { .. }
                    );
                    let host_caps = state.config.capabilities.clone();
                    let displays_snapshot = state.config.displays.clone();
                    let still_valid = state.sessions.get(&session_id).is_some_and(|entry| {
                        entry.record.session_generation == expected_gen
                            && entry.record.granted_mode == AccessMode::FullControl
                    });
                    if !still_valid {
                        (!is_in_place).then_some(handle)
                    } else if let Some(entry) = state.sessions.get_mut(&session_id) {
                        entry
                            .display_slots
                            .commit_attached_handle_locked(&handle, op);
                        let handle = entry
                            .display_slots
                            .ensure_unique_display_id(&handle, &displays_snapshot);
                        state.slot_registry.record_attached(session_id, &handle);
                        entry.record.active_display_id = handle.display_id;
                        entry.explicit_display_selection_revision =
                            entry.explicit_display_selection_revision.wrapping_add(1);
                        entry.pending_explicit_display_selection_revision = None;
                        recompute_session_negotiation(
                            entry,
                            None,
                            &host_caps,
                            &displays_snapshot,
                            Some((width, height)),
                        );
                        return Ok(());
                    } else {
                        (!is_in_place).then_some(handle)
                    }
                }
                Err(err) => return Err(err),
            }
        };

        if let Some(ghost) = reclaim_ghost {
            let _ = port.detach_virtual_display(&ghost);
            Err(AppError::NotFound(format!(
                "会话 {session_id} 已断开、换代或权限变更，已回收滞后挂载的虚拟显示器"
            )))
        } else {
            Err(AppError::InvalidState(format!(
                "会话 {session_id} 已断开、换代或失去完全控制权限，已中止虚拟显示器状态提交"
            )))
        }
    }

    /// 虚拟屏卸载三阶段短锁实现。
    fn handle_virtual_display_detach_3phase(
        &self,
        session_id: SessionId,
        message: &ControlMessage,
        display_id: u16,
    ) -> Result<(), AppError> {
        enum DetachPlan {
            Owned(VirtualDisplayHandle),
            Retained(VirtualDisplayHandle),
            Untracked(String),
        }

        // Phase 1: 短锁完成权限校验、端口可用性检查并定位待卸载目标。
        let (port, expected_gen, plan) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let detach_target = guard
                .config
                .displays
                .iter()
                .find(|display| display.id == display_id);
            let owned_by_other = guard.sessions.iter().any(|(&sid, other)| {
                sid != session_id
                    && other
                        .display_slots
                        .contains_display_id(display_id, detach_target)
            });
            let entry = guard
                .sessions
                .get(&session_id)
                .ok_or_else(|| AppError::NotFound(format!("未找到会话 {session_id}")))?;
            if !entry.record.connection_purpose.allows_host_control(message) {
                return Err(AppError::PermissionDenied(
                    "该连接用途不允许此控制消息".into(),
                ));
            }
            if !entry.record.is_desktop_video_session() {
                return Err(AppError::PermissionDenied("此操作需要桌面视频会话".into()));
            }
            require_full_control(entry.record.granted_mode, "卸载远端虚拟显示器")?;
            let port = self
                .virtual_display_port
                .clone()
                .ok_or_else(|| AppError::InvalidState("当前主机未启用虚拟显示器能力".to_owned()))?;
            if owned_by_other {
                return Err(AppError::Conflict(format!(
                    "虚拟显示器 #{display_id} 正被另一活跃远控会话占用，无法单独关闭"
                )));
            }
            let plan = if let Some(handle) = entry
                .display_slots
                .find_display_handle_cloned(display_id, detach_target)
            {
                DetachPlan::Owned(handle)
            } else if entry.display_slots.contains_display_id(display_id, None) {
                return Err(AppError::Conflict(format!(
                    "显示器 #{display_id} 的设备身份已变化，请刷新后重试"
                )));
            } else if let Some(target) = detach_target.filter(|display| display.is_virtual) {
                if let Some(retained) = guard.retained_virtual_displays.iter().find(|handle| {
                    handle
                        .device_name()
                        .is_some_and(|name| name.eq_ignore_ascii_case(&target.name))
                }) {
                    DetachPlan::Retained(retained.clone())
                } else {
                    DetachPlan::Untracked(target.name.clone())
                }
            } else {
                return Err(AppError::NotFound(format!(
                    "未找到已激活的虚拟显示器 #{display_id}"
                )));
            };
            (port, entry.record.session_generation, plan)
        };

        // Phase 2: 零 state 锁执行驱动卸载。
        let hw_res = match &plan {
            DetachPlan::Owned(handle) | DetachPlan::Retained(handle) => {
                match port.detach_virtual_display(handle) {
                    Ok(()) | Err(AppError::NotFound(_)) => Ok(()),
                    Err(err) => Err(err),
                }
            }
            DetachPlan::Untracked(name) => port.detach_untracked_virtual_display(display_id, name),
        };
        hw_res?;

        // Phase 3: 短锁原子更新槽位、暂存表、缓存拓扑与拓扑代际。
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &mut *guard;
        match &plan {
            DetachPlan::Owned(handle) => {
                let same_gen_or_gone = state
                    .sessions
                    .get(&session_id)
                    .is_none_or(|entry| entry.record.session_generation == expected_gen);
                if same_gen_or_gone {
                    state
                        .slot_registry
                        .release_detached_handle(session_id, handle);
                }
                if let Some(entry) = state.sessions.get_mut(&session_id)
                    && entry.record.session_generation == expected_gen
                {
                    let _ = entry.display_slots.remove_exact_handle(handle);
                    entry.display_slots.unsubscribe_display(display_id);
                }
            }
            DetachPlan::Retained(handle) => {
                state.retained_virtual_displays.retain(|item| {
                    !(item.slot == handle.slot
                        && item.mode == handle.mode
                        && item.token == handle.token)
                });
                if let Some(entry) = state.sessions.get_mut(&session_id)
                    && entry.record.session_generation == expected_gen
                {
                    entry.display_slots.unsubscribe_display(display_id);
                }
            }
            DetachPlan::Untracked(_) => {
                if let Some(entry) = state.sessions.get_mut(&session_id)
                    && entry.record.session_generation == expected_gen
                {
                    entry.display_slots.unsubscribe_display(display_id);
                }
            }
        }
        purge_detached_virtual_displays(
            &mut state.config.displays,
            &state.last_physical_displays,
            &[display_id],
        );
        HostInternalState::bump_topology_fields(
            &mut state.topology_generation,
            &mut state.topology_reset_generation,
            true,
        );
        let host_caps = state.config.capabilities.clone();
        let updated_displays = state.config.displays.clone();
        if let Some(entry) = state.sessions.get_mut(&session_id)
            && entry.record.session_generation == expected_gen
        {
            if entry.record.active_display_id == display_id {
                select_fallback_display(entry, &updated_displays)?;
                entry.explicit_display_selection_revision =
                    entry.explicit_display_selection_revision.wrapping_add(1);
                entry.pending_explicit_display_selection_revision = None;
                recompute_session_negotiation(entry, None, &host_caps, &updated_displays, None);
            }
            entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
        }
        Ok(())
    }
}
