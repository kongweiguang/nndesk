//! 被控端单会话多槽位虚拟显示器状态机与多屏分窗订阅集合管理。
//!
//! 严格执行不变量：
//! 1. 手动扩展虚拟屏最多 `MAX_EXTEND_VIRTUAL_DISPLAYS = 3` 块（槽位 `0..3`），挂载新槽位绝不误拆既有槽位；
//! 2. 物理显示器 + 激活虚拟显示器总数上限为 `MAX_TOTAL_DISPLAYS = 5` 块；
//! 3. 「超级屏」（`VirtualDisplayMode::SuperScreenExclusive`）与扩展虚拟屏显式互斥切换，退出或会话断开时逆序全量恢复物理拓扑。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use nndesk_domain::{MAX_EXTEND_VIRTUAL_DISPLAYS, StreamProfile, VirtualDisplayMode};
use nndesk_protocol::DisplayDescriptor;

use crate::{
    error::AppError, host::virtual_display_registry::is_opaque_display_token,
    ports::media::VirtualDisplayHandle,
};

/// 自动挑选首个空闲扩展虚拟屏槽位的哨兵值。
pub const AUTO_VIRTUAL_DISPLAY_SLOT: u8 = u8::MAX;

/// 最近一次虚拟屏挂载/改分辨率操作分类，供 `PendingDisplayAttach` 在轮询超时时精确回滚：
/// 区分“原地改分辨率”（仅恢复旧模式与会话状态，绝不拆屏）与“新建/替换”（定向卸载未确认新屏）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VirtualDisplayAttachOp {
    Create {
        handle: VirtualDisplayHandle,
    },
    Replace {
        handle: VirtualDisplayHandle,
    },
    InPlaceResize {
        previous: VirtualDisplayHandle,
        current: VirtualDisplayHandle,
    },
}

/// 单条入站远控会话持有的多槽位虚拟屏与多屏流订阅集合。
#[derive(Clone, Debug, Default)]
pub struct SessionVirtualDisplaySlots {
    extend_slots: BTreeMap<u8, VirtualDisplayHandle>,
    super_screen: Option<VirtualDisplayHandle>,
    subscribed_displays: BTreeMap<u16, StreamProfile>,
    last_attach_op: Option<VirtualDisplayAttachOp>,
}

impl SessionVirtualDisplaySlots {
    /// 创建初始会话拓扑状态，默认将协商主屏登记入订阅表。
    pub fn with_primary_subscription(display_id: u16, profile: StreamProfile) -> Self {
        let mut subscribed_displays = BTreeMap::new();
        subscribed_displays.insert(display_id, profile);
        Self {
            extend_slots: BTreeMap::new(),
            super_screen: None,
            subscribed_displays,
            last_attach_op: None,
        }
    }

    /// 取出最近一次 `attach_virtual_display` 记录的操作分类（一次性消费）。
    pub(crate) fn take_last_attach_op(&mut self) -> Option<VirtualDisplayAttachOp> {
        self.last_attach_op.take()
    }

    /// 返回当前会话已激活的全部虚拟显示器句柄（含扩展槽位与超级屏）。
    pub fn active_handles(&self) -> Vec<VirtualDisplayHandle> {
        let mut out: Vec<VirtualDisplayHandle> = self.extend_slots.values().cloned().collect();
        if let Some(super_handle) = &self.super_screen {
            out.push(super_handle.clone());
        }
        out
    }

    /// 返回当前已激活的扩展虚拟屏槽位数。
    pub fn extend_count(&self) -> usize {
        self.extend_slots.len()
    }

    /// 返回当前是否处于独占超级屏模式。
    pub fn is_super_screen_active(&self) -> bool {
        self.super_screen.is_some()
    }

    /// 判断本会话是否已占用指定的扩展虚拟屏槽位。
    pub(crate) fn has_extend_slot(&self, slot: u8) -> bool {
        self.extend_slots.contains_key(&slot)
    }

    /// 在宿主机轮询到真实 DXGI/OS `display_id` 后，将对应虚拟屏句柄及分窗订阅从驱动临时编号重绑定至真实编号。
    ///
    /// 设计意图：Windows 预挂虚拟适配器、多物理屏主机或 macOS `CGVirtualDisplay` 返回的驱动句柄 `display_id`
    /// 往往与 DXGI/OS 0-based 枚举序号不一致；及时重绑定可保证后续 `DetachVirtualDisplay { display_id }` 精确命中。
    pub(crate) fn rebind_display_id(&mut self, old_display_id: u16, new_display_id: u16) -> bool {
        if old_display_id == new_display_id {
            return false;
        }
        let mut updated = false;
        if let Some(super_handle) = self.super_screen.as_mut()
            && super_handle.display_id == old_display_id
        {
            super_handle.display_id = new_display_id;
            updated = true;
        }
        for handle in self.extend_slots.values_mut() {
            if handle.display_id == old_display_id {
                handle.display_id = new_display_id;
                updated = true;
            }
        }
        if updated && let Some(profile) = self.subscribed_displays.remove(&old_display_id) {
            self.subscribed_displays
                .entry(new_display_id)
                .or_insert(profile);
        }
        updated
    }

