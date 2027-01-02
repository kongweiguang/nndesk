//! 被控端编排器未确认虚拟屏原地改分辨率/挂载回滚与编号重绑。
//!
//! @author kongweiguang

use super::{ActiveHostSession, HostInternalState, HostSessionOrchestrator};
use crate::{
    error::AppError,
    host::{
        control_router::reconcile_restored_displays, display_slots::SessionVirtualDisplaySlots,
    },
    ports::media::VirtualDisplayHandle,
};
use nndesk_domain::SessionId;
use nndesk_protocol::DisplayDescriptor;

impl HostSessionOrchestrator {
    /// 原地改分辨率轮询超时回滚：绝不卸载已有虚拟屏（即使经历过经校验的 PnP 改名），
    /// 仅在拓扑代际、槽位归属与句柄身份仍匹配时尽力将虚拟屏切回原分辨率，并恢复会话 `active_display_id` 与协商参数。
    ///
    /// 设计原因与约束：
    /// - 以 `(slot, mode, token)` 而非 `display_id` 校验证据链：当 `topology_visible == true` 时，
    ///   拓扑提交可能已将句柄编号重绑为真实 `real_dxgi_id`，按编号比对会导致合法回滚误判为过期；
    /// - 调用外部 `resize_virtual_display` 前后分别持锁校验并在 OS 调用期间释放 `state` 锁，
    ///   同时维持 `virtual_display_op_lock -> state` 单向锁序，防止迟到回滚覆盖并发替换的新屏；
    /// - 仅在 `topology_visible && resized_back` 时同步还原缓存拓扑分辨率，避免驱动未回切却伪造旧模式。
    pub fn rollback_unconfirmed_in_place_resize(
        &self,
        params: super::pending_attach::InPlaceResizeRollback<'_>,
    ) -> Result<(), AppError> {
        let super::pending_attach::InPlaceResizeRollback {
            session_id,
            expected_topology_generation,
            topology_visible,
            previous,
            current,
            before_displays,
            restore_active,
            restore_negotiated,
        } = params;
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let owns_current = |guard: &HostInternalState| {
            if expected_topology_generation
                .is_some_and(|expected| guard.topology_generation != expected)
            {
                return false;
            }
            let Some(entry) = guard.sessions.get(&session_id) else {
                return false;
            };
            guard.slot_registry.owns(session_id, current)
                && entry.display_slots.active_handles().iter().any(|h| {
                    h.slot == current.slot && h.mode == current.mode && h.token == current.token
                })
        };
        {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !owns_current(&guard) {
                return Ok(());
            }
        }
        // 先尝试按操作前拓扑里记录的旧分辨率把虚拟屏切回原模式（不卸载屏）。
        let previous_mode = previous
            .device_name()
            .and_then(|dev| {
                before_displays
                    .iter()
                    .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            })
            .or_else(|| {
                current.device_name().and_then(|dev| {
                    before_displays
                        .iter()
                        .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                })
            })
            .map(|d| {
                (
                    d.width,
                    d.height,
                    if d.refresh_hz == 0 { 60 } else { d.refresh_hz },
                )
            });
        let resized_back = if let (Some(port), Some((prev_w, prev_h, prev_hz))) =
            (self.virtual_display_port.as_deref(), previous_mode)
            && prev_w > 0
            && prev_h > 0
        {
            port.resize_virtual_display(current, prev_w, prev_h, prev_hz)
                .is_ok_and(|res| res.is_some())
        } else {
            false
        };

        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !owns_current(&guard) {
            return Ok(());
        }
        if topology_visible
            && resized_back
            && let Some((prev_w, prev_h, prev_hz)) = previous_mode
        {
            let target_idx = current
                .device_name()
                .and_then(|dev| {
                    guard
                        .config
                        .displays
                        .iter()
                        .position(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                })
                .or_else(|| {
                    previous.device_name().and_then(|dev| {
                        guard
                            .config
                            .displays
                            .iter()
                            .position(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                    })
                });
            if let Some(idx) = target_idx {
                let display = &mut guard.config.displays[idx];
                display.width = prev_w;
                display.height = prev_h;
                display.refresh_hz = prev_hz;
            }
        }
        let displays = guard.config.displays.clone();
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return Ok(());
        };
        if !topology_visible
            && current.display_id != previous.display_id
            && entry
                .display_slots
                .rebind_display_id(current.display_id, previous.display_id)
        {
            entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
        }
        let previous_active = restore_active
            .and_then(|expected| {
                (!expected.name.trim().is_empty())
                    .then_some(expected)
                    .and_then(|expected| {
                        displays
                            .iter()
                            .find(|display| display.name.eq_ignore_ascii_case(&expected.name))
                            .map(|display| display.id)
                    })
            })
            .or_else(|| {
                current.device_name().and_then(|dev| {
                    displays
                        .iter()
                        .find(|display| {
                            display.is_virtual && display.name.eq_ignore_ascii_case(dev)
                        })
                        .map(|display| display.id)
                })
            });
        if let Some(previous_active) = previous_active {
            entry.record.active_display_id = previous_active;
            entry.explicit_display_selection_revision =
                entry.explicit_display_selection_revision.wrapping_add(1);
            entry.pending_explicit_display_selection_revision = None;
        }
        if let Some(prev_negotiated) = restore_negotiated {
            let mut restored = prev_negotiated.clone();
            restored.display_id = entry.record.active_display_id;
            entry.record.negotiated = restored;
        }
        guard.bump_topology_generation();
        Ok(())
    }

    /// 定向回收本次未被系统确认的虚拟屏挂载，并把会话主流交还挂载前的屏幕。
    ///
    /// 设计原因：驱动已建屏但枚举始终看不到目标时，临时号会作为会话主流长期留在槽位表中，
    /// 客户端重试会不断占用新槽位。回收范围严格限定为“挂载前快照之外新增且尚未进入拓扑”的唯一句柄，
    /// 并按槽位、工作模式与令牌定位，不用可能重排或复用的编号猜设备；已确认设备（编号可能已被重排）、
    /// 被同槽新请求替换的句柄、归属已转移的槽位与其他会话的屏幕一律保留。
    /// 驱动卸载失败时保留句柄作为还原/断线清理的重试依据，并先把主流交还原屏，避免拖垮会话。
    /// 交还主流按设备身份（名称）核对，旧编号被热插拔屏复用时不会切到另一块屏；
    /// 回收成功会推进拓扑代际，使已发出的在途枚举快照失效，无法把刚回收的屏重新广播。
    /// 调用方必须已持有该会话的异步显示操作锁，使“新增句柄差集”仍能准确代表本次请求。
    pub fn rollback_unconfirmed_attachment(
        &self,
        session_id: SessionId,
        before: &[VirtualDisplayHandle],
        restore_active: Option<&DisplayDescriptor>,
    ) -> Result<(), AppError> {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let displays = guard.config.displays.clone();
        let host_caps = guard.config.capabilities.clone();
        let Some(current) = guard.sessions.get(&session_id).and_then(|entry| {
            SessionVirtualDisplaySlots::newly_attached_handle(
                before,
                &entry.display_slots.active_handles(),
            )
        }) else {
            return Ok(());
        };
        // 身份不确定（无设备名）时不回收：无法证明该屏未被确认，交由还原/断线清理按令牌处理。
        let Some(device) = current.device_name() else {
            return Ok(());
        };
        // 已确认：同一设备的在线虚拟屏已在拓扑中，即使编号被重排也属于已确认设备，不能拆除。
        let confirmed = displays
            .iter()
            .any(|display| display.is_virtual && device.eq_ignore_ascii_case(&display.name));
        if confirmed || !guard.slot_registry.owns(session_id, &current) {
            return Ok(());
        }
        let detached_id = current.display_id;
        let detached = match guard.sessions.get_mut(&session_id) {
            Some(entry) => match self.virtual_display_port.as_deref() {
                // 按（槽位 + 模式 + 令牌）定向卸载：即使临时号已与别的屏重号，也只拆本次尝试创建的那一块。
                Some(port) => entry.display_slots.detach_exact(port, &current),
                None => Err(AppError::InvalidState(
                    "当前主机未启用虚拟显示器能力".to_owned(),
                )),
            },
            None => return Ok(()),
        };
        let removed = matches!(&detached, Ok(true));
        if removed {
            guard
                .slot_registry
                .release_detached_handle(session_id, &current);
            // 拆除成功立即推进代际与重置代际：即使后续主流收敛失败，已发出的在途枚举快照也不能再把该屏广播回来，
            // 同时允许后续恢复的物理拓扑干净重置注入器设备身份映射。
            guard.bump_topology_generation_with_reset(true);
        }
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return Ok(());
        };
        // 主流只在仍指向本次未确认屏时交还；按设备名核对，避免旧编号被热插拔屏复用时切到另一块屏。
        if entry.record.active_display_id == detached_id
            && let Some(previous) = restore_active.and_then(|expected| {
                (!expected.name.trim().is_empty())
                    .then_some(expected)
                    .and_then(|expected| {
                        displays
                            .iter()
                            .find(|display| display.name.eq_ignore_ascii_case(&expected.name))
                            .map(|display| display.id)
                    })
            })
        {
            entry.record.active_display_id = previous;
            // 回滚未确认挂载的虚拟屏改变了逻辑主屏，同步推进修订并清除旧的排队显式切屏标记。
            entry.explicit_display_selection_revision =
                entry.explicit_display_selection_revision.wrapping_add(1);
            entry.pending_explicit_display_selection_revision = None;
        }
        let detached_ids: Vec<u16> = removed.then_some(detached_id).into_iter().collect();
        reconcile_restored_displays(entry, &detached_ids, &host_caps, &displays)?;
        detached.map(|_| ())
    }

