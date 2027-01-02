//! 单会话虚拟显示器定向拔除、全量恢复与扩展槽位分配。
//!
//! @author kongweiguang

use super::{AUTO_VIRTUAL_DISPLAY_SLOT, SessionVirtualDisplaySlots};
use crate::{
    error::AppError,
    host::virtual_display_registry::is_opaque_display_token,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort},
};
use nndesk_domain::{MAX_EXTEND_VIRTUAL_DISPLAYS, VirtualDisplayMode};
use nndesk_protocol::DisplayDescriptor;

impl SessionVirtualDisplaySlots {
    /// 按槽位、工作模式与令牌定向卸载本次尝试的句柄，绝不依赖可能重排或复用的编号。
    ///
    /// 设计原因：驱动临时号会在热插拔重排后与已迁移的旧屏重合；若按编号卸载，可能拆掉另一块屏
    /// 并删掉它的订阅。这里先按（槽位 + 模式 + 令牌）确认存储句柄仍是本次尝试创建的那一块，
    /// 再仅移除该句柄与其自身订阅；句柄已被替换或已不在槽位表中时不做任何动作。
    pub(crate) fn detach_exact(
        &mut self,
        port: &dyn VirtualDisplayPort,
        expected: &VirtualDisplayHandle,
    ) -> Result<bool, AppError> {
        let stored = self
            .super_screen
            .iter()
            .chain(self.extend_slots.values())
            .find(|handle| {
                handle.slot == expected.slot
                    && handle.mode == expected.mode
                    && handle.token == expected.token
            })
            .cloned();
        let Some(stored) = stored else {
            return Ok(false);
        };
        match port.detach_virtual_display(&stored) {
            Ok(()) | Err(AppError::NotFound(_)) => {
                match stored.mode {
                    VirtualDisplayMode::SuperScreenExclusive => {
                        if self
                            .super_screen
                            .as_ref()
                            .is_some_and(|handle| handle.token == stored.token)
                        {
                            self.super_screen = None;
                        }
                    }
                    VirtualDisplayMode::Extend => {
                        if self
                            .extend_slots
                            .get(&stored.slot)
                            .is_some_and(|handle| handle.token == stored.token)
                        {
                            self.extend_slots.remove(&stored.slot);
                        }
                    }
                }
                self.subscribed_displays.remove(&stored.display_id);
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    /// 仅接受明确的系统设备路径，令牌缺失、纯槽号、编号复用或设备重名时都保留现场。
    pub(super) fn is_distinct_device(&self, handle: &VirtualDisplayHandle) -> bool {
        let identity = |item: &VirtualDisplayHandle| {
            let name = item.device_name()?.to_ascii_lowercase();
            let (platform, suffix) = if let Some(number) = name.strip_prefix(r"\\.\display") {
                ("windows", number)
            } else {
                let number = name.strip_prefix("cgdisplay:")?;
                ("macos", number.strip_prefix("virtual:").unwrap_or(number))
            };
            let number = suffix.parse::<u32>().ok()?;
            (number != 0 && number.to_string() == suffix).then_some((platform, number))
        };
        let Some(device) = identity(handle) else {
            return false;
        };
        self.extend_slots.values().all(|existing| {
            existing.display_id != handle.display_id
                && identity(existing).is_some_and(|known| known != device)
        })
    }

    /// 保留未提供拓扑快照的调用入口，控制路由使用带设备身份校验的卸载路径。
    pub fn detach_by_display_id(
        &mut self,
        port: &dyn VirtualDisplayPort,
        display_id: u16,
    ) -> Result<VirtualDisplayHandle, AppError> {
        self.detach_in_topology(port, display_id, None)
    }

    /// 同号设备身份不符时拒绝兜底，只有驱动确认卸载或离线后才释放对应槽位与订阅。
    pub(crate) fn detach_in_topology(
        &mut self,
        port: &dyn VirtualDisplayPort,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let Some(handle) = self.find_display_handle(display_id, live).cloned() else {
            if self.contains_display_id(display_id, None) {
                return Err(AppError::Conflict(format!(
                    "显示器 #{display_id} 的设备身份已变化，请刷新后重试"
                )));
            }
            return Err(AppError::NotFound(format!(
                "未找到已激活的虚拟显示器 #{display_id}"
            )));
        };
        match port.detach_virtual_display(&handle) {
            Ok(()) | Err(AppError::NotFound(_)) => {
                match handle.mode {
                    VirtualDisplayMode::SuperScreenExclusive => self.super_screen = None,
                    VirtualDisplayMode::Extend => {
                        self.extend_slots.remove(&handle.slot);
                    }
                }
                self.subscribed_displays.remove(&display_id);
                Ok(handle)
            }
            Err(err) => Err(err),
        }
    }

    /// 逆序卸载本会话持有的全部扩展虚拟屏与超级屏，精确恢复物理显示器拓扑。
    pub fn restore_all_for_session(
        &mut self,
        port: &dyn VirtualDisplayPort,
    ) -> Result<(), AppError> {
        let mut first_error: Option<AppError> = None;

        if let Some(super_handle) = self.super_screen.as_ref() {
            match port.restore_physical_topology(super_handle) {
                Ok(()) | Err(AppError::NotFound(_)) => {
                    self.subscribed_displays.remove(&super_handle.display_id);
                    self.super_screen = None;
                }
                Err(err) => first_error = Some(err),
            }
        }

        let slots_desc: Vec<u8> = self.extend_slots.keys().copied().rev().collect();
        for slot in slots_desc {
            if let Some(handle) = self.extend_slots.get(&slot) {
                match port.restore_physical_topology(handle) {
                    Ok(()) | Err(AppError::NotFound(_)) => {
                        self.subscribed_displays.remove(&handle.display_id);
                        self.extend_slots.remove(&slot);
                    }
                    Err(err) if first_error.is_none() => first_error = Some(err),
                    Err(_) => {}
                }
            }
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(())
        }
    }

    pub(super) fn detach_all_extend_slots_recording(
        &mut self,
        port: &dyn VirtualDisplayPort,
        detached: &mut Vec<VirtualDisplayHandle>,
    ) -> Result<(), AppError> {
        let slots_desc: Vec<u8> = self.extend_slots.keys().copied().rev().collect();
        for slot in slots_desc {
            if let Some(handle) = self.extend_slots.get(&slot).cloned() {
                match port.detach_virtual_display(&handle) {
                    Ok(()) | Err(AppError::NotFound(_)) => {
                        self.subscribed_displays.remove(&handle.display_id);
                        self.extend_slots.remove(&slot);
                        detached.push(handle);
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(())
    }

    pub(super) fn resolve_extend_slot(&self, requested_slot: u8) -> Result<u8, AppError> {
        if requested_slot == AUTO_VIRTUAL_DISPLAY_SLOT {
            for candidate in 0..(MAX_EXTEND_VIRTUAL_DISPLAYS as u8) {
                if !self.extend_slots.contains_key(&candidate) {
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
        Ok(requested_slot)
    }
}

/// 按槽位派生不会被在线编号占用的保留编号，供“等待身份确认”与“离线让位”共用。
pub(super) fn reserved_display_id(slot: u8, taken: impl Fn(u16) -> bool) -> Option<u16> {
    let slot = u16::from(slot);
    (0..=MAX_EXTEND_VIRTUAL_DISPLAYS as u16)
        .map(|offset| u16::MAX.saturating_sub(slot).saturating_sub(offset))
        .find(|candidate| !taken(*candidate))
}

/// 宿主合成的无设备名占位屏只以编号表示身份：判断当前句柄能否据此保留在线编号。
///
/// 设计原因：物理屏或其他设备名明确的在线屏永远不属于虚拟句柄，若让未确认/离线句柄占用它们的编号，
/// 后续重映射会把这些屏的主流与订阅一起迁走。但有两类句柄本来就没有稳定设备路径，编号是它唯一的身份载体：
/// ① 设备名为空的句柄；② 旧式不透明令牌（无 `=`/路径分隔符，如历史持久化句柄与测试替身）。
/// 只要该编号在线条目是虚拟屏，就承认这是它自己的合成描述（与 `find_display_handle` / `exclusive_snapshot` 的旧契约一致）；
/// 生产驱动的 `slot=…;device=…` 令牌始终带稳定路径，因此永远靠设备名认身、对任何在线编号让位。
pub(super) fn owns_synthetic_display_entry(
    handle: &VirtualDisplayHandle,
    displays: &[DisplayDescriptor],
) -> bool {
    let id = handle.display_id;
    let Some(online) = displays.iter().find(|display| display.id == id) else {
        return false;
    };
    online.is_virtual && (handle.device_name().is_none() || is_opaque_display_token(&handle.token))
}

/// 按链式映射重写句柄令牌中的设备名，保留 `slot=N` 前缀与无设备名/不透明令牌原样。
///
/// 设计原因：PnP 重启映射可能是多次操作链式累积（`A -> B` 后又 `B -> C`），必须一次折叠到
/// 最终设备名，且在映射对命中句柄时保留槽位归属信息。
pub(crate) fn rewrite_handle_device_rebinding(
    handle: &mut VirtualDisplayHandle,
    rebindings: &[(String, String)],
) {
    let Some(original) = handle.device_name().map(str::to_owned) else {
        return;
    };
    let mut current = original.clone();
    for (old, new) in rebindings {
        if old.eq_ignore_ascii_case(&current) {
            current = new.clone();
        }
    }
    if current.eq_ignore_ascii_case(&original) {
        return;
    }
    let slot = handle
        .token
        .split(';')
        .find_map(|segment| segment.trim().strip_prefix("slot=").map(str::trim));
    handle.token = match slot {
        Some(slot) => format!("slot={slot};device={current}"),
        None => current,
    };
}

/// 枚举中恰有一块虚拟屏使用该稳定设备名时才承认其真实编号；缺失或重名都视为身份无法确定。
///
/// 设计原因：重绑、卸载与重排判断都必须先确认身份，这里是唯一的判定入口，
/// 避免各处自行“取第一个同名”而把重名屏当成同一设备。
pub(super) fn unique_virtual_display_id(
    displays: &[DisplayDescriptor],
    device_name: &str,
) -> Option<u16> {
    let mut matches = displays
        .iter()
        .filter(|display| display.is_virtual && display.name.eq_ignore_ascii_case(device_name));
    let id = matches.next()?.id;
    matches.next().is_none().then_some(id)
}