    /// 在拓扑编号对齐前，把底层 PnP 重启产生的旧输出名映射同步到已存句柄令牌，
    /// 避免句柄仍携带重启前的 `\\.\DISPLAY#` 名称而无法按稳定设备身份认领新编号。
    pub(crate) fn apply_device_rebindings(&mut self, rebindings: &[(String, String)]) {
        if rebindings.is_empty() {
            return;
        }
        for handle in self
            .super_screen
            .iter_mut()
            .chain(self.extend_slots.values_mut())
        {
            rewrite_handle_device_rebinding(handle, rebindings);
        }
    }

    /// 根据最新系统显示器拓扑中的设备名（如 `\\.\DISPLAY2`）对齐全部活跃虚拟屏句柄的真实 `display_id`，
    /// 返回所有发生重映射的 `(old_id, new_id)` 列表供上层同步活跃屏编号。
    ///
    /// 设计意图：在多块扩展虚拟屏中关闭前序虚拟屏时，Windows DXGI/GDI 会对剩余活跃显示器重新从 0 顺序编号；
    /// 按设备名自动校正 `handle.display_id` 与分窗订阅映射，可防止后续关闭剩余虚拟屏时出现编号漂移。
    ///
    /// 唯一性约束（根因修复）：编号是重绑、退订与按 id 定位的唯一键。若前序虚拟屏已离线、未确认或已超时，
    /// 而另一块屏（含新热插拔物理屏、其他会话的屏）占用了它的旧号，在线屏必须保留自己的编号，
    /// 该句柄则让位到按槽位区分的保留占位号；否则后续重映射会把在线屏的主流与订阅一起迁给这个句柄，
    /// 回滚也会按同一编号误删订阅。只保留“无设备名句柄的合成屏”与旧式不透明令牌的既有身份契约。
    pub(crate) fn reconcile_display_ids(
        &mut self,
        displays: &[DisplayDescriptor],
    ) -> Vec<(u16, u16)> {
        // (槽位, 旧编号, 枚举中恰一匹配的真实编号, 是否可保留在线合成编号)，
        // 顺序与后续句柄写入顺序严格一致。
        let entries: Vec<(u8, u16, Option<u16>, bool)> = self
            .super_screen
            .iter()
            .chain(self.extend_slots.values())
            .map(|handle| {
                let target = handle
                    .device_name()
                    .and_then(|name| unique_virtual_display_id(displays, name));
                let keeps_online = owns_synthetic_display_entry(handle, displays);
                (handle.slot, handle.display_id, target, keeps_online)
            })
            .collect();
        // 全部在线屏编号（含物理屏、其他会话的屏）都必须被保留：未确认/离线句柄的旧号
        // 若正被某块在线屏占用，它只能让位；否则后一步会把该屏的主流与订阅一起迁给这个句柄。
        let online_ids: BTreeSet<u16> = displays.iter().map(|display| display.id).collect();
        let mut claimed: BTreeSet<u16> = BTreeSet::new();
        // 在线屏优先占用真实编号；同名重名导致同一编号被多块屏认领时，后来者让位。
        let mut assigned: Vec<Option<u16>> =
            entries.iter().map(|(_, _, target, _)| *target).collect();
        for (index, (_, _, target, _)) in entries.iter().enumerate() {
            if let Some(id) = target
                && !claimed.insert(*id)
            {
                assigned[index] = None;
            }
        }
        let mut finals: Vec<u16> = Vec::with_capacity(entries.len());
        for (index, (slot, old, _, keeps_online)) in entries.iter().enumerate() {
            let final_id = match assigned[index] {
                Some(id) => id,
                // 旧号未被其他句柄占用，且（不在线、或属于自身合成描述）时保留；
                // 否则改取与全部在线编号隔离的保留占位号（无可用候选时保留旧号，不静默丢句柄）。
                None if !claimed.contains(old) && (!online_ids.contains(old) || *keeps_online) => {
                    *old
                }
                None => reserved_display_id(*slot, |id| {
                    claimed.contains(&id) || online_ids.contains(&id)
                })
                .unwrap_or(*old),
            };
            claimed.insert(final_id);
            finals.push(final_id);
        }
        let remapped: Vec<(u16, u16)> = entries
            .iter()
            .zip(finals.iter())
            .filter(|((_, old, _, _), new)| old != *new)
            .map(|((_, old, _, _), new)| (*old, *new))
            .collect();
        if remapped.is_empty() {
            return remapped;
        }
        // 先按顺序写入句柄，再一次性搬移订阅，支持 A/B 目标号互相占用的重排。
        let mut cursor = finals.into_iter();
        if let Some(handle) = self.super_screen.as_mut()
            && let Some(id) = cursor.next()
        {
            handle.display_id = id;
        }
        for handle in self.extend_slots.values_mut() {
            if let Some(id) = cursor.next() {
                handle.display_id = id;
            }
        }
        let mut migrated = Vec::new();
        for &(old_id, new_id) in &remapped {
            if let Some(profile) = self.subscribed_displays.remove(&old_id) {
                migrated.push((new_id, profile));
            }
        }
        for (new_id, profile) in migrated {
            self.subscribed_displays.entry(new_id).or_insert(profile);
        }
        remapped
    }

