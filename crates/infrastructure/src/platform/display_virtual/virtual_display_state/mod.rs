//! 虚拟显示器跨进程恢复状态原子落盘（`virtual_display_state.json`）、所有权内存状态簿与驱动模式匹配模块。
//!
//! @author kongweiguang

mod matching;
mod recovery;
mod virtual_display_restore_tracker;

use std::collections::{BTreeSet, HashMap};

pub use matching::{
    format_disp_change_error, pick_plugged_virtual_adapter, probe_from_adapters,
    rank_usable_virtual_adapters, rank_usable_virtual_adapters_with_preference,
    select_best_display_mode,
};
use nndesk_application::ports::media::VirtualDisplayHandle;
pub use nndesk_domain::{VirtualDisplayDriverKind, classify_virtual_driver};
pub use recovery::virtual_display_state_path;
pub(crate) use recovery::verify_idd_recovery_without_relight;
pub(crate) use recovery::{
    PersistedVirtualDisplayState, drain_all_virtual_displays_on_port, load_persisted_state,
    recovered_index_unconfirmed, recovery_error, remove_persisted_state, save_persisted_state,
    unconfirmed_recovered_index_error, verify_idd_recovery,
};
use serde::{Deserialize, Serialize};
pub use virtual_display_restore_tracker::{
    DeviceSettingEntry, DisplayRestoreSnapshot, DisplayRestoreTracker, device_name_from_token,
    slot_from_token,
};

pub use crate::platform::virtual_display_topology::{
    TopologyRestoreOp, TopologyRestorePlan, compute_primary_switch_shifts,
    is_device_currently_attached, is_virtual_topology_entry, plan_primary_detach_promotion,
    plan_topology_restore, plan_topology_restore_preserving_virtuals,
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::DisplayTopologySnapshot,
        virtual_display_ccd_restore::CcdActiveTopologySnapshot,
        win_idd_driver::{MAX_EXTENDED_VIRTUAL_DISPLAYS, PluggedIddSlot},
    },
};

/// 跨进程共享的虚拟显示器拓扑恢复状态文件名。
pub const VIRTUAL_DISPLAY_STATE_FILENAME: &str = "virtual_display_state.json";

/// 持久化拓扑恢复状态文件的当前 schema 版本号。
pub const VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION: u32 = 1;

const MAX_PERSISTED_STATE_BYTES: u64 = 2 * 1024 * 1024;

/// 构造统一的虚拟显示器状态错误对象。
fn state_err(reason: impl Into<String>) -> InfraError {
    InfraError::VirtualDisplay {
        reason: reason.into(),
    }
}

/// 虚拟显示器槽位的所有权角色：隔离无头自动主屏、防窥真熄屏接管与用户手动扩展/超级屏。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayOwnerKind {
    #[default]
    UserManual,
    HeadlessPrimary,
    PrivacyTakeover,
}

/// 进程内虚拟显示器活跃槽位、所有权与引用计数状态簿。
#[derive(Default)]
pub(crate) struct VirtualDisplayRuntimeState {
    pub(crate) active_handles: Vec<VirtualDisplayHandle>,
    pub(crate) active_idd_slots: Vec<PluggedIddSlot>,
    pub(crate) in_process_slots: Vec<u8>,
    pub(crate) slot_owners: HashMap<u8, VirtualDisplayOwnerKind>,
    pub(crate) baseline_snapshot: Option<DisplayTopologySnapshot>,
    pub(crate) baseline_ccd_snapshot: Option<CcdActiveTopologySnapshot>,
    pub(crate) headless_session_refs: usize,
    pub(crate) headless_generation: u64,
    pub(crate) privacy_takeover_refs: usize,
    pub(crate) privacy_reused_slot: Option<u8>,
    /// 本次防窥借用的设备名：仅用于退出时把该屏写进 CCD 保留名单，不参与驱动归属/计数，
    /// 也不随恢复文件落盘，避免把已撤销/已刷新的旧记录重新赋予所有权。
    pub(crate) privacy_reused_devices: Vec<String>,
    pub(crate) privacy_recovery_pending: bool,
    /// 仅内存维护的槽位级 PnP 改名别名 `(slot, old_device, new_device)`，
    /// 与可消费的 `pending_device_rebindings` 通知队列解耦，用于 resize→detach 回退时精准命中已改名槽位。
    pub(crate) slot_rename_aliases: Vec<(u8, String, String)>,
}

