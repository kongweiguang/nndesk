//! `SystemVirtualDisplayPort` 的 `VirtualDisplayPort` 特征实现与单屏拓扑恢复事务。
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_domain::VirtualDisplayMode;

use super::{
    SystemVirtualDisplayPort,
    rebind::{
        apply_handle_device_rebindings, cg_virtual_device, match_active_handle_with_aliases,
        queue_device_rebindings, same_device_name,
    },
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::VirtualDisplayOwnerKind,
        virtual_display_state::*,
        virtual_display_topology::validate_virtual_display_spec,
        win_idd_driver::{MAX_EXTENDED_VIRTUAL_DISPLAYS, VirtualDisplayMountMode},
    },
};

/// 单屏恢复内部错误：保留类型化防黑屏拒绝，供无头空闲回收识别为预期保留。
pub(super) enum RestorePhysicalError {
    WouldBlackout(String),
    App(AppError),
}

impl RestorePhysicalError {
    pub(super) fn into_app_error(self) -> AppError {
        match self {
            Self::WouldBlackout(reason) => AppError::Conflict(reason),
            Self::App(err) => err,
        }
    }
}

impl From<AppError> for RestorePhysicalError {
    fn from(err: AppError) -> Self {
        Self::App(err)
    }
}

impl From<InfraError> for RestorePhysicalError {
    fn from(err: InfraError) -> Self {
        match err {
            InfraError::WouldBlackout { reason } => Self::WouldBlackout(reason),
            other => Self::App(other.into()),
        }
    }
}

impl VirtualDisplayPort for SystemVirtualDisplayPort {
    /// 与防窥共用挂载锁，自动选槽到驱动登记期间不允许另一申请取走候选槽位。
    fn create_or_activate(
        &self,
        mut spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        let mount = self.lock_mount()?;
        self.merge_persisted()?;
        let slot = {
            let g = self.lock_state()?;
            let free = usize::from(spec.slot) < MAX_EXTENDED_VIRTUAL_DISPLAYS
                && !g.is_slot_occupied(spec.slot);
            if free { spec.slot } else { g.next_free_slot()? }
        };
        let mode = if spec.make_primary || spec.mode == VirtualDisplayMode::SuperScreenExclusive {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            VirtualDisplayMountMode::Extended
        };
        spec.slot = slot;
        self.attach_slot_with_owner_locked(
            &mount,
            slot,
            spec,
            mode,
            VirtualDisplayOwnerKind::UserManual,
        )
    }

    /// 对已挂载的虚拟显示器原地切换分辨率与刷新率（不卸载驱动、不动物理屏拓扑）。
    fn resize_virtual_display(
        &self,
        handle: &VirtualDisplayHandle,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        let spec = VirtualDisplaySpec {
            width,
            height,
            refresh_hz,
            make_primary: handle.mode == VirtualDisplayMode::SuperScreenExclusive,
            mode: handle.mode,
            slot: handle.slot,
        };
        validate_virtual_display_spec(spec)?;
        let _mount = self.lock_mount()?;
        self.merge_persisted()?;
        self.rebind_single_renamed_virtual_device_if_unique()?;
        let Some(resolved) = ({
            let g = self.lock_state()?;
            match_active_handle_with_aliases(&g.active_handles, &g.slot_rename_aliases, handle)
        }) else {
            return Ok(None);
        };
        let Some(resized) = self
            .backend
            .resize_virtual_display_in_place(&resolved, width, height, refresh_hz)?
        else {
            return Ok(None);
        };
        if VirtualDisplayRuntimeState::effective_slot(&resized)
            != VirtualDisplayRuntimeState::effective_slot(&resolved)
            || resized.device_name().is_none_or(|d| d.trim().is_empty())
        {
            return Err(AppError::InvalidState(
                "虚拟显示器原地改分辨率返回的句柄槽位或设备身份无效".to_owned(),
            ));
        }
        Ok(Some(resized))
    }

    /// 单屏恢复对外保持统一 `AppError` 语义；无头回收内部走类型化实现以识别 WouldBlackout。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        restore_physical_topology_impl(self, handle).map_err(RestorePhysicalError::into_app_error)
    }

    /// 取出最近一次 PnP 重启产生的输出名重排映射，供会话句柄在拓扑对齐前同步稳定设备名。
    fn take_device_rebindings(&self) -> Vec<(String, String)> {
        self.pending_device_rebindings
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    /// 受管屏统一走句柄保护检查，避免孤儿卸载绕过占用约束或将会话编号作为 macOS 托管键。
    fn detach_untracked_virtual_display(
        &self,
        display_id: u16,
        device_name: &str,
    ) -> Result<(), AppError> {
        self.merge_persisted()?;
        let trimmed_dev = device_name.trim();
        if trimmed_dev.is_empty() {
            return Err(AppError::InvalidState(format!(
                "无法确认虚拟显示器 #{display_id} 的设备身份（设备名为空），已保留当前状态"
            )));
        }
        // 严格按句柄稳定设备名匹配活跃/持久化句柄，绝不回退到可能复用的数字 display_id。
        let matched = {
            let g = self.lock_state()?;
            let mut matches = g.active_handles.iter().filter(|item| {
                item.device_name()
                    .is_some_and(|dev| same_device_name(dev, trimmed_dev))
            });
            let matched = matches.next();
            if let Some(handle) = matched {
                let slot = VirtualDisplayRuntimeState::effective_slot(handle);
                if matches.next().is_some() {
                    return Err(AppError::InvalidState(format!(
                        "多个槽位对应设备 {trimmed_dev}，请刷新显示器列表后重试"
                    )));
                }
                if g.slot_owners.get(&slot) == Some(&VirtualDisplayOwnerKind::PrivacyTakeover) {
                    return Err(AppError::InvalidState(
                        "防窥专用屏将由防窥模式自动释放".to_owned(),
                    ));
                }
            }
            matched.cloned()
        };
        if let Some(found) = matched {
            return self.restore_physical_topology(&found);
        }
        self.require_online_virtual_device(trimmed_dev)?;
        if cg_virtual_device(&trimmed_dev.to_ascii_lowercase()).is_some() {
            return Err(AppError::InvalidState(
                "未找到此 macOS 虚拟屏的托管句柄，请刷新显示器列表后重试".to_owned(),
            ));
        }
        let fallback = VirtualDisplayHandle::new(display_id, format!("device={trimmed_dev}"));
        self.backend.destroy_virtual_display(&fallback)?;
        Ok(())
    }

    /// 全量恢复与在途接管互斥，防止熄屏成功后引用的句柄已被拔除。
    fn restore_all(&self) -> Result<(), AppError> {
        let _mount = self.lock_mount()?;
        drain_all_virtual_displays_on_port(self)
    }
}

