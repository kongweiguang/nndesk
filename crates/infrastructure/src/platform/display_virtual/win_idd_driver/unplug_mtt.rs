//! MttVDD 受保护冷启动槽位释放、跨进程占用探测、空闲回收与孤儿屏卸载逻辑。
//!
//! @author kongweiguang

use super::{
    IddDriverController, IddDriverProtocol, MAX_EXTENDED_VIRTUAL_DISPLAYS, PluggedIddSlot,
    counts, rebinding::apply_device_rebindings,
};
use crate::{error::InfraError, platform::win_idd_mtt::MttVddOpError};

impl IddDriverController {
    /// 崩溃恢复的受保护屏被单独关闭时同步移除保护并按下调后的在线屏数写驱动。
    /// 端口恢复记录与控制器保护台账必须同时收敛，否则驱动会保留已关闭槽位，
    /// 下次插屏会把它当成未知屏或重复占位；仍在本进程绑定的槽位交回 `unplug_slot_if`，不得重复扣减。
    pub fn release_protected_mtt(&self, record: &PluggedIddSlot) -> Result<(), InfraError> {
        if record.protocol != IddDriverProtocol::MttVdd {
            return Ok(());
        }
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器操作锁已中毒".to_owned(),
            })?;
        let (remaining, tracked_outputs) = {
            let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            })?;
            if guard
                .active_slots
                .iter()
                .any(|entry| entry.slot == record.slot)
            {
                return Ok(());
            }
            if !guard
                .protected_mtt
                .iter()
                .any(|entry| counts::same_mtt(entry, record))
            {
                return Ok(());
            }
            if guard.mtt_inventory == counts::MttInventory::Unidentified {
                return Err(counts::unsafe_count().into_infra_error());
            }
            let was_live = guard.mtt_live_protected.contains(&record.slot);
            let owned = guard
                .active_slots
                .iter()
                .filter(|entry| entry.protocol == IddDriverProtocol::MttVdd)
                .count();
            let live_after = guard
                .mtt_live_protected
                .len()
                .saturating_sub(usize::from(was_live));
            let remaining = live_after + owned;
            if remaining > MAX_EXTENDED_VIRTUAL_DISPLAYS {
                return Err(counts::unsafe_count().into_infra_error());
            }
            (
                remaining as u8,
                guard.tracked_mtt_outputs(Some(record.slot)),
            )
        };
        let rebindings = self.unplug_driver_entry(
            record,
            remaining,
            &tracked_outputs,
            Some(record.device_name.as_str()),
        )?;
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        if let Some(pos) = guard
            .protected_mtt
            .iter()
            .position(|entry| counts::same_mtt(entry, record))
        {
            guard.protected_mtt.remove(pos);
        }
        apply_device_rebindings(&mut guard, &rebindings);
        guard.mtt_live_protected.retain(|slot| *slot != record.slot);
        guard.mtt_zero_covered = if remaining == 0 {
            Some(guard.protected_mtt.clone())
        } else {
            None
        };
        Ok(())
    }

    /// 查询其它进程是否持有 MttVDD 跨进程活跃占用锁。
    pub fn mtt_other_process_active(&self) -> Result<bool, InfraError> {
        self.transport
            .mtt_other_process_active()
            .map_err(MttVddOpError::into_infra_error)
    }

    /// 启动自愈时尝试恢复上次失败/崩溃遗留的 MttVDD 事务日志。
    pub fn recover_pending_mtt_transaction(&self) -> Result<bool, InfraError> {
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器操作锁已中毒".to_owned(),
            })?;
        self.transport
            .mtt_recover_pending()
            .map_err(MttVddOpError::into_infra_error)
    }

    /// 仅在无任何进程内绑定或保护记录时回收空闲的托管 MttVDD；保留无头唯一显示。
    pub fn reset_idle_managed_mtt(&self) -> Result<(), InfraError> {
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器操作锁已中毒".to_owned(),
            })?;
        {
            let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            })?;
            if !guard.active_slots.is_empty() || !guard.protected_mtt.is_empty() {
                return Ok(());
            }
        }
        self.transport
            .mtt_reclaim_idle()
            .map(|_| ())
            .map_err(MttVddOpError::into_infra_error)
    }

    /// 孤儿屏路径无权清除冷启动保护，枚举缺失或存在未知在线屏时禁止归零。
    /// 写入成功后记录已覆盖范围，供随后同一批恢复记录的批量清理避免重复下发。
    /// GPU 探测放在锁外，之后与插屏共用同一临界区核验绑定并写入，保护探测期间新挂载的屏。
    pub fn unplug_untracked_protocol(
        &self,
        protocol: IddDriverProtocol,
        other_same_protocol_adapters: usize,
    ) -> Result<(), InfraError> {
        self.unplug_untracked_protocol_with_device(protocol, other_same_protocol_adapters, None)
    }

    /// 孤儿屏卸载的完整入口：真实 MttVDD 池事务可携带目标设备名，由池在独占锁与防黑屏守卫后
    /// 统一执行唯一一次 CCD 分离。
    pub fn unplug_untracked_protocol_with_device(
        &self,
        protocol: IddDriverProtocol,
        other_same_protocol_adapters: usize,
        target_device: Option<&str>,
    ) -> Result<(), InfraError> {
        if protocol != IddDriverProtocol::MttVdd || other_same_protocol_adapters > 0 {
            return Ok(());
        }
        let gpu = self.transport.probe_encode_gpu();
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器操作锁已中毒".to_owned(),
            })?;
        {
            let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            })?;
            if guard.mtt_inventory != counts::MttInventory::Matched
                || !guard.protected_mtt.is_empty()
                || guard
                    .active_slots
                    .iter()
                    .any(|entry| entry.protocol == protocol)
            {
                return Ok(());
            }
        }
        let rebindings = self.transport_release_mtt(0, gpu.as_ref(), &[], target_device)?;
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        apply_device_rebindings(&mut guard, &rebindings);
        guard.mtt_zero_covered = Some(guard.protected_mtt.clone());
        Ok(())
    }
}