    /// 只在拓扑代际与本次句柄都未变化时回收未绑定采集 runner 的挂载，允许清理已可见但未绑定的屏幕。
    ///
    /// 设计原因：拓扑可见、runner 已绑定和对端已收到广播是三个独立事实；未绑定屏应按句柄令牌精确卸载，
    /// 并以代际拒绝迟到回滚，避免触碰后来替换、重编号或被其他会话接管的设备。
    pub fn rollback_unbound_attachment(
        &self,
        session_id: SessionId,
        expected_topology_generation: u64,
        handle: &VirtualDisplayHandle,
        restore_active: Option<&DisplayDescriptor>,
    ) -> Result<bool, AppError> {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.topology_generation != expected_topology_generation {
            return Ok(false);
        }
        let Some(current) = guard.sessions.get(&session_id).and_then(|entry| {
            entry
                .display_slots
                .active_handles()
                .into_iter()
                .find(|active| active == handle)
        }) else {
            return Ok(false);
        };
        if !guard.slot_registry.owns(session_id, &current) {
            return Ok(false);
        }
        let old_displays = guard.config.displays.clone();
        let host_caps = guard.config.capabilities.clone();
        let detached_id = current.display_id;
        let Some(port) = self.virtual_display_port.as_deref() else {
            return Err(AppError::InvalidState(
                "当前主机未启用虚拟显示器能力".to_owned(),
            ));
        };
        let removed = guard
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| AppError::NotFound(session_id.to_string()))?
            .display_slots
            .detach_exact(port, &current)?;
        if !removed {
            return Ok(false);
        }
        guard
            .slot_registry
            .release_detached_handle(session_id, &current);
        let mut refreshed = old_displays;
        if let Some(device_name) = current.device_name() {
            refreshed.retain(|display| {
                !display.is_virtual || !display.name.eq_ignore_ascii_case(device_name)
            });
        } else {
            refreshed.retain(|display| display.id != detached_id || !display.is_virtual);
        }
        if let Some(previous_id) = restore_active.and_then(|expected| {
            (!expected.name.trim().is_empty())
                .then_some(expected.name.as_str())
                .and_then(|name| {
                    let mut matches = refreshed
                        .iter()
                        .filter(|display| display.name.eq_ignore_ascii_case(name));
                    let id = matches.next()?.id;
                    matches.next().is_none().then_some(id)
                })
        }) && let Some(entry) = guard.sessions.get_mut(&session_id)
            && entry.record.active_display_id == detached_id
        {
            let profile = entry
                .display_slots
                .subscribed_displays()
                .get(&detached_id)
                .cloned()
                .unwrap_or_else(|| entry.record.current_profile.clone());
            entry.display_slots.unsubscribe_display(detached_id);
            entry
                .display_slots
                .subscribe_display(previous_id, profile)?;
            entry.record.active_display_id = previous_id;
            entry.explicit_display_selection_revision =
                entry.explicit_display_selection_revision.wrapping_add(1);
            entry.pending_explicit_display_selection_revision = None;
        }
        Self::apply_displays_locked(&mut guard, refreshed.clone(), &[], true);
        if let Some(entry) = guard.sessions.get_mut(&session_id) {
            reconcile_restored_displays(entry, &[detached_id], &host_caps, &refreshed)?;
        }
        Ok(true)
    }

    /// 独立重绑也要使并发枚举的旧代际失效，避免后续快照覆盖主流编号。
    pub fn rebind_virtual_display_id(
        &self,
        session_id: SessionId,
        old_display_id: u16,
        new_display_id: u16,
    ) -> bool {
        if old_display_id == new_display_id {
            return false;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.sessions.get_mut(&session_id) else {
            return false;
        };
        if !Self::rebind_locked(entry, old_display_id, new_display_id) {
            return false;
        }
        guard.bump_topology_generation();
        true
    }

    /// 重绑与拓扑提交共享已有锁，避免中途释放锁暴露不一致的订阅与主流编号。
    fn rebind_locked(
        entry: &mut ActiveHostSession,
        old_display_id: u16,
        new_display_id: u16,
    ) -> bool {
        let rebound = entry
            .display_slots
            .rebind_display_id(old_display_id, new_display_id);
        if rebound {
            entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
            if entry.record.active_display_id == old_display_id {
                entry.record.remap_active_display(new_display_id);
                if new_display_id != old_display_id {
                    // 独立重绑将逻辑活跃 ID 迁至新编号，同步推进修订号并清除旧编号排队显式切屏标记，
                    // 避免过期的旧 ID 切屏任务继续持有或清除 pending 围栏。
                    entry.explicit_display_selection_revision =
                        entry.explicit_display_selection_revision.wrapping_add(1);
                    entry.pending_explicit_display_selection_revision = None;
                }
            }
        }
        rebound
    }
}
