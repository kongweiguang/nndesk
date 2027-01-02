//! Windows 虚拟显示器卸载协调、插屏失败回退与预挂载首选驱动判定逻辑。
//!
//! @author kongweiguang

use nndesk_proto::VirtualDisplayMode;
use nndesk_session_core::ports::media::{VirtualDisplayHandle, VirtualDisplaySpec};

use super::{
    DisplayAdapterInfo, DisplayTopologySnapshot, VirtualDisplayDriverBackend,
    WindowsDisplayBackend, device_name_from_token, make_slot_handle,
    rank_usable_virtual_adapters_with_preference, slot_from_token,
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display_ccd::activate_windows_virtual_adapter,
        virtual_display_win::is_windows_virtual_adapter_usable,
        win_idd_driver::{
            IddDriverController, IddDriverProtocol, PluggedIddSlot, VirtualDisplayDiagnostic,
            VirtualDisplayMountMode,
        },
    },
};

/// 分离前核对驱动绑定，分离后按原快照复核，防止 CCD 等待期间复用的槽位被旧请求拔除。
/// 只有明确设备名且 CCD 分离成功后才能写驱动，两个分支都向调用者说明路径已分离的部分失败。
pub fn execute_windows_virtual_display_destroy<F>(
    handle: &VirtualDisplayHandle,
    untracked_protocol: Option<(IddDriverProtocol, usize)>,
    idd_controller: &IddDriverController,
    detach_adapter: F,
) -> Result<(), InfraError>
where
    F: FnOnce(&str) -> Result<(), InfraError>,
{
    let device_name =
        device_name_from_token(&handle.token).ok_or_else(|| InfraError::VirtualDisplay {
            reason: "无法确定要移除的显示器，请刷新显示器列表后重试".to_owned(),
        })?;
    let slot = slot_from_token(&handle.token);
    let (bindings, _) = idd_controller.active_slots_and_heartbeat()?;
    if bindings.iter().any(|entry| {
        !entry.device_name.is_empty()
            && (Some(entry.slot) == slot) != entry.device_name.eq_ignore_ascii_case(device_name)
    }) {
        return Err(InfraError::VirtualDisplay {
            reason: "虚拟显示器已发生变化，请刷新显示器列表后重试".to_owned(),
        });
    }
    // 真实 MttVDD 池事务会先验证独占租约与防黑屏守卫，再在内部执行唯一一次 CCD 分离。
    let pool_owns_ccd_detach = idd_controller.mtt_pool_owns_ccd_detach(slot, device_name)?;
    let untracked_mtt_pool_owns = slot.is_none()
        && untracked_protocol.is_some_and(|(protocol, other_same_protocol_adapters)| {
            protocol == IddDriverProtocol::MttVdd && other_same_protocol_adapters == 0
        });
    let pool_handles_ccd = pool_owns_ccd_detach || untracked_mtt_pool_owns;
    if !pool_handles_ccd {
        detach_adapter(device_name)?;
    }
    let result = if let Some(slot) = slot {
        idd_controller.unplug_slot_if(slot, |entry| bindings.contains(entry))
    } else if let Some((protocol, other_same_protocol_adapters)) = untracked_protocol {
        if untracked_mtt_pool_owns {
            idd_controller.unplug_untracked_protocol_with_device(
                protocol,
                other_same_protocol_adapters,
                Some(device_name),
            )
        } else {
            idd_controller.unplug_untracked_protocol(protocol, other_same_protocol_adapters)
        }
    } else {
        Ok(())
    };
    match result {
        Ok(()) => Ok(()),
        Err(InfraError::WouldBlackout { reason }) => Err(InfraError::WouldBlackout { reason }),
        Err(err @ (InfraError::Conflict { .. } | InfraError::PermissionDenied { .. }))
            if pool_handles_ccd =>
        {
            Err(err)
        }
        Err(driver_err) => {
            let reason = if pool_handles_ccd {
                format!("无法安全移除虚拟显示器，请稍后重试或重启系统服务（详情：{driver_err}）")
            } else {
                format!(
                    "已分离显示路径，但虚拟显示器驱动更新失败，请重启系统服务后重试（详情：{driver_err}）"
                )
            };
            Err(InfraError::VirtualDisplay { reason })
        }
    }
}

/// 插屏握手失败或无完整事务结果时的回退路径：尝试激活已存在的可用虚拟适配器。
pub(super) fn plug_in_fallback_or_error(
    backend: &WindowsDisplayBackend,
    slot: u8,
    spec: VirtualDisplaySpec,
    mode: VirtualDisplayMountMode,
    claimed_devices: &[String],
    preferred_driver: Option<String>,
    plugged_diag: Option<VirtualDisplayDiagnostic>,
) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
    let domain_mode = if mode == VirtualDisplayMountMode::SuperScreenExclusive {
        VirtualDisplayMode::SuperScreenExclusive
    } else {
        VirtualDisplayMode::Extend
    };
    let is_unclaimed = |dev: &str| !claimed_devices.iter().any(|c| c.eq_ignore_ascii_case(dev));
    let try_activate = |a: &DisplayAdapterInfo, snap: &DisplayTopologySnapshot| {
        activate_windows_virtual_adapter(a, snap, spec.width, spec.height, spec.refresh_hz, mode)
    };
    let adapters = backend.enumerate_adapters()?;
    let usable: Vec<_> = rank_usable_virtual_adapters_with_preference(
        &adapters,
        is_windows_virtual_adapter_usable,
        preferred_driver.as_deref(),
    )
    .into_iter()
    .filter(|(_, item)| is_unclaimed(&item.device_name))
    .collect();
    if usable.is_empty() {
        if let Some(diag) = plugged_diag {
            return Err(diag.into_infra_error());
        }
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "未找到可用签名 IddCx 驱动（{}x{}@{}Hz）",
                spec.width, spec.height, spec.refresh_hz
            ),
        });
    }

    let snapshot = backend.capture_topology_snapshot()?;
    let mut errors = Vec::new();
    for (idx, adapter) in usable {
        match try_activate(&adapter, &snapshot) {
            Ok(()) => {
                let id = u16::try_from(idx.saturating_add(1)).unwrap_or(1);
                return Ok((
                    make_slot_handle(id, slot, domain_mode, &adapter.device_name),
                    None,
                ));
            }
            Err(err) => errors.push(format!("{}: {err}", adapter.device_name)),
        }
    }
    Err(InfraError::VirtualDisplay {
        reason: format!(
            "无法启用虚拟显示器，请检查虚拟显示器驱动状态后重试（详情：{}）",
            errors.join("；")
        ),
    })
}

/// 判断给定用户首选虚拟屏驱动选择器是否属于非主动插屏协议的已挂载第三方适配器。
pub fn should_try_preattached_preferred_first(preferred: Option<&str>) -> bool {
    let Some(sel) = preferred
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    else {
        return false;
    };
    IddDriverProtocol::from_selector(sel).is_none()
}