    /// 拓扑已刷新时按设备名排除占用旧编号的过期句柄，枚举尚未完成时仍保护新挂载的槽位。
    pub(crate) fn contains_display_id(
        &self,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> bool {
        self.find_display_handle(display_id, live).is_some()
    }

    /// 归属判断与实际卸载必须选中同一个设备，避免旧槽位先于重编号后的在线设备命中。
    /// 宿主合成拓扑时展示名并非设备名，仅允许已登记的不透明令牌匹配该编号的完整占位名称与型号。
    fn find_display_handle(
        &self,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> Option<&VirtualDisplayHandle> {
        self.super_screen
            .iter()
            .chain(self.extend_slots.values())
            .find(|handle| {
                handle.display_id == display_id
                    && live.is_none_or(|display| {
                        display.is_virtual
                            && (handle
                                .device_name()
                                .is_none_or(|name| name.eq_ignore_ascii_case(&display.name))
                                || (display.model_name.as_deref() == Some("nnDesk Virtual")
                                    && is_opaque_display_token(&handle.token)
                                    && display.name
                                        == format!("NNDesk Virtual Display #{display_id}")))
                    })
            })
    }

    /// 在新会话重连时重新纳管此前因「断开远控后保留虚拟显示器」留存的虚拟屏句柄，
    /// 返回 `(adopted, still_retained, discarded_offline)`。
    ///
    /// 严格安全约束：
    /// 1. 仅接管能在 `live_displays` 中按稳定设备名精确确认在线身份的虚拟屏，并刷新为实时 `display_id`；
    ///    若原设备已离线或已被外部移除（即便旧数字 ID 被另一块屏复用），绝不按旧 ID 误纳管，
    ///    归入 `discarded_offline` 供调用方记录告警日志并清理；
    /// 2. 若目标槽位或独占超级屏正被其他活跃会话占用（归属冲突），绝不抢占，也绝不丢失该句柄，
    ///    而是原样放入 `still_retained` 交由上层放回 `retained_virtual_displays`。
    pub(crate) fn adopt_retained_handles(
        &mut self,
        handles: Vec<VirtualDisplayHandle>,
        live_displays: &[DisplayDescriptor],
        occupied_extend_slots: &BTreeSet<u8>,
        other_session_has_super_screen: bool,
        other_session_has_any_virtual: bool,
    ) -> (
        Vec<VirtualDisplayHandle>,
        Vec<VirtualDisplayHandle>,
        Vec<VirtualDisplayHandle>,
    ) {
        let mut adopted = Vec::new();
        let mut still_retained = Vec::new();
        let mut discarded_offline = Vec::new();
        for mut handle in handles {
            let Some(dev) = handle.device_name() else {
                discarded_offline.push(handle);
                continue;
            };
            let Some(live) = live_displays
                .iter()
                .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            else {
                // 原虚拟屏已离线或被外部移除：显式上报至 discarded_offline，杜绝复用旧 ID 误操作其他屏幕。
                discarded_offline.push(handle);
                continue;
            };
            handle.display_id = live.id;
            match handle.mode {
                VirtualDisplayMode::SuperScreenExclusive => {
                    if other_session_has_any_virtual
                        || self.super_screen.is_some()
                        || !self.extend_slots.is_empty()
                    {
                        still_retained.push(handle);
                    } else {
                        self.super_screen = Some(handle.clone());
                        adopted.push(handle);
                    }
                }
                VirtualDisplayMode::Extend => {
                    if usize::from(handle.slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                        discarded_offline.push(handle);
                        continue;
                    }
                    if other_session_has_super_screen
                        || occupied_extend_slots.contains(&handle.slot)
                        || self.super_screen.is_some()
                        || self.extend_slots.contains_key(&handle.slot)
                    {
                        still_retained.push(handle);
                    } else {
                        self.extend_slots.insert(handle.slot, handle.clone());
                        adopted.push(handle);
                    }
                }
            }
        }
        (adopted, still_retained, discarded_offline)
    }

    /// 仅摘出待还原的句柄，待驱动成功且拓扑核对后再退订，避免误删复用旧编号的新屏订阅。
    pub(crate) fn take_all_handles_for_teardown(
        &mut self,
    ) -> (
        Option<VirtualDisplayHandle>,
        Vec<(u8, VirtualDisplayHandle)>,
    ) {
        let super_handle = self.super_screen.take();
        let extend_handles = std::mem::take(&mut self.extend_slots)
            .into_iter()
            .rev()
            .collect();
        (super_handle, extend_handles)
    }

    /// 失败项的订阅始终保留，只需恢复句柄即可按原槽位重试。
    pub(crate) fn restore_handle_after_failed_teardown(&mut self, handle: VirtualDisplayHandle) {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                self.super_screen = Some(handle);
            }
            VirtualDisplayMode::Extend => {
                self.extend_slots.insert(handle.slot, handle);
            }
        }
    }

