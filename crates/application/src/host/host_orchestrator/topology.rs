//! 被控端编排器受控拓扑变更、漂移提交与挂载基线查询。
//!
//! @author kongweiguang

use super::{
    ControlledTopologyTransitionGuard, HostInternalState, HostSessionOrchestrator,
    displays_have_identity_change, validate_display_descriptors,
};
use crate::{
    host::{
        control_router::recompute_session_negotiation,
        display_slots::rewrite_handle_device_rebinding,
        virtual_display_registry::extract_physical_displays,
    },
    ports::media::VirtualDisplayHandle,
};
use nndesk_domain::SessionId;
use nndesk_protocol::{DisplayDescriptor, StreamNegotiation};
use std::sync::Arc;

impl HostSessionOrchestrator {
    /// 判断指定会话当前是否仍处于活跃会话表中。
    pub fn is_session_active(&self, session_id: SessionId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sessions
            .contains_key(&session_id)
    }

    /// 开启一次受控显示拓扑变更围栏，持有期间后台漂移提交将被延后直至守卫析构。
    ///
    /// 设计原因：挂载独占虚拟屏、卸载或还原拓扑期间若并发执行后台分辨率漂移探测，
    /// 会提前推进 `topology_generation` 使显式提交失配，并把尚未对齐的 `(display_id, device_name)`
    /// 写入 `DisplayInputTopologyCache` 触发不可逆冲突隔离。
    pub fn begin_controlled_topology_transition(
        self: &Arc<Self>,
    ) -> ControlledTopologyTransitionGuard {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.controlled_topology_transitions =
            guard.controlled_topology_transitions.saturating_add(1);
        ControlledTopologyTransitionGuard {
            orchestrator: Arc::clone(self),
        }
    }

    /// 登记一个有限的待重置时间窗，允许后续一次检测到显示器身份变化的漂移提交重置注入器拓扑映射。
    ///
    /// 取舍：多个受控变更重叠时取最晚截止时刻，避免短窗口提前覆盖长窗口。
    pub fn mark_controlled_topology_reset_pending(&self, window: std::time::Duration) {
        let candidate = std::time::Instant::now() + window;
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.controlled_topology_reset_deadline = match guard.controlled_topology_reset_deadline {
            Some(prev) => Some(prev.max(candidate)),
            None => Some(candidate),
        };
    }

