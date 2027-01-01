//! 跨会话虚拟显示器硬件槽位归属表与拓扑清理纯函数。
//!
//! 设计约束：统一追踪每个扩展槽位 `0..3` 与 `SuperScreenExclusive` 的权威 `SessionId`，
//! 防止滞后到达的旧会话清理或跨会话并发请求误拆其他活跃会话已接管的虚拟屏。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use nndesk_domain::{MAX_EXTEND_VIRTUAL_DISPLAYS, SessionId, VirtualDisplayMode};
use nndesk_protocol::DisplayDescriptor;

use crate::{
    error::AppError,
    host::display_slots::{AUTO_VIRTUAL_DISPLAY_SLOT, SessionVirtualDisplaySlots},
    ports::media::VirtualDisplayHandle,
};

/// 跨会话虚拟显示器硬件槽位与独占超级屏归属登记表。
#[derive(Clone, Debug, Default)]
pub(crate) struct VirtualDisplaySlotRegistry {
    extend_slot_owners: BTreeMap<u8, SessionId>,
    super_screen_owner: Option<SessionId>,
    pub(super) pending_revocations: Vec<VirtualDisplayHandle>,
}

impl VirtualDisplaySlotRegistry {
    /// 创建空的跨会话虚拟屏槽位归属表。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 返回当前由其他活跃会话（`!= session_id`）占用的全部扩展虚拟屏槽位集合。
    pub(crate) fn occupied_slots_excluding(&self, session_id: SessionId) -> BTreeSet<u8> {
        self.extend_slot_owners
            .iter()
            .filter_map(|(&slot, &owner)| (owner != session_id).then_some(slot))
            .collect()
    }

    /// 判断是否存在其他活跃会话正持有独占超级屏。
    pub(crate) fn has_other_session_super_screen(&self, session_id: SessionId) -> bool {
        self.super_screen_owner
            .is_some_and(|owner| owner != session_id)
    }

    /// 判断是否存在其他活跃会话正持有超级屏或任意扩展虚拟屏。
    pub(crate) fn has_other_session_virtual_displays(&self, session_id: SessionId) -> bool {
        self.super_screen_owner
            .is_some_and(|owner| owner != session_id)
            || self
                .extend_slot_owners
                .values()
                .any(|&owner| owner != session_id)
    }