    /// 返回当前单会话内所有已订阅的 `(display_id -> StreamProfile)` 映射快照。
    pub fn subscribed_displays(&self) -> &BTreeMap<u16, StreamProfile> {
        &self.subscribed_displays
    }

    /// 登记或更新单个显示器的分窗视频流订阅。
    pub fn subscribe_display(
        &mut self,
        display_id: u16,
        profile: StreamProfile,
    ) -> Result<(), AppError> {
        profile.validate()?;
        self.subscribed_displays.insert(display_id, profile);
        Ok(())
    }

    /// 退订指定副屏视频流（关闭独立副屏窗口时调用，不影响主会话或其他已订阅屏幕）。
    pub fn unsubscribe_display(&mut self, display_id: u16) -> bool {
        self.subscribed_displays.remove(&display_id).is_some()
    }

    /// 返回指定编号在当前拓扑中匹配的已激活虚拟屏句柄副本（供三阶段锁外卸载准备阶段使用）。
    pub(crate) fn find_display_handle_cloned(
        &self,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> Option<VirtualDisplayHandle> {
        self.find_display_handle(display_id, live).cloned()
    }

    /// 仅从内存状态移除与 `(slot, mode, token)` 完全一致的句柄及其订阅，不触发底层驱动调用。
    ///
    /// 设计原因：供三阶段短锁路径在 Phase 2 驱动操作完成后原子提交内存态，绝不误删并发新增或替换的新屏。
    pub(crate) fn remove_exact_handle(&mut self, expected: &VirtualDisplayHandle) -> bool {
        let removed = match expected.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                if self.super_screen.as_ref().is_some_and(|handle| {
                    handle.slot == expected.slot
                        && handle.mode == expected.mode
                        && handle.token == expected.token
                }) {
                    self.super_screen.take()
                } else {
                    None
                }
            }
            VirtualDisplayMode::Extend => {
                if self.extend_slots.get(&expected.slot).is_some_and(|handle| {
                    handle.slot == expected.slot
                        && handle.mode == expected.mode
                        && handle.token == expected.token
                }) {
                    self.extend_slots.remove(&expected.slot)
                } else {
                    None
                }
            }
        };
        if let Some(handle) = removed {
            self.subscribed_displays.remove(&handle.display_id);
            true
        } else {
            false
        }
    }

    /// 批量清理 Phase 2 挂载/切换期间已在驱动侧成功卸载的旧句柄，保留其他并发订阅变动。
    pub(crate) fn apply_detached_handles_locked(&mut self, detached: &[VirtualDisplayHandle]) {
        for handle in detached {
            let _ = self.remove_exact_handle(handle);
        }
    }

    /// 在 Phase 3 短锁内提交 Phase 2 成功挂载或原地改分辨率的句柄及操作分类，不覆盖并发订阅更新。
    pub(crate) fn commit_attached_handle_locked(
        &mut self,
        handle: &VirtualDisplayHandle,
        op: VirtualDisplayAttachOp,
    ) {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                self.super_screen = Some(handle.clone());
            }
            VirtualDisplayMode::Extend => {
                self.extend_slots.insert(handle.slot, handle.clone());
            }
        }
        self.last_attach_op = Some(op);
    }
}

mod attach;
mod detach;
pub(crate) use detach::rewrite_handle_device_rebinding;
use detach::{owns_synthetic_display_entry, reserved_display_id, unique_virtual_display_id};
