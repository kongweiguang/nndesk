//! 虚拟显示器设备名比较、PnP 重排重绑队列与在线设备校验逻辑。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_application::{AppError, ports::media::VirtualDisplayHandle};

use super::SystemVirtualDisplayPort;
use crate::{
    error::InfraError,
    platform::{
        virtual_display_state::{
            VirtualDisplayRuntimeState, device_name_from_token, slot_from_token,
        },
        win_idd_driver::IddDriverProtocol,
    },
};

/// 只接受平台生成的正十进制后缀，避免将合成名或带符号的伪设备名判为已离线。
fn valid_device_number(number: &str) -> bool {
    !number.starts_with(['+', '0']) && number.parse::<u32>().is_ok()
}

/// macOS 句柄与枚举分别使用短名和带 virtual 的长名，比较时保留完整 CG 设备号，避免截断为会话编号。
pub(super) fn cg_virtual_device(name: &str) -> Option<&str> {
    let suffix = name.strip_prefix("cgdisplay:")?;
    let number = suffix.strip_prefix("virtual:").unwrap_or(suffix);
    valid_device_number(number).then_some(number)
}

/// Windows 设备名不区分大小写，macOS 仅允许同一虚拟设备的两种官方后端表示互认。
pub(super) fn same_device_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
        || cg_virtual_device(left).is_some_and(|id| cg_virtual_device(right) == Some(id))
}

/// 合并一条链式设备名重排映射，避免 `A -> B`、`B -> C` 因消费顺序不同丢失最终目标。
fn merge_rebinding_pair(list: &mut Vec<(String, String)>, old: &str, new: &str) {
    if old.eq_ignore_ascii_case(new) {
        return;
    }
    for (_, target) in list.iter_mut() {
        if target.eq_ignore_ascii_case(old) {
            *target = new.to_owned();
        }
    }
    if let Some((_, target)) = list
        .iter_mut()
        .find(|(source, _)| source.eq_ignore_ascii_case(old))
    {
        *target = new.to_owned();
    } else {
        list.push((old.to_owned(), new.to_owned()));
    }
    list.retain(|(source, target)| !source.eq_ignore_ascii_case(target));
}

/// 把最近一次 PnP 重启产生的输出名映射登记到待上游消费队列。
pub(super) fn queue_device_rebindings(
    queue: &Mutex<Vec<(String, String)>>,
    rebindings: &[(String, String)],
) {
    if rebindings.is_empty() {
        return;
    }
    let mut guard = queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for (old, new) in rebindings {
        merge_rebinding_pair(&mut guard, old, new);
    }
}

/// 将 PnP 重启后的 `\.\DISPLAY#` 输出名重排映射同步到端口活跃句柄、槽位记录与防窥借用记录。
pub(super) fn apply_handle_device_rebindings(
    state: &mut VirtualDisplayRuntimeState,
    rebindings: &[(String, String)],
) {
    if rebindings.is_empty() {
        return;
    }
    for (old, new) in rebindings {
        if old.eq_ignore_ascii_case(new) {
            continue;
        }
        for handle in &mut state.active_handles {
            if let Some(device) = device_name_from_token(&handle.token)
                && device.eq_ignore_ascii_case(old)
            {
                handle.token = match slot_from_token(&handle.token) {
                    Some(slot) => format!("slot={slot};device={new}"),
                    None => new.clone(),
                };
            }
        }
        for record in &mut state.active_idd_slots {
            if record.device_name.eq_ignore_ascii_case(old) {
                record.device_name = new.clone();
            }
        }
        for device in &mut state.privacy_reused_devices {
            if device.eq_ignore_ascii_case(old) {
                *device = new.clone();
            }
        }
    }
}

/// 判断实时枚举到的虚拟显示驱动族是否与受管 IDD 槽位协议一致。
fn idd_protocol_matches_driver_kind(
    protocol: IddDriverProtocol,
    kind: nndesk_domain::VirtualDisplayDriverKind,
) -> bool {
    match protocol {
        IddDriverProtocol::MttVdd => matches!(
            kind,
            nndesk_domain::VirtualDisplayDriverKind::IddSampleOrMttVdd
                | nndesk_domain::VirtualDisplayDriverKind::NndeskIdd
        ),
        IddDriverProtocol::ParsecVdd => kind == nndesk_domain::VirtualDisplayDriverKind::ParsecVdd,
        IddDriverProtocol::AmyuniUsbmmiddV2 => {
            kind == nndesk_domain::VirtualDisplayDriverKind::ThirdPartyVirtualDisplay
        }
        IddDriverProtocol::PreAttachedIdd => true,
    }
}