impl VirtualDisplayRuntimeState {
    /// 解析虚拟显示器句柄对应的有效槽位编号（优先使用复合令牌中的 `slot=N`）。
    pub(crate) fn effective_slot(handle: &VirtualDisplayHandle) -> u8 {
        slot_from_token(&handle.token).unwrap_or(handle.slot)
    }

    /// 按所有权角色查找首个匹配的活跃虚拟屏句柄。
    pub(crate) fn find_handle_by_owner(
        &self,
        owner: VirtualDisplayOwnerKind,
    ) -> Option<VirtualDisplayHandle> {
        self.active_handles
            .iter()
            .find(|h| self.slot_owners.get(&Self::effective_slot(h)) == Some(&owner))
            .cloned()
    }

    /// 判断指定槽位是否已被活跃句柄或已持久化/在途的底层 IddCx 槽位记录占用（统一真值源）。
    pub(crate) fn is_slot_occupied(&self, slot: u8) -> bool {
        self.active_handles
            .iter()
            .any(|h| Self::effective_slot(h) == slot)
            || self.active_idd_slots.iter().any(|entry| entry.slot == slot)
    }

    /// 选屏、防窥熄屏和单屏卸载共用设备名单，尚无句柄的 IDD 记录也要保护，只排除调用方明确指定要拆卸的槽位。
    /// 正在借用的防窥屏设备名单独并入，只用于 CCD 保留，不授予旧恢复记录的驱动归属。
    pub(crate) fn claimed_devices(&self, detaching: Option<u8>) -> Vec<String> {
        let handles = self.active_handles.iter().filter_map(|handle| {
            Some((
                Self::effective_slot(handle),
                device_name_from_token(&handle.token)?,
            ))
        });
        let records = self
            .active_idd_slots
            .iter()
            .map(|record| (record.slot, record.device_name.trim()));
        let mut claimed = Vec::<String>::new();
        for (slot, name) in handles.chain(records) {
            if Some(slot) != detaching
                && !name.is_empty()
                && !claimed.iter().any(|item| item.eq_ignore_ascii_case(name))
            {
                claimed.push(name.to_owned());
            }
        }
        for name in &self.privacy_reused_devices {
            let name = name.trim();
            if !name.is_empty() && !claimed.iter().any(|item| item.eq_ignore_ascii_case(name)) {
                claimed.push(name.to_owned());
            }
        }
        claimed
    }

    /// 仅当实时拓扑确认旧虚拟屏在线时才补计配额，按槽位去重，不据恢复记录推断句柄或所有权。
    pub(crate) fn active_slot_count(&self, live: &DisplayTopologySnapshot) -> usize {
        let mut slots: BTreeSet<_> = self
            .active_handles
            .iter()
            .map(Self::effective_slot)
            .collect();
        for record in &self.active_idd_slots {
            let name = record.device_name.trim();
            if name.is_empty() {
                continue;
            }
            if live.entries.iter().any(|entry| {
                entry.active
                    && entry.width > 0
                    && entry.device_name.eq_ignore_ascii_case(name)
                    && is_virtual_topology_entry(entry)
            }) {
                slots.insert(record.slot);
            }
        }
        slots.len()
    }

    /// 按编号升序跳过活跃句柄和持久化 IDD 占槽，满槽时直接报告资源冲突，避免配额校验误报输入越界。
    pub(crate) fn next_free_slot(&self) -> Result<u8, InfraError> {
        (0..MAX_EXTENDED_VIRTUAL_DISPLAYS as u8)
            .find(|&slot| !self.is_slot_occupied(slot))
            .ok_or_else(|| InfraError::Conflict {
                reason: "虚拟显示器槽位已满，请先关闭一块不再使用的虚拟屏后重试".to_owned(),
            })
    }

    /// 全部设备释放后才能丢弃基线和未完成的防窥恢复标记，避免重试时误认仍在熄屏。
    pub(crate) fn clear_all_if_drained(&mut self) {
        if self.active_handles.is_empty() && self.active_idd_slots.is_empty() {
            self.in_process_slots.clear();
            self.slot_owners.clear();
            self.privacy_recovery_pending = false;
            (self.baseline_snapshot, self.baseline_ccd_snapshot) = (None, None);
            (
                self.headless_session_refs,
                self.privacy_takeover_refs,
                self.privacy_reused_slot,
            ) = (0, 0, None);
            self.privacy_reused_devices.clear();
            self.slot_rename_aliases.clear();
        }
    }