    /// 查询当前是否仍有受控显示拓扑变更在途。
    pub fn is_controlled_topology_transition_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .controlled_topology_transitions
            > 0
    }

    /// 异步分辨率漂移枚举完成后的条件提交：
    /// 仅当 `session_id` 仍有效、`topology_generation == expected_generation` 且无在途受控拓扑变更时才提交；
    /// 若存在未过期的受控变更待重置窗口且本次检测到显示器身份变化，则仅放行一次 `allow_injector_reset = true`
    /// 并立即消费截止时刻，防止后续常规漂移误清注入器冲突隔离。
    pub fn try_commit_drifted_displays(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        displays: Vec<DisplayDescriptor>,
    ) -> Option<u64> {
        if !validate_display_descriptors(&displays) {
            return None;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.topology_generation != expected_generation {
            return None;
        }
        if !guard.sessions.contains_key(&session_id) {
            return None;
        }
        if guard.controlled_topology_transitions > 0 {
            return None;
        }
        let allow_injector_reset = match guard.controlled_topology_reset_deadline {
            Some(deadline) if std::time::Instant::now() >= deadline => {
                guard.controlled_topology_reset_deadline = None;
                false
            }
            Some(_) if displays_have_identity_change(&guard.config.displays, &displays) => {
                guard.controlled_topology_reset_deadline = None;
                true
            }
            _ => false,
        };
        let rebindings = self.take_port_device_rebindings();
        Some(Self::apply_displays_locked(
            &mut guard,
            displays,
            &rebindings,
            allow_injector_reset,
        ))
    }

    /// 锁内原子刷新缓存拓扑、对齐全部活跃/暂存虚拟屏编号、重算活跃会话协商参数并递增拓扑代际。
    ///
    /// 设备名重绑定必须严格先于 `reconcile_display_ids` 应用：PnP 重启后旧 `\\.\DISPLAY#`
    /// 可能已被新屏占用，若先按编号/旧名对齐会把句柄和订阅误绑到另一块显示输出。
    pub(super) fn apply_displays_locked(
        guard: &mut HostInternalState,
        displays: Vec<DisplayDescriptor>,
        rebindings: &[(String, String)],
        allow_injector_reset: bool,
    ) -> u64 {
        let physical = extract_physical_displays(&displays);
        if !physical.is_empty() {
            guard.last_physical_displays = physical;
        }
        for entry in guard.sessions.values_mut() {
            entry.display_slots.apply_device_rebindings(rebindings);
        }
        for handle in &mut guard.retained_virtual_displays {
            rewrite_handle_device_rebinding(handle, rebindings);
        }
        let host_caps = guard.config.capabilities.clone();
        for entry in guard.sessions.values_mut() {
            let remapped = entry.display_slots.reconcile_display_ids(&displays);
            if !remapped.is_empty() {
                entry.record.subscribed_displays =
                    entry.display_slots.subscribed_displays().clone();
                if let Some(&(_, new_active)) = remapped
                    .iter()
                    .find(|&&(old_id, _)| old_id == entry.record.active_display_id)
                {
                    let old_active = entry.record.active_display_id;
                    entry.record.remap_active_display(new_active);
                    if new_active != old_active {
                        // 虚拟屏重映射改变了逻辑活跃 ID，须同步推进显式切屏修订号并作废旧 ID 的排队标记，
                        // 防止此前挂起的 SwitchDisplay(旧虚拟屏 ID) 误清或覆写重映射后的会话状态。
                        entry.explicit_display_selection_revision =
                            entry.explicit_display_selection_revision.wrapping_add(1);
                        entry.pending_explicit_display_selection_revision = None;
                    }
                }
            }
            if displays
                .iter()
                .any(|d| d.id == entry.record.active_display_id)
            {
                recompute_session_negotiation(entry, None, &host_caps, &displays, None);
            }
        }
        // 同步按稳定设备名对齐暂存的常驻虚拟屏句柄编号，防止重编号后旧 ID 被其他虚拟屏复用导致误清。
        for handle in &mut guard.retained_virtual_displays {
            if let Some(dev) = handle.device_name()
                && let Some(live) = displays
                    .iter()
                    .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            {
                handle.display_id = live.id;
            }
        }
        guard.config.displays = displays;
        if allow_injector_reset {
            guard.controlled_topology_reset_deadline = None;
        }
        guard.bump_topology_generation_with_reset(allow_injector_reset)
    }

    /// 读取本次挂载完成后的原始句柄与代际，避免将两次独立读取拼成不同版本的状态。
    pub fn active_display_attachment(
        &self,
        session_id: SessionId,
    ) -> Option<(u64, VirtualDisplayHandle)> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(&session_id)?;
        let mut handles = entry
            .display_slots
            .active_handles()
            .into_iter()
            .filter(|handle| handle.display_id == entry.record.active_display_id);
        let handle = handles.next()?;
        handles
            .next()
            .is_none()
            .then_some((guard.topology_generation, handle))
    }

    /// 核验采集 runner 实际确认的显示器身份与拓扑代际后，更新会话主流及协商编号。
    ///
    /// 设计原因：驱动可能在枚举与切屏确认之间重编号；只有同一拓扑代际中唯一匹配目标设备名的实际编号
    /// 才能进入注入器、拓扑广播与成功回执，过期或身份不符的确认一律拒绝。
    pub fn confirm_topology_display_switch(
        &self,
        session_id: SessionId,
        expected_topology_generation: u64,
        expected_active_display_id: Option<u16>,
        requested_display_id: u16,
        actual_display_id: u16,
        expected_device_name: &str,
    ) -> Option<StreamNegotiation> {
        let expected_name = expected_device_name.trim();
        if expected_name.is_empty() {
            return None;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.topology_generation != expected_topology_generation {
            return None;
        }
        let mut matches = guard
            .config
            .displays
            .iter()
            .filter(|display| display.name.trim().eq_ignore_ascii_case(expected_name));
        let actual = matches.next()?;
        if actual.id != actual_display_id || matches.next().is_some() {
            return None;
        }
        let host_caps = guard.config.capabilities.clone();
        let displays = guard.config.displays.clone();
        let entry = guard.sessions.get_mut(&session_id)?;
        if expected_active_display_id
            .is_some_and(|expected| entry.record.active_display_id != expected)
        {
            return None;
        }
        if actual_display_id != requested_display_id {
            let conflicting_handle = entry
                .display_slots
                .active_handles()
                .into_iter()
                .find(|handle| handle.display_id == requested_display_id)
                .is_some_and(|handle| {
                    handle
                        .device_name()
                        .is_some_and(|name| !name.eq_ignore_ascii_case(expected_name))
                });
            if conflicting_handle {
                return None;
            }
            entry
                .display_slots
                .rebind_display_id(requested_display_id, actual_display_id);
        }
        let old_active = entry.record.active_display_id;
        if old_active != actual_display_id {
            let profile = entry
                .display_slots
                .subscribed_displays()
                .get(&old_active)
                .cloned()
                .unwrap_or_else(|| entry.record.current_profile.clone());
            entry
                .display_slots
                .subscribe_display(actual_display_id, profile)
                .ok()?;
            entry.display_slots.unsubscribe_display(old_active);
            entry.record.active_display_id = actual_display_id;
        }
        entry.record.subscribed_displays = entry.display_slots.subscribed_displays().clone();
        recompute_session_negotiation(entry, None, &host_caps, &displays, None);
        Some(entry.record.negotiated.clone())
    }

    /// 周期广播只同步整份拓扑，不因用户在同一拓扑上手动切屏而失效。
    pub fn session_has_topology(&self, session_id: SessionId, generation: u64) -> bool {
        self.control_target_current(session_id, generation, None)
    }

    /// 手动切屏不推进拓扑代际，异步挂载和关屏还须在同一锁内核对主流目标，避免切回旧屏。
    pub fn control_target_current(
        &self,
        session_id: SessionId,
        generation: u64,
        target: Option<u16>,
    ) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.topology_generation == generation
            && guard
                .sessions
                .get(&session_id)
                .is_some_and(|entry| target.is_none_or(|id| entry.record.active_display_id == id))
    }

    /// 关屏时槽位可能随拓扑提交重新编号，必须从同一代际的会话记录读取真实主流目标。
    pub fn control_switch_target(&self, session_id: SessionId, generation: u64) -> Option<u16> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let active = guard.sessions.get(&session_id)?.record.active_display_id;
        (guard.topology_generation == generation
            && guard
                .config
                .displays
                .iter()
                .any(|display| display.id == active))
        .then_some(active)
    }

    /// 枚举期间可能已关屏或换主屏。全部前置条件与重绑、拓扑提交在同一临界区完成，拒绝时不产生局部写入。
    ///
    /// 重排处理：真实主机在追加虚拟屏时会把既有屏整体重排（A: 2 -> 3、新屏 B 占 2），
    /// 因此这里不再按“目标编号是否已被其他句柄占用”拒绝，而是要求按完整且唯一的设备身份
    /// 先规划出全部句柄的目标编号，再由 `apply_displays_locked` 在同一临界区原子迁移；
    /// 身份缺失/重名、旧编号本身重合或重排后仍重复时计划不成立，保持拒绝，不放宽校验。
    pub fn try_commit_control_displays(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        displays: Vec<DisplayDescriptor>,
        attachment: Option<(&VirtualDisplayHandle, u16)>,
    ) -> Option<u64> {
        self.try_commit_control_displays_with_reset(
            session_id,
            expected_generation,
            displays,
            attachment,
            false,
        )
    }

    /// 与 `try_commit_control_displays` 共用全部前置校验与临界区，仅在显式虚拟屏/独占切换或物理恢复时
    /// 传入 `allow_injector_reset = true`，在同一把状态锁内同步推进 `topology_reset_generation`。
    pub fn try_commit_control_displays_with_reset(
        &self,
        session_id: SessionId,
        expected_generation: u64,
        displays: Vec<DisplayDescriptor>,
        attachment: Option<(&VirtualDisplayHandle, u16)>,
        allow_injector_reset: bool,
    ) -> Option<u64> {
        if !validate_display_descriptors(&displays) {
            return None;
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.topology_generation != expected_generation {
            return None;
        }
        let entry = guard.sessions.get_mut(&session_id)?;
        if let Some((handle, target)) = attachment {
            let handles = entry.display_slots.active_handles();
            let selected = displays.iter().find(|display| display.id == target)?;
            if entry.record.active_display_id != handle.display_id
                || !handles.contains(handle)
                || !selected.is_virtual
                || handle
                    .device_name()
                    .is_some_and(|name| !name.eq_ignore_ascii_case(&selected.name))
            {
                return None;
            }
            let plan = entry.display_slots.plan_display_rebind(&displays)?;
            let planned = plan
                .iter()
                .find(|(old, _)| *old == handle.display_id)
                .map(|(_, new)| *new)?;
            if planned != target {
                return None;
            }
        }
        let rebindings = self.take_port_device_rebindings();
        Some(Self::apply_displays_locked(
            &mut guard,
            displays,
            &rebindings,
            allow_injector_reset,
        ))
    }

    /// 在同一次临界区内读取会话主流身份、协商参数、当前拓扑与已登记句柄，供挂载尝试建立失败回滚基线。
    ///
    /// 设计原因：主流编号可能被后续热插拔屏复用，只记编号会在失败回滚时切到另一块屏；
    /// 基线必须同时携带设备身份、协商参数与拓扑快照，回滚才能按操作类型精确还原。
    pub fn display_attach_baseline(
        &self,
        session_id: SessionId,
    ) -> Option<(Option<DisplayDescriptor>, Vec<VirtualDisplayHandle>)> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(&session_id)?;
        let active = guard
            .config
            .displays
            .iter()
            .find(|display| display.id == entry.record.active_display_id)
            .cloned();
        Some((active, entry.display_slots.active_handles()))
    }

    /// 读取完整挂载基线（含当前拓扑快照与会话协商参数），供 `PendingDisplayAttach` 区分原地 resize 回滚。
    pub(super) fn display_attach_full_baseline(
        &self,
        session_id: SessionId,
    ) -> Option<super::pending_attach::DisplayAttachFullBaseline> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let entry = guard.sessions.get(&session_id)?;
        let active = guard
            .config
            .displays
            .iter()
            .find(|display| display.id == entry.record.active_display_id)
            .cloned();
        Some(super::pending_attach::DisplayAttachFullBaseline {
            restore_active: active,
            before: entry.display_slots.active_handles(),
            before_displays: guard.config.displays.clone(),
            restore_negotiated: entry.record.negotiated.clone(),
        })
    }

    /// 取出最近一次虚拟屏挂载/改分辨率操作分类，供 `PendingDisplayAttach` 在控制消息执行后记录。
    pub(super) fn take_last_virtual_display_attach_op(
        &self,
        session_id: SessionId,
    ) -> Option<crate::host::display_slots::VirtualDisplayAttachOp> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .sessions
            .get_mut(&session_id)
            .and_then(|entry| entry.display_slots.take_last_attach_op())
    }
}