/// 先按精确非空 token 匹配活跃句柄；未命中时再按同槽位、同模式的已校验 PnP 改名别名匹配。
///
/// 设计原因：
/// 1. 精确 token 永远优先，防止排在前面的旧别名遮蔽排在后面的精确句柄导致跨槽位错配；
/// 2. 别名表与可消费的 `pending_device_rebindings` 通知队列解耦，并在槽位卸载时清理，
///    确保 resize→detach 回退既不受队列消费时机影响，也不会越槽位误认领。
pub(super) fn match_active_handle_with_aliases(
    active_handles: &[VirtualDisplayHandle],
    slot_rename_aliases: &[(u8, String, String)],
    handle: &VirtualDisplayHandle,
) -> Option<VirtualDisplayHandle> {
    if handle.token.trim().is_empty() {
        return None;
    }
    if let Some(exact) = active_handles
        .iter()
        .find(|item| item.token == handle.token)
    {
        return Some(exact.clone());
    }
    let handle_slot = VirtualDisplayRuntimeState::effective_slot(handle);
    let handle_dev = handle.device_name()?;
    let matching_new_dev = slot_rename_aliases
        .iter()
        .find_map(|(slot, old_dev, new_dev)| {
            (*slot == handle_slot && same_device_name(handle_dev, old_dev))
                .then_some(new_dev.as_str())
        })?;
    let mut alias_matches = active_handles.iter().filter(|item| {
        VirtualDisplayRuntimeState::effective_slot(item) == handle_slot
            && item.mode == handle.mode
            && item
                .device_name()
                .is_some_and(|dev| same_device_name(dev, matching_new_dev))
    });
    let first = alias_matches.next()?;
    alias_matches.next().is_none().then(|| first.clone())
}

