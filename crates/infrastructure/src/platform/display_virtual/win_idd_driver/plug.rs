//! IddCx 多驱动插屏握手状态机与激活回填收敛。
//!
//! @author kongweiguang

use std::sync::Arc;

use super::{
    IddDriverController, IddDriverProtocol, PluggedIddSlot, VirtualDisplayDiagKind,
    VirtualDisplayDiagnostic, VirtualDisplayMountMode, counts,
    rebinding::{ParsecKeepaliveHandle, apply_device_rebindings, merge_rebinding_pairs},
};
use crate::{error::InfraError, platform::win_idd_mtt::MttVddOpError};

impl IddDriverController {
    /// 首选协议优先；MttVDD 全局计数无法确认时只跳过该协议，逐屏协议仍按原顺序尝试。
    pub fn plug_in_slot(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u16,
        mode: VirtualDisplayMountMode,
    ) -> Result<(IddDriverProtocol, u16), VirtualDisplayDiagnostic> {
        self.plug_in_slot_with_outcome(slot, width, height, refresh_hz, mode)
            .map(|(protocol, index, _)| (protocol, index))
    }

    /// 完整插屏入口：返回真实 MttVDD 传输已完成的事务结果（含激活设备与重排映射），
    /// 测试替身未实现完整事务时返回 `None` 并保持原有 USB/IOCTL 握手语义。
    pub fn plug_in_slot_with_outcome(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u16,
        mode: VirtualDisplayMountMode,
    ) -> Result<
        (
            IddDriverProtocol,
            u16,
            Option<crate::platform::mtt_vdd_pool::MttVddCountOutcome>,
        ),
        VirtualDisplayDiagnostic,
    > {
        // GPU 探测不属于状态临界区，放在闸门之前避免阻塞查询。
        let encode_gpu = self.transport.probe_encode_gpu();
        let _gate = self.lock_mutation_gate()?;
        let protocol_order = {
            let guard = self.lock_state_diag()?;
            if let Some(existing) = guard.active_slots.iter().find(|item| item.slot == slot) {
                return Ok((existing.protocol, existing.driver_index, None));
            }
            if guard.protected_mtt.iter().any(|entry| entry.slot == slot) {
                return Err(counts::unsafe_count());
            }
            let mut order = vec![
                IddDriverProtocol::MttVdd,
                IddDriverProtocol::ParsecVdd,
                IddDriverProtocol::AmyuniUsbmmiddV2,
            ];
            if let Some(preferred) = guard
                .preferred_driver
                .as_deref()
                .and_then(IddDriverProtocol::from_selector)
                && let Some(pos) = order.iter().position(|p| *p == preferred)
            {
                let chosen = order.remove(pos);
                order.insert(0, chosen);
            }
            order
        };
        let mut elevation_denied: Option<String> = None;
        let mut mtt_unavailable: Option<String> = None;

        for protocol in protocol_order {
            match protocol {
                IddDriverProtocol::MttVdd => {
                    let (target_mtt_count, tracked_outputs) = {
                        let guard = self.lock_state_diag()?;
                        (guard.mtt_count_after(None), guard.tracked_mtt_outputs(None))
                    };
                    let Some(target_mtt_count) = target_mtt_count else {
                        continue;
                    };
                    match self.transport.mtt_attach_display(
                        slot,
                        target_mtt_count,
                        encode_gpu.as_ref(),
                        Some((width, height, refresh_hz)),
                        mode,
                        &tracked_outputs,
                    ) {
                        Ok(outcome) => {
                            let mut rebindings = self
                                .transport
                                .take_mtt_rebindings()
                                .map_err(Self::mtt_error_diag)?;
                            merge_rebinding_pairs(&mut rebindings, outcome.rebound.clone());
                            let idx = u16::from(slot);
                            let mut guard = self.lock_state_diag()?;
                            apply_device_rebindings(&mut guard, &rebindings);
                            // 屏数重新非零，之前那次归零已不再覆盖当前驱动状态。
                            guard.mtt_zero_covered = None;
                            guard.active_slots.push(PluggedIddSlot {
                                slot,
                                protocol: IddDriverProtocol::MttVdd,
                                driver_index: idx,
                                device_name: String::new(),
                                mode,
                            });
                            return Ok((IddDriverProtocol::MttVdd, idx, Some(outcome)));
                        }
                        Err(MttVddOpError::PipeUnavailable(reason)) => {
                            mtt_unavailable.get_or_insert(reason);
                        }
                        Err(err) => {
                            // Busy/WouldBlackout/RollbackPending/ElevationRequired/Timeout/PnpFailed/IoFailure
                            // 必须直接终止当前插屏，禁止降级去抢占其它虚拟屏驱动。
                            return Err(Self::mtt_error_diag(err));
                        }
                    }
                }
                IddDriverProtocol::ParsecVdd => match self.transport.parsec_add_display() {
                    Ok(driver_index) => {
                        let need_heartbeat = self.lock_state_diag()?.parsec_keepalive.is_none();
                        let spawned = if need_heartbeat {
                            match ParsecKeepaliveHandle::spawn(Arc::clone(&self.transport)) {
                                Ok(hb) => Some(hb),
                                Err(err) => {
                                    let remove = self
                                        .transport
                                        .parsec_remove_display(driver_index)
                                        .err()
                                        .map(|remove_err| {
                                            format!("；回滚移除失败：{}", remove_err.message)
                                        })
                                        .unwrap_or_default();
                                    return Err(VirtualDisplayDiagnostic {
                                        kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                                        message: format!(
                                            "Parsec VDD 100ms 保活线程启动失败：{err}{remove}"
                                        ),
                                        user_action_hint:
                                            "请检查系统线程资源或改用 WHQL MttVDD 驱动".to_owned(),
                                    });
                                }
                            }
                        } else {
                            None
                        };
                        let mut guard = self.lock_state_diag()?;
                        if let Some(hb) = spawned {
                            guard.parsec_keepalive = Some(hb);
                        }
                        guard.active_slots.push(PluggedIddSlot {
                            slot,
                            protocol: IddDriverProtocol::ParsecVdd,
                            driver_index,
                            device_name: String::new(),
                            mode,
                        });
                        return Ok((IddDriverProtocol::ParsecVdd, driver_index, None));
                    }
                    Err(diag) if diag.kind == VirtualDisplayDiagKind::ElevationRequired => {
                        elevation_denied.get_or_insert(diag.message);
                    }
                    Err(_) => {}
                },
                IddDriverProtocol::AmyuniUsbmmiddV2 => {
                    match self.transport.amyuni_set_slot(slot, true) {
                        Ok(()) => {
                            let idx = u16::from(slot);
                            let mut guard = self.lock_state_diag()?;
                            guard.active_slots.push(PluggedIddSlot {
                                slot,
                                protocol: IddDriverProtocol::AmyuniUsbmmiddV2,
                                driver_index: idx,
                                device_name: String::new(),
                                mode,
                            });
                            return Ok((IddDriverProtocol::AmyuniUsbmmiddV2, idx, None));
                        }
                        Err(diag) if diag.kind == VirtualDisplayDiagKind::ElevationRequired => {
                            elevation_denied.get_or_insert(diag.message);
                        }
                        Err(_) => {}
                    }
                }
                IddDriverProtocol::PreAttachedIdd => {}
            }
        }

        if self.lock_state_diag()?.mtt_count_after(None).is_none() {
            return Err(counts::unsafe_count());
        }
        if let Some(reason) = elevation_denied {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: reason,
                user_action_hint: "请以管理员提权运行或启动 NNDesk Windows 系统服务".to_owned(),
            });
        }
        if let Some(reason) = mtt_unavailable {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: reason,
                user_action_hint: "请安装 WHQL 签名开源 Virtual-Display-Driver (MttVDD) 后重试"
                    .to_owned(),
            });
        }
        Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "未检测到可握手的签名 IddCx 虚拟显示器驱动（MttVDD / Parsec VDD / Amyuni）"
                .to_owned(),
            user_action_hint: "请安装 WHQL 签名开源 Virtual-Display-Driver (MttVDD) 后重试"
                .to_owned(),
        })
    }

    /// 激活前的失败只允许回滚同一协议、索引和模式的未绑定申请；绑定变化时不覆盖也不拔除。
    pub fn finish_plug(
        &self,
        slot: u8,
        protocol: IddDriverProtocol,
        driver_index: u16,
        mode: VirtualDisplayMountMode,
        activated: Result<String, InfraError>,
    ) -> Result<PluggedIddSlot, InfraError> {
        let pending = |entry: &PluggedIddSlot| {
            entry.protocol == protocol
                && entry.driver_index == driver_index
                && entry.mode == mode
                && entry.device_name.is_empty()
        };
        let name = match activated {
            Ok(name) => name,
            Err(error) => {
                self.unplug_slot_if(slot, pending).map_err(|rollback| {
                    InfraError::VirtualDisplay {
                        reason: format!("{error}，回滚虚拟屏失败：{rollback}"),
                    }
                })?;
                return Err(error);
            }
        };
        let mut state = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        let entry = state
            .active_slots
            .iter_mut()
            .find(|entry| entry.slot == slot && pending(entry))
            .ok_or_else(|| InfraError::Conflict {
                reason: "虚拟屏绑定已变化，请刷新后重试".to_owned(),
            })?;
        entry.device_name = name;
        Ok(entry.clone())
    }
}