/// 等防窥选定借用屏并完成接管后再核验占用，恢复物理拓扑时仍保留其他 IDD 记录的屏幕。
pub(super) fn restore_physical_topology_impl(
    port: &SystemVirtualDisplayPort,
    handle: &VirtualDisplayHandle,
) -> Result<(), RestorePhysicalError> {
    let _mount = port.lock_mount()?;
    port.merge_persisted()?;
    port.rebind_single_renamed_virtual_device_if_unique()?;
    let (matched, restore, records, conflict, recovered) = {
        let g = port.lock_state()?;
        let found =
            match_active_handle_with_aliases(&g.active_handles, &g.slot_rename_aliases, handle);
        if let Some(target) = &found {
            let slot = VirtualDisplayRuntimeState::effective_slot(target);
            let owner = g.slot_owners.get(&slot);
            if owner == Some(&VirtualDisplayOwnerKind::HeadlessPrimary)
                && g.headless_session_refs > 0
            {
                return Err(AppError::InvalidState(
                    "无头会话正在使用此屏，最后一个会话断开后将自动回收".to_owned(),
                )
                .into());
            }
            if g.privacy_reused_slot == Some(slot)
                || (owner == Some(&VirtualDisplayOwnerKind::PrivacyTakeover)
                    && g.privacy_takeover_refs > 0)
            {
                return Err(AppError::InvalidState(
                    "防窥模式正在使用此屏，请先退出防窥模式".to_owned(),
                )
                .into());
            }
        }
        let restore = match (&found, &g.baseline_snapshot) {
            (Some(target), Some(base)) if g.active_handles.len() == 1 => Some((
                base.clone(),
                g.baseline_ccd_snapshot.clone(),
                g.claimed_devices(Some(VirtualDisplayRuntimeState::effective_slot(target))),
            )),
            _ => None,
        };
        let recovered = found
            .as_ref()
            .and_then(|target| g.recovered_idd_record(target));
        (
            found,
            restore,
            g.active_idd_slots.clone(),
            g.conflicting_slot_device(),
            recovered,
        )
    };
    let Some(target) = matched else {
        let device = handle.device_name().ok_or_else(|| {
            AppError::InvalidState("虚拟屏令牌缺少设备身份，请刷新显示器列表后重试".to_owned())
        })?;
        port.require_online_virtual_device(device)?;
        return Err(AppError::InvalidState(format!(
            "设备 {device} 仍在线，但句柄已失效，请刷新显示器列表后重试"
        ))
        .into());
    };
    // 句柄与恢复记录对不上时，后续拆屏/删记录会拆错设备，必须在任何破坏性操作前拒绝。
    if let Some(slot) = conflict {
        return Err(AppError::InvalidState(format!(
            "虚拟屏槽位 {slot} 的设备记录冲突，已停止操作并保留恢复记录，请刷新显示器列表后重试"
        ))
        .into());
    }
    // 恢复的 Parsec/Amyuni 屏无法确认旧索引归属，逐个拔除会误伤复用槽位，只能交给全量恢复。
    if let Some(record) = &recovered
        && recovered_index_unconfirmed(record)
    {
        return Err(unconfirmed_recovered_index_error(&record.device_name).into());
    }
    // CCD 分离、拓扑恢复和全局屏数写入都会真正改动硬件，必须先按实时拓扑复核全部 MttVDD 归属；
    // 普通单屏卸载的失败必须零副作用，不能借机点亮或改写物理拓扑。
    crate::platform::virtual_display_state::verify_idd_recovery_without_relight(port, &records)?;
    if let Some((base, ccd, preserved)) = restore {
        port.backend
            .restore_topology_preserving_virtuals(&base, ccd.as_ref(), &preserved)?;
    }
    let slot = VirtualDisplayRuntimeState::effective_slot(&target);
    port.backend.destroy_virtual_display(&target)?;
    let rebindings = port.backend.take_device_rebindings()?;
    queue_device_rebindings(&port.pending_device_rebindings, &rebindings);
    if let Some(record) = recovered {
        port.backend.release_protected_idd_slot(&record)?;
    }
    let rebindings_after_protected = port.backend.take_device_rebindings()?;
    queue_device_rebindings(&port.pending_device_rebindings, &rebindings_after_protected);
    {
        let mut gate = port.lock_state()?;
        gate.remove_slot_records(&target, slot);
        apply_handle_device_rebindings(&mut gate, &rebindings);
        apply_handle_device_rebindings(&mut gate, &rebindings_after_protected);
    }
    port.sync_persisted()?;
    Ok(())
}