impl SystemVirtualDisplayPort {
    /// 当系统中仅存在唯一一个托管句柄与唯一一个匹配的 IDD 槽位记录，且原设备名因 Windows PnP 重排失效
    /// （如 `DISPLAY84 -> DISPLAY86`）时，若当前系统同样仅存唯一一个非基线、同驱动族的在线虚拟适配器，
    /// 则通过统一事务同步更新底层驱动控制器槽位表、端口内存态、槽位改名别名表、持久化状态与通知队列。
    ///
    /// 设计约束：在调用 `enumerate_adapters()` 前先持短锁预检是否存在唯一改名候选，
    /// 既避免无候选时触发冗余后端枚举，也防止枚举失败提前覆盖调用方对未匹配句柄的 `InvalidState` 报错语义；
    /// 释放锁后状态可能并发变化，因此枚举后的阶段 1/2/3 校验必须完整保留。
    pub(in crate::platform::display_virtual) fn rebind_single_renamed_virtual_device_if_unique(
        &self,
    ) -> Result<Option<(String, String)>, InfraError> {
        let has_unique_candidate = {
            let g = self.lock_state()?;
            g.active_handles.len() == 1
                && g.active_idd_slots.len() == 1
                && g.conflicting_slot_device().is_none()
        };
        if !has_unique_candidate {
            return Ok(None);
        }
        let adapters = self.backend.enumerate_adapters()?;
        let active_virtuals: Vec<&_> = adapters
            .iter()
            .filter(|a| a.active && a.detected_virtual_driver.is_some())
            .collect();
        if active_virtuals.len() != 1 {
            return Ok(None);
        }
        let live_adapter = active_virtuals[0];
        let live_dev = live_adapter.device_name.as_str();

        // 阶段 1：只读校验唯一候选（要求 active_handles == 1、active_idd_slots == 1 且无槽位/设备冲突）。
        let candidate: Option<(u8, String)> = {
            let g = self.lock_state()?;
            if g.active_handles.len() != 1
                || g.active_idd_slots.len() != 1
                || g.conflicting_slot_device().is_some()
            {
                None
            } else {
                let handle = &g.active_handles[0];
                let rec = &g.active_idd_slots[0];
                let slot = VirtualDisplayRuntimeState::effective_slot(handle);
                let in_baseline = g.baseline_snapshot.as_ref().is_some_and(|base| {
                    base.entries.iter().any(|entry| {
                        entry.active
                            && entry.detected_virtual_driver.is_some()
                            && same_device_name(&entry.device_name, live_dev)
                    })
                });
                let driver_family_ok = live_adapter
                    .detected_virtual_driver
                    .is_some_and(|kind| idd_protocol_matches_driver_kind(rec.protocol, kind));
                let old_dev = handle.device_name().map(str::to_owned);
                if !in_baseline
                    && driver_family_ok
                    && rec.slot == slot
                    && let Some(old) = old_dev
                    && same_device_name(&rec.device_name, &old)
                    && !same_device_name(&old, live_dev)
                    && !adapters
                        .iter()
                        .any(|a| a.active && same_device_name(&a.device_name, &old))
                {
                    Some((slot, old))
                } else {
                    None
                }
            }
        };

        let Some((slot, old)) = candidate else {
            return Ok(None);
        };

        // 阶段 2：先同步底层驱动控制器内部槽位台账（不在持有 state 锁时跨层加锁）。
        self.backend
            .sync_renamed_slot_device(slot, &old, live_dev)?;

        // 阶段 3：原子更新端口内存状态、槽位改名别名，并复核无槽位/设备冲突。
        let prev_snapshot = {
            let mut g = self.lock_state()?;
            if g.active_handles.len() != 1
                || g.active_idd_slots.len() != 1
                || VirtualDisplayRuntimeState::effective_slot(&g.active_handles[0]) != slot
                || g.active_handles[0]
                    .device_name()
                    .is_none_or(|d| !same_device_name(d, &old))
            {
                drop(g);
                let _ = self.backend.sync_renamed_slot_device(slot, live_dev, &old);
                return Ok(None);
            }
            let prev_token = g.active_handles[0].token.clone();
            let prev_rec_dev = g.active_idd_slots[0].device_name.clone();
            let prev_reused = g.privacy_reused_devices.clone();
            let prev_aliases = g.slot_rename_aliases.clone();
            g.active_handles[0].token = format!("slot={slot};device={live_dev}");
            g.active_idd_slots[0].device_name = live_dev.to_owned();
            if let Some(conflict_slot) = g.conflicting_slot_device() {
                g.active_handles[0].token = prev_token;
                g.active_idd_slots[0].device_name = prev_rec_dev;
                drop(g);
                let _ = self.backend.sync_renamed_slot_device(slot, live_dev, &old);
                return Err(InfraError::Conflict {
                    reason: format!(
                        "虚拟显示器槽位 {conflict_slot} 重命名同步后发生设备冲突，已中止重绑"
                    ),
                });
            }
            for dev in &mut g.privacy_reused_devices {
                if same_device_name(dev, &old) {
                    *dev = live_dev.to_owned();
                }
            }
            g.record_slot_rename_alias(slot, &old, live_dev);
            (prev_token, prev_rec_dev, prev_reused, prev_aliases)
        };

        // 阶段 4：显式持久化并入队通知（落盘失败时同步回滚内存与控制器台账，绝不吞错）。
        if let Err(err) = self.sync_persisted() {
            if let Ok(mut g) = self.lock_state()
                && g.active_handles.len() == 1
                && g.active_idd_slots.len() == 1
                && VirtualDisplayRuntimeState::effective_slot(&g.active_handles[0]) == slot
            {
                g.active_handles[0].token = prev_snapshot.0;
                g.active_idd_slots[0].device_name = prev_snapshot.1;
                g.privacy_reused_devices = prev_snapshot.2;
                g.slot_rename_aliases = prev_snapshot.3;
            }
            let _ = self.backend.sync_renamed_slot_device(slot, live_dev, &old);
            return Err(err);
        }
        queue_device_rebindings(
            &self.pending_device_rebindings,
            &[(old.clone(), live_dev.to_owned())],
        );
        Ok(Some((old, live_dev.to_owned())))
    }

    /// 两条卸载路径共用离线判据，只有唯一在线虚拟设备可继续操作，歧义和查询失败都须保留状态。
    pub(super) fn require_online_virtual_device(&self, device: &str) -> Result<(), AppError> {
        let adapters = self
            .backend
            .enumerate_adapters()
            .map_err(|err| AppError::InvalidState(format!("无法核验虚拟屏 {device}：{err}")))?;
        let mut matches = adapters
            .iter()
            .filter(|item| same_device_name(&item.device_name, device));
        let offline = match (matches.next(), matches.next()) {
            (Some(adapter), None) if adapter.detected_virtual_driver.is_some() => {
                if adapter.active {
                    return Ok(());
                }
                true
            }
            (Some(_), _) => false,
            (None, _) => {
                device
                    .to_ascii_uppercase()
                    .strip_prefix(r"\\.\DISPLAY")
                    .is_some_and(valid_device_number)
                    || cg_virtual_device(device).is_some()
            }
        };
        if offline {
            return Err(AppError::NotFound(format!(
                "虚拟显示设备 {device} 已确认离线"
            )));
        }
        Err(AppError::InvalidState(format!(
            "无法确认虚拟屏 {device} 的设备身份，请刷新显示器列表后重试"
        )))
    }
}