    /// 记录指定槽位经校验确认的 PnP 改名别名，合并链式改名并覆写同源旧条目，杜绝重复源键与自环。
    pub(crate) fn record_slot_rename_alias(&mut self, slot: u8, old_dev: &str, new_dev: &str) {
        if old_dev.eq_ignore_ascii_case(new_dev) {
            return;
        }
        let mut updated_existing_source = false;
        for (entry_slot, source, target) in &mut self.slot_rename_aliases {
            if *entry_slot == slot && target.eq_ignore_ascii_case(old_dev) {
                *target = new_dev.to_owned();
            }
            if *entry_slot == slot && source.eq_ignore_ascii_case(old_dev) {
                *target = new_dev.to_owned();
                updated_existing_source = true;
            }
        }
        if !updated_existing_source {
            self.slot_rename_aliases
                .push((slot, old_dev.to_owned(), new_dev.to_owned()));
        }
        self.slot_rename_aliases
            .retain(|(_, old, new)| !old.eq_ignore_ascii_case(new));
    }

    /// 判断指定句柄是否来自跨进程恢复：只有不在本进程绑定里的槽位才需要在单独关闭后补写驱动屏数。
    pub(crate) fn recovered_idd_record(
        &self,
        handle: &VirtualDisplayHandle,
    ) -> Option<PluggedIddSlot> {
        let slot = Self::effective_slot(handle);
        if self.in_process_slots.contains(&slot) {
            return None;
        }
        let device = handle.device_name()?.trim();
        self.active_idd_slots
            .iter()
            .find(|record| {
                record.slot == slot && record.device_name.trim().eq_ignore_ascii_case(device)
            })
            .cloned()
    }

    /// 同一槽位的句柄与恢复记录必须同时一致：只允许槽位和设备都不同的其他设备共存。
    /// 单屏卸载、防窥释放与全量恢复共用这一判据，避免拿旧句柄拆新设备或删错同名记录。
    pub(crate) fn conflicting_slot_device(&self) -> Option<u8> {
        for entry in &self.active_idd_slots {
            for handle in &self.active_handles {
                let same_slot = Self::effective_slot(handle) == entry.slot;
                let same_device = handle
                    .device_name()
                    .is_some_and(|device| device.eq_ignore_ascii_case(entry.device_name.trim()));
                if same_slot != same_device {
                    return Some(entry.slot);
                }
            }
        }
        None
    }

    /// 恢复项一律以磁盘为准：先移除所有非本进程绑定的条目，再由 `merge_disk` 重新采纳磁盘版本，
    /// 避免另一个实例重建同一槽位后仍沿用旧的协议/驱动索引。借用身份由独立的仅内存列表保留，
    /// 不占句柄/记录/owner，因此旧恢复项不会遮住新索引，也不会在恢复文件删除后被复活。
    pub(crate) fn drop_recovered_entries(&mut self) {
        let in_process = self.in_process_slots.clone();
        self.active_handles
            .retain(|handle| in_process.contains(&Self::effective_slot(handle)));
        self.active_idd_slots
            .retain(|record| in_process.contains(&record.slot));
        self.slot_owners.retain(|slot, _| in_process.contains(slot));
    }

    /// 将磁盘持久化状态合并进当前内存状态簿，确保跨进程残留槽位不会遗漏清理。
    pub(crate) fn merge_disk(&mut self, disk: PersistedVirtualDisplayState) {
        if self.baseline_snapshot.is_none() {
            self.baseline_snapshot = disk.baseline_snapshot;
        }
        if self.baseline_ccd_snapshot.is_none() {
            self.baseline_ccd_snapshot = disk.baseline_ccd_snapshot;
        }
        for (slot, owner) in disk.slot_owners {
            self.slot_owners.entry(slot).or_insert(owner);
        }
        for h in disk.active_handles {
            if !self.active_handles.contains(&h) {
                self.active_handles.push(h);
            }
        }
        for s in disk.active_idd_slots {
            if !self.active_idd_slots.iter().any(|x| x.slot == s.slot) {
                self.active_idd_slots.push(s);
            }
        }
    }

    /// 移除指定已卸载虚拟屏句柄与槽位归属记录，并在槽位全部排空后清理基线快照。
    pub(crate) fn remove_slot_records(&mut self, handle: &VirtualDisplayHandle, slot: u8) {
        self.active_handles.retain(|item| item != handle);
        self.active_idd_slots.retain(|item| item.slot != slot);
        self.in_process_slots.retain(|&s| s != slot);
        self.slot_rename_aliases.retain(|(s, _, _)| *s != slot);
        if self.slot_owners.remove(&slot) == Some(VirtualDisplayOwnerKind::HeadlessPrimary) {
            self.headless_session_refs = 0;
        }
        self.clear_all_if_drained();
    }
}
