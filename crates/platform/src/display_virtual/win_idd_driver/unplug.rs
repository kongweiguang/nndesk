//! IddCx 单槽拔屏、冷启动持久化批量清理与底层驱动卸载分发。
//!
//! @author kongweiguang

use super::{
    IddDriverController, IddDriverProtocol, PluggedIddSlot, VirtualDisplayDiagnostic, counts,
    rebinding::{apply_device_rebindings, merge_rebinding_pairs},
};
use crate::{
    error::InfraError,
    platform::win_idd_mtt::{HardwareEncodeGpuBinding, MttVddOpError},
};

impl IddDriverController {
    /// 插屏失败回滚时可能尚无设备名，直接按本次申请的槽位清理。
    pub fn unplug_slot(&self, slot: u8) -> Result<(), InfraError> {
        self.unplug_slot_if(slot, |_| true)
    }

    /// CCD 查询期间不占用控制器锁，回滚和正常拔屏共用冷启动保护下限，避免连带关闭旧屏。
    /// 写入成功后才移除绑定，末个 Parsec 心跳在锁外停止，失败时保留原索引与心跳供重试。
    pub(crate) fn unplug_slot_if(
        &self,
        slot: u8,
        still_bound: impl FnOnce(&PluggedIddSlot) -> bool,
    ) -> Result<(), InfraError> {
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器操作锁已中毒".to_owned(),
            })?;
        let (entry, remaining_mtt, tracked_outputs) = {
            let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            })?;
            let Some(entry) = guard.active_slots.iter().find(|item| item.slot == slot) else {
                return Ok(());
            };
            if !still_bound(entry) {
                return Err(InfraError::VirtualDisplay {
                    reason: "虚拟屏槽位已重新绑定，已保留新设备，请刷新显示器列表".to_owned(),
                });
            }
            let is_mtt = entry.protocol == IddDriverProtocol::MttVdd;
            let remaining_mtt = if is_mtt {
                guard
                    .mtt_count_after(Some(slot))
                    .ok_or_else(|| counts::unsafe_count().into_infra_error())?
            } else {
                0
            };
            let tracked = if is_mtt {
                guard.tracked_mtt_outputs(Some(slot))
            } else {
                Vec::new()
            };
            (entry.clone(), remaining_mtt, tracked)
        };
        let target_device = (entry.protocol == IddDriverProtocol::MttVdd
            && !entry.device_name.trim().is_empty())
        .then_some(entry.device_name.as_str());
        let rebindings =
            self.unplug_driver_entry(&entry, remaining_mtt, &tracked_outputs, target_device)?;
        let heartbeat_to_stop = {
            let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            })?;
            let Some(pos) = guard.active_slots.iter().position(|item| item.slot == slot) else {
                return Err(InfraError::Conflict {
                    reason: "虚拟屏槽位已在驱动事务期间被移除，请刷新显示器列表".to_owned(),
                });
            };
            guard.active_slots.remove(pos);
            apply_device_rebindings(&mut guard, &rebindings);
            if entry.protocol == IddDriverProtocol::MttVdd && remaining_mtt == 0 {
                // 归零同时释放了离线旧屏的驱动占用，记下已覆盖的集合供随后的批量清记录去重。
                guard.mtt_zero_covered = Some(guard.protected_mtt.clone());
            }
            let has_remaining_parsec = guard
                .active_slots
                .iter()
                .any(|s| s.protocol == IddDriverProtocol::ParsecVdd);
            if !has_remaining_parsec {
                guard.parsec_keepalive.take()
            } else {
                None
            }
        };
        drop(heartbeat_to_stop);
        Ok(())
    }

    /// 冷启动记录不能覆盖进程内新挂载或待重试的绑定。批量写入可能将整组屏数归零，
    /// 仅当显式清理覆盖全部受保护设备，且无进程内绑定和未知在线屏时才允许归零。
    pub fn unplug_persisted_slots(&self, slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        if slots.is_empty() {
            return Ok(());
        }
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
            if !guard.active_slots.is_empty() {
                return Err(InfraError::VirtualDisplay {
                    reason: "仍有受管虚拟屏，已暂停批量清理，请在释放后重试".to_owned(),
                });
            }
            if slots
                .iter()
                .any(|item| item.protocol == IddDriverProtocol::MttVdd)
                && (guard.mtt_inventory == counts::MttInventory::Unidentified
                    || !guard
                        .protected_mtt
                        .iter()
                        .all(|old| slots.iter().any(|item| counts::same_mtt(old, item))))
            {
                return Err(counts::unsafe_count().into_infra_error());
            }
        }
        let mut errors = Vec::new();
        let mut mtt_done = false;
        for item in slots {
            if item.protocol == IddDriverProtocol::MttVdd {
                if mtt_done {
                    continue;
                }
                mtt_done = true;
                // 同一批屏已由单屏卸载写到 0 时不再重复下发，否则清完记录还须补一次真实归零。
                let already_clear = {
                    let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                        reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
                    })?;
                    guard.mtt_zero_covered.as_ref().is_some_and(|covered| {
                        slots
                            .iter()
                            .filter(|item| item.protocol == IddDriverProtocol::MttVdd)
                            .all(|item| covered.iter().any(|done| counts::same_mtt(done, item)))
                    })
                };
                if already_clear {
                    let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                        reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
                    })?;
                    guard.protected_mtt.clear();
                    guard.mtt_inventory = counts::MttInventory::Matched;
                    guard.mtt_live_protected.clear();
                    guard.mtt_zero_covered = Some(Vec::new());
                } else {
                    let tracked_outputs = self
                        .state
                        .lock()
                        .map_err(|_| InfraError::VirtualDisplay {
                            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
                        })?
                        .tracked_mtt_outputs(None);
                    match self.unplug_driver_entry(item, 0, &tracked_outputs, None) {
                        Ok(rebindings) => {
                            let mut guard =
                                self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                                    reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
                                })?;
                            apply_device_rebindings(&mut guard, &rebindings);
                            guard.mtt_zero_covered = Some(
                                slots
                                    .iter()
                                    .filter(|item| item.protocol == IddDriverProtocol::MttVdd)
                                    .cloned()
                                    .collect(),
                            );
                            guard.protected_mtt.clear();
                            guard.mtt_inventory = counts::MttInventory::Matched;
                            guard.mtt_live_protected.clear();
                        }
                        Err(err) => errors.push(err.to_string()),
                    }
                }
            } else if let Err(err) = self.unplug_driver_entry(item, 0, &[], None) {
                errors.push(err.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(InfraError::VirtualDisplay {
                reason: format!(
                    "冷启动回收虚拟显示器驱动槽位部分失败：{}",
                    errors.join("；")
                ),
            })
        }
    }

    /// 发送 MttVDD 释放事务并收集 PnP 重启重排映射；调用方不得持有状态互斥锁。
    pub(super) fn transport_release_mtt(
        &self,
        remaining_count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        tracked_outputs: &[String],
        target_device: Option<&str>,
    ) -> Result<Vec<(String, String)>, InfraError> {
        let outcome = self
            .transport
            .mtt_release_display(remaining_count, gpu, tracked_outputs, target_device)
            .map_err(MttVddOpError::into_infra_error)?;
        let mut rebindings = outcome.rebound;
        merge_rebinding_pairs(
            &mut rebindings,
            self.transport
                .take_mtt_rebindings()
                .map_err(MttVddOpError::into_infra_error)?,
        );
        Ok(rebindings)
    }

    /// 执行单槽卸载的底层协议调用；调用方持有操作闸门但不持有状态互斥锁。
    pub(super) fn unplug_driver_entry(
        &self,
        entry: &PluggedIddSlot,
        remaining_mtt: u8,
        tracked_outputs: &[String],
        target_device: Option<&str>,
    ) -> Result<Vec<(String, String)>, InfraError> {
        match entry.protocol {
            IddDriverProtocol::MttVdd => {
                let gpu = self.transport.probe_encode_gpu();
                self.transport_release_mtt(
                    remaining_mtt,
                    gpu.as_ref(),
                    tracked_outputs,
                    target_device,
                )
            }
            IddDriverProtocol::ParsecVdd => {
                self.transport
                    .parsec_remove_display(entry.driver_index)
                    .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
                Ok(Vec::new())
            }
            IddDriverProtocol::AmyuniUsbmmiddV2 => {
                self.transport
                    .amyuni_set_slot(entry.slot, false)
                    .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
                Ok(Vec::new())
            }
            IddDriverProtocol::PreAttachedIdd => Ok(Vec::new()),
        }
    }
}
