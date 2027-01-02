//! 单会话虚拟显示器挂载、重绑规划与唯一编号保障。
//!
//! @author kongweiguang

use super::{
    SessionVirtualDisplaySlots, VirtualDisplayAttachOp, reserved_display_id,
    unique_virtual_display_id,
};
use crate::{
    error::AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_domain::{MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_TOTAL_DISPLAYS, VirtualDisplayMode};
use nndesk_protocol::DisplayDescriptor;

impl SessionVirtualDisplaySlots {
    /// 保留原有同步入口并委托给可记录已拆句柄的内部实现。
    pub fn attach_virtual_display(
        &mut self,
        port: &dyn VirtualDisplayPort,
        physical_display_count: usize,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let (result, _) =
            self.attach_virtual_display_recording_detached(port, physical_display_count, spec);
        result.map(|(handle, _)| handle)
    }

    /// 在仅持有 `virtual_display_op_lock` 的 Phase 2 副本上执行虚拟屏硬件挂载，并返回途中已成功卸载的旧句柄列表。
    ///
    /// 设计原因：即使后续创建新屏失败，调用方仍可在 Phase 3 短锁中精确同步已卸载旧屏的内存状态；
    /// 成功时则仅把变更增量合并回权威 `SessionVirtualDisplaySlots`，绝不覆盖 Phase 2 期间的并发订阅变动。
    pub(crate) fn attach_virtual_display_recording_detached(
        &mut self,
        port: &dyn VirtualDisplayPort,
        physical_display_count: usize,
        spec: VirtualDisplaySpec,
    ) -> (
        Result<(VirtualDisplayHandle, VirtualDisplayAttachOp), AppError>,
        Vec<VirtualDisplayHandle>,
    ) {
        let mut detached_handles = Vec::new();
        let requested_slot = spec.slot;
        let width = spec.width;
        let height = spec.height;
        let refresh_hz = spec.refresh_hz;
        let mode = spec.mode;
        if width == 0 || height == 0 || refresh_hz == 0 {
            return (
                Err(AppError::InvalidState(
                    "虚拟显示器宽高与刷新率均必须大于 0".to_owned(),
                )),
                detached_handles,
            );
        }

        let res = match mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                // 切入独占超级屏前，先按槽位逆序安全卸下所有已挂载的扩展虚拟屏。
                if let Err(err) =
                    self.detach_all_extend_slots_recording(port, &mut detached_handles)
                {
                    return (Err(err), detached_handles);
                }
                let mut replaced = false;
                if let Some(prev_super) = self.super_screen.clone() {
                    match port.resize_virtual_display(&prev_super, width, height, refresh_hz) {
                        Ok(Some(mut resized)) => {
                            if resized.slot != prev_super.slot
                                || resized.device_name().is_none_or(|d| d.trim().is_empty())
                            {
                                return (
                                    Err(AppError::InvalidState(format!(
                                        "独占虚拟屏原地改分辨率返回句柄无效（期望槽位 {}，实际槽位 {}）",
                                        prev_super.slot, resized.slot
                                    ))),
                                    detached_handles,
                                );
                            }
                            resized.display_id = prev_super.display_id;
                            resized.mode = VirtualDisplayMode::SuperScreenExclusive;
                            self.super_screen = Some(resized.clone());
                            let op = VirtualDisplayAttachOp::InPlaceResize {
                                previous: prev_super,
                                current: resized.clone(),
                            };
                            self.last_attach_op = Some(op.clone());
                            return (Ok((resized, op)), detached_handles);
                        }
                        Ok(None) => {}
                        Err(err) => return (Err(err), detached_handles),
                    }
                    replaced = true;
                    match self.detach_by_display_id(port, prev_super.display_id) {
                        Ok(removed) => detached_handles.push(removed),
                        Err(err) => return (Err(err), detached_handles),
                    }
                }
                let mut handle = match port.attach_virtual_display(
                    VirtualDisplaySpec::super_screen(width, height, refresh_hz),
                ) {
                    Ok(handle) => handle,
                    Err(err) => return (Err(err), detached_handles),
                };
                handle.mode = VirtualDisplayMode::SuperScreenExclusive;
                self.super_screen = Some(handle.clone());
                let op = if replaced {
                    VirtualDisplayAttachOp::Replace {
                        handle: handle.clone(),
                    }
                } else {
                    VirtualDisplayAttachOp::Create {
                        handle: handle.clone(),
                    }
                };
                self.last_attach_op = Some(op.clone());
                Ok((handle, op))
            }
            VirtualDisplayMode::Extend => {
                let target_slot = match self.resolve_extend_slot(requested_slot) {
                    Ok(slot) => slot,
                    Err(err) => return (Err(err), detached_handles),
                };
                let replacing_same_slot = self.extend_slots.contains_key(&target_slot);

                if !replacing_same_slot {
                    if self.extend_slots.len() >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                        return (
                            Err(AppError::InvalidState(format!(
                                "扩展虚拟显示器数量已达上限（最多 {MAX_EXTEND_VIRTUAL_DISPLAYS} 块）"
                            ))),
                            detached_handles,
                        );
                    }
                    let total_after =
                        physical_display_count.saturating_add(self.extend_slots.len() + 1);
                    if total_after > MAX_TOTAL_DISPLAYS {
                        return (
                            Err(AppError::InvalidState(format!(
                                "显示器总数已达上限（物理屏 {physical_display_count} 块 + 虚拟屏最多合计 {MAX_TOTAL_DISPLAYS} 块）"
                            ))),
                            detached_handles,
                        );
                    }
                    if let Some(prev_super) = self.super_screen.clone() {
                        match self.detach_by_display_id(port, prev_super.display_id) {
                            Ok(removed) => detached_handles.push(removed),
                            Err(err) => return (Err(err), detached_handles),
                        }
                    }
                } else if let Some(existing) = self.extend_slots.get(&target_slot).cloned() {
                    match port.resize_virtual_display(&existing, width, height, refresh_hz) {
                        Ok(Some(mut resized)) => {
                            if resized.slot != existing.slot
                                || resized.device_name().is_none_or(|d| d.trim().is_empty())
                            {
                                return (
                                    Err(AppError::InvalidState(format!(
                                        "扩展虚拟屏原地改分辨率返回句柄无效（期望槽位 {}，实际槽位 {}）",
                                        existing.slot, resized.slot
                                    ))),
                                    detached_handles,
                                );
                            }
                            resized.display_id = existing.display_id;
                            resized.mode = VirtualDisplayMode::Extend;
                            self.extend_slots.insert(target_slot, resized.clone());
                            let op = VirtualDisplayAttachOp::InPlaceResize {
                                previous: existing,
                                current: resized.clone(),
                            };
                            self.last_attach_op = Some(op.clone());
                            return (Ok((resized, op)), detached_handles);
                        }
                        Ok(None) => {}
                        Err(err) => return (Err(err), detached_handles),
                    }
                    // 仅更新同一槽位自身的旧句柄，绝不触碰其他槽位的扩展虚拟屏！
                    match port.detach_virtual_display(&existing) {
                        Ok(()) | Err(AppError::NotFound(_)) => {
                            let old_id = existing.display_id;
                            self.subscribed_displays.remove(&old_id);
                            self.extend_slots.remove(&target_slot);
                            detached_handles.push(existing);
                        }
                        Err(err) => return (Err(err), detached_handles),
                    }
                }

                let mut handle = match port.attach_virtual_display(VirtualDisplaySpec::extend(
                    target_slot,
                    width,
                    height,
                    refresh_hz,
                )) {
                    Ok(handle) => handle,
                    Err(err) => return (Err(err), detached_handles),
                };
                let invalid = if usize::from(handle.slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                    Some(AppError::InvalidState(format!(
                        "驱动返回的扩展虚拟显示器槽位 #{} 越界",
                        handle.slot
                    )))
                } else if self.extend_slots.contains_key(&handle.slot) {
                    Some(AppError::Conflict(format!(
                        "驱动返回的扩展虚拟显示器槽位 #{} 已被占用",
                        handle.slot
                    )))
                } else {
                    None
                };
                if let Some(error) = invalid {
                    if self.is_distinct_device(&handle)
                        && let Err(rollback) = port.detach_virtual_display(&handle)
                        && !matches!(rollback, AppError::NotFound(_))
                    {
                        return (
                            Err(AppError::Internal(format!(
                                "{error}，新屏回滚失败：{rollback}"
                            ))),
                            detached_handles,
                        );
                    }
                    return (Err(error), detached_handles);
                }
                handle.mode = VirtualDisplayMode::Extend;
                self.extend_slots.insert(handle.slot, handle.clone());
                let op = if replacing_same_slot {
                    VirtualDisplayAttachOp::Replace {
                        handle: handle.clone(),
                    }
                } else {
                    VirtualDisplayAttachOp::Create {
                        handle: handle.clone(),
                    }
                };
                self.last_attach_op = Some(op.clone());
                Ok((handle, op))
            }
        };
        (res, detached_handles)
    }

    /// 驱动只按槽位给出临时编号（Windows IddCx 为 `slot + 1`），第二块屏的临时号会与第一块已重绑的真实号，
    /// 甚至与在线物理屏编号重复。等待真实身份回填期间按槽位改用高位保留号，使重绑与退订只命中本次新屏，
    /// 既不迁移原屏编号与订阅，也不会因同号让 `active_handles` 无法定位当前主流。
    /// 占位号只存在于会话内部，真实编号回填后即失效，因此不写入对外拓扑，也不参与跨会话归属。
    pub(crate) fn ensure_unique_display_id(
        &mut self,
        handle: &VirtualDisplayHandle,
        live: &[DisplayDescriptor],
    ) -> VirtualDisplayHandle {
        // 先摘出本次登记的句柄，避免把自身编号当作冲突来源。
        let stored = match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => self.super_screen.take(),
            VirtualDisplayMode::Extend => self.extend_slots.remove(&handle.slot),
        };
        let Some(mut updated) = stored else {
            return handle.clone();
        };
        let own_device = updated.device_name().map(str::to_owned);
        let taken = |id: u16| {
            live.iter().any(|display| {
                display.id == id
                    && !(display.is_virtual
                        && own_device
                            .as_deref()
                            .is_some_and(|dev| dev.eq_ignore_ascii_case(&display.name)))
            }) || self
                .super_screen
                .iter()
                .chain(self.extend_slots.values())
                .any(|item| item.display_id == id)
        };
        if taken(updated.display_id)
            && let Some(reserved) = reserved_display_id(updated.slot, taken)
        {
            updated.display_id = reserved;
        }
        match updated.mode {
            VirtualDisplayMode::SuperScreenExclusive => self.super_screen = Some(updated.clone()),
            VirtualDisplayMode::Extend => {
                self.extend_slots.insert(updated.slot, updated.clone());
            }
        }
        if let Some(op) = self.last_attach_op.as_mut() {
            match op {
                VirtualDisplayAttachOp::Create { handle: h }
                | VirtualDisplayAttachOp::Replace { handle: h }
                | VirtualDisplayAttachOp::InPlaceResize { current: h, .. }
                    if h.slot == updated.slot
                        && h.mode == updated.mode
                        && h.token == updated.token =>
                {
                    h.display_id = updated.display_id;
                }
                _ => {}
            }
        }
        updated
    }

    /// 为本次拓扑提交规划旧编号到真实编号的完整对应关系，只按稳定设备身份匹配。
    ///
    /// 设计原因：真实主机会在追加虚拟屏时把既有屏整体重排（例如 A: 2 -> 3、新屏 B 占用 2）。
    /// 若提交前只判断“目标编号是否已被其他句柄占用”，合法重排会被永久拒绝；而直接放宽又会让
    /// 两块屏绑到同一编号。这里先要求每个可定位句柄在枚举中恰有一块同名虚拟屏，再要求规划后的
    /// 编号两两不同；旧句柄编号本身重合或目标编号仍重复时返回 `None`，由调用方保持拒绝且不产生局部写入。
    /// 约束：调用方确认计划后才交给 `apply_displays_locked` 在同一临界区完成原子迁移，本方法不修改任何状态。
    pub(crate) fn plan_display_rebind(
        &self,
        displays: &[DisplayDescriptor],
    ) -> Option<Vec<(u16, u16)>> {
        let mut plan = Vec::new();
        for handle in self.super_screen.iter().chain(self.extend_slots.values()) {
            let target = handle
                .device_name()
                .and_then(|name| unique_virtual_display_id(displays, name));
            plan.push((handle.display_id, target.unwrap_or(handle.display_id)));
        }
        let mut olds: Vec<u16> = plan.iter().map(|(old, _)| *old).collect();
        let mut finals: Vec<u16> = plan.iter().map(|(_, new)| *new).collect();
        olds.sort_unstable();
        olds.dedup();
        finals.sort_unstable();
        finals.dedup();
        (olds.len() == plan.len() && finals.len() == plan.len()).then_some(plan)
    }

    /// 以挂载前后的“槽位 + 工作模式 + 令牌”差集定位本次请求新建的句柄。
    ///
    /// 设计原因：驱动临时编号会在重排或重绑后失效，不能用作身份；只有在差集恰为一个句柄时才返回，
    /// 多个同时新增（并发请求或状态已污染）时由调用方放弃定向回收，交给会话级还原处理。
    pub(crate) fn newly_attached_handle(
        before: &[VirtualDisplayHandle],
        after: &[VirtualDisplayHandle],
    ) -> Option<VirtualDisplayHandle> {
        let mut created = after.iter().filter(|handle| {
            !before.iter().any(|old| {
                old.slot == handle.slot && old.mode == handle.mode && old.token == handle.token
            })
        });
        let first = created.next()?;
        created.next().is_none().then(|| first.clone())
    }
}