    /// 为指定会话解析并校验目标虚拟屏槽位，拦截跨会话槽位冲突与独占超级屏抢占。
    pub(crate) fn resolve_slot_for_session(
        &self,
        session_slots: &SessionVirtualDisplaySlots,
        session_id: SessionId,
        requested_slot: u8,
        mode: VirtualDisplayMode,
    ) -> Result<u8, AppError> {
        match mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                if self.has_other_session_virtual_displays(session_id) {
                    return Err(AppError::Conflict(
                        "当前其他活跃远控会话正占用虚拟显示器，禁止抢占独占超级屏".to_owned(),
                    ));
                }
                Ok(0)
            }
            VirtualDisplayMode::Extend => {
                if self
                    .super_screen_owner
                    .is_some_and(|owner| owner != session_id)
                {
                    return Err(AppError::Conflict(
                        "当前已有其他远控会话处于独占超级屏模式，无法并发挂载扩展虚拟屏".to_owned(),
                    ));
                }
                let occupied_by_others = self.occupied_slots_excluding(session_id);
                if requested_slot == AUTO_VIRTUAL_DISPLAY_SLOT {
                    for candidate in 0..(MAX_EXTEND_VIRTUAL_DISPLAYS as u8) {
                        if !session_slots.has_extend_slot(candidate)
                            && !occupied_by_others.contains(&candidate)
                        {
                            return Ok(candidate);
                        }
                    }
                    return Err(AppError::InvalidState(format!(
                        "扩展虚拟显示器数量已达上限（最多 {MAX_EXTEND_VIRTUAL_DISPLAYS} 块）"
                    )));
                }
                if usize::from(requested_slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                    return Err(AppError::InvalidState(format!(
                        "扩展虚拟显示器槽位 #{requested_slot} 越界（仅允许 0..{}）",
                        MAX_EXTEND_VIRTUAL_DISPLAYS - 1
                    )));
                }
                if occupied_by_others.contains(&requested_slot) {
                    return Err(AppError::Conflict(format!(
                        "虚拟显示器槽位 #{requested_slot} 正被另一活跃会话占用"
                    )));
                }
                Ok(requested_slot)
            }
        }
    }

    /// 在驱动挂载成功后登记槽位或独占超级屏的最新权威归属。
    pub(crate) fn record_attached(&mut self, session_id: SessionId, handle: &VirtualDisplayHandle) {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                self.extend_slot_owners
                    .retain(|_, owner| *owner != session_id);
                self.super_screen_owner = Some(session_id);
            }
            VirtualDisplayMode::Extend => {
                if self.super_screen_owner == Some(session_id) {
                    self.super_screen_owner = None;
                }
                self.extend_slot_owners.insert(handle.slot, session_id);
            }
        }
    }

    /// 判断指定句柄当前是否仍归该会话所有，供定向回收避免误拆已被接管的槽位或屏幕。
    pub(crate) fn owns(&self, session_id: SessionId, handle: &VirtualDisplayHandle) -> bool {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => self.super_screen_owner == Some(session_id),
            VirtualDisplayMode::Extend => {
                self.extend_slot_owners.get(&handle.slot) == Some(&session_id)
            }
        }
    }

    /// 释放单个已卸载句柄的归属记录，返回该句柄释放前是否确属本会话所有。
    pub(crate) fn release_detached_handle(
        &mut self,
        session_id: SessionId,
        handle: &VirtualDisplayHandle,
    ) -> bool {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                if self.super_screen_owner == Some(session_id) {
                    self.super_screen_owner = None;
                    true
                } else {
                    false
                }
            }
            VirtualDisplayMode::Extend => {
                if self.extend_slot_owners.get(&handle.slot) == Some(&session_id) {
                    self.extend_slot_owners.remove(&handle.slot);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// 在会话退出或 `RestoreDisplays` 时原子认领仍归属 `session_id` 的虚拟屏句柄并解除登记；
    /// 若某槽位已被新会话接管，则自动跳过该句柄防止滞后清理误还原新会话屏幕。
    pub(crate) fn claim_owned_handles_for_teardown(
        &mut self,
        session_id: SessionId,
        slots: &mut SessionVirtualDisplaySlots,
    ) -> Vec<VirtualDisplayHandle> {
        let (super_handle, extend_handles) = slots.take_all_handles_for_teardown();
        let mut owned = Vec::new();
        if let Some(handle) = super_handle
            && self.super_screen_owner == Some(session_id)
        {
            self.super_screen_owner = None;
            owned.push(handle);
        }
        for (slot, handle) in extend_handles {
            if self.extend_slot_owners.get(&slot) == Some(&session_id) {
                self.extend_slot_owners.remove(&slot);
                owned.push(handle);
            }
        }
        owned
    }

    /// 整机退出由端口统一清理，不能把此前的强制撤销重试带到下一轮运行。
    pub(crate) fn clear_all(&mut self) {
        self.extend_slot_owners.clear();
        self.super_screen_owner = None;
        self.pending_revocations.clear();
    }
}

/// 从显示器列表中提取全部非虚拟物理显示器，并确保非空时至少有一块标记为主屏供恢复兜底。
pub(crate) fn extract_physical_displays(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    let mut physical: Vec<DisplayDescriptor> =
        displays.iter().filter(|d| !d.is_virtual).cloned().collect();
    if !physical.is_empty() && !physical.iter().any(|d| d.is_primary) {
        physical[0].is_primary = true;
    }
    physical
}

/// 从缓存拓扑中剔除刚卸载的虚拟显示器 `display_id`；若独占超级屏退出导致列表为空则回填最近已知物理屏快照。
pub(crate) fn purge_detached_virtual_displays(
    current_displays: &mut Vec<DisplayDescriptor>,
    last_physical: &[DisplayDescriptor],
    detached_ids: &[u16],
) {
    if detached_ids.is_empty() {
        return;
    }
    current_displays.retain(|d| !(d.is_virtual && detached_ids.contains(&d.id)));
    if current_displays.is_empty() && !last_physical.is_empty() {
        *current_displays = last_physical.to_vec();
    } else if !current_displays.is_empty() && !current_displays.iter().any(|d| d.is_primary) {
        if let Some(first_phys) = current_displays.iter_mut().find(|d| !d.is_virtual) {
            first_phys.is_primary = true;
        } else {
            current_displays[0].is_primary = true;
        }
    }
}

/// 按稳定设备名在最新拓扑中解析实际被卸载虚拟屏的真实 `display_id`，避免重编号后按旧数字 ID 误清复用该编号的其他虚拟屏。
pub(super) fn resolve_detached_display_ids_in_topology(
    current_displays: &[DisplayDescriptor],
    detached_handles: &[VirtualDisplayHandle],
) -> Vec<u16> {
    let mut ids = Vec::with_capacity(detached_handles.len());
    for handle in detached_handles {
        let Some(dev) = handle.device_name() else {
            continue;
        };
        if let Some(id) = current_displays
            .iter()
            .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            .map(|d| d.id)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// 单屏关闭与断开清理共用判定，避免将 Windows 设备路径、macOS 显示标识或复合令牌当作不透明令牌。
pub(super) fn is_opaque_display_token(token: &str) -> bool {
    let token = token.trim();
    !token.is_empty() && !token.contains(['=', '\\', '/', ':'])
}

/// 按稳定身份去重，同一槽位先后出现的不同设备都必须保留，避免丢失卸载句柄。
pub(super) fn retain_unique(
    pending: &mut Vec<VirtualDisplayHandle>,
    handles: Vec<VirtualDisplayHandle>,
) {
    for handle in handles {
        let same_identity = pending.iter().any(|existing| {
            (!handle.token.is_empty() && existing.token == handle.token)
                || handle.device_name().is_some_and(|dev| {
                    existing
                        .device_name()
                        .is_some_and(|name| name.eq_ignore_ascii_case(dev))
                })
        });
        if !same_identity {
            pending.push(handle);
        }
    }
}

/// 旧式不透明令牌仅在刚认领的独占主屏与完整快照吻合时允许按编号回填物理屏。
pub(super) fn exclusive_snapshot(
    handles: &[VirtualDisplayHandle],
    displays: &[DisplayDescriptor],
) -> Option<DisplayDescriptor> {
    match (handles, displays) {
        ([handle], [display])
            if handle.mode == VirtualDisplayMode::SuperScreenExclusive
                && is_opaque_display_token(&handle.token)
                && display.is_virtual
                && display.is_primary
                && display.id == handle.display_id =>
        {
            Some(display.clone())
        }
        _ => None,
    }
}
