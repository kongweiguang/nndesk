//! 虚拟显示器跨进程恢复状态原子落盘、归属复核与全量清理编排。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_session_core::{AppError, ports::media::VirtualDisplayHandle};
use serde::{Deserialize, Serialize};

use super::{
    MAX_PERSISTED_STATE_BYTES, VIRTUAL_DISPLAY_STATE_FILENAME,
    VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION, VirtualDisplayOwnerKind, VirtualDisplayRuntimeState,
    state_err,
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::{
            DisplayTopologySnapshot, SystemVirtualDisplayPort, idd_slot_handle,
            is_virtual_topology_entry,
        },
        virtual_display_ccd_restore::CcdActiveTopologySnapshot,
        win_idd_driver::{IddDriverProtocol, PluggedIddSlot},
    },
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 清理预检失败时只点亮本进程接管的物理屏。未登记的在线设备也要保留，不能因为点屏而误拆。
fn relight_from_live_takeover(
    port: &SystemVirtualDisplayPort,
    live: Option<&DisplayTopologySnapshot>,
) -> Result<(), InfraError> {
    let (baseline, ccd, mut preserved) = {
        let mut state = port.lock_state()?;
        let Some(base) = &state.baseline_snapshot else {
            return Ok(());
        };
        if state.privacy_takeover_refs == 0 || base.active_physical_count() == 0 {
            return Ok(());
        }
        let baseline = base.clone();
        state.privacy_recovery_pending = true;
        (
            baseline,
            state.baseline_ccd_snapshot.clone(),
            state.claimed_devices(None),
        )
    };
    if let Some(snapshot) = live {
        for entry in &snapshot.entries {
            if entry.active
                && is_virtual_topology_entry(entry)
                && !entry.device_name.is_empty()
                && !preserved
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&entry.device_name))
            {
                preserved.push(entry.device_name.clone());
            }
        }
    }
    port.backend()
        .restore_topology_preserving_virtuals(&baseline, ccd.as_ref(), &preserved)
}

/// 点屏成功也必须保留清理失败的原始类型，点屏失败则同时报告两项原因，供调用方安全重试。
pub(crate) fn recovery_error(
    port: &SystemVirtualDisplayPort,
    error: AppError,
    live: Option<&DisplayTopologySnapshot>,
) -> AppError {
    match relight_from_live_takeover(port, live) {
        Ok(()) => error,
        Err(restore) => state_err(format!("{error}，物理屏恢复失败，{restore}")).into(),
    }
}

/// 崩溃恢复的 Parsec/Amyuni 屏无法确认旧驱动索引归属，逐个拔除可能误伤复用槽位，只能交给全量恢复。
pub(crate) fn recovered_index_unconfirmed(record: &PluggedIddSlot) -> bool {
    matches!(
        record.protocol,
        IddDriverProtocol::ParsecVdd | IddDriverProtocol::AmyuniUsbmmiddV2
    )
}

/// 恢复索引无法确认时统一提示显式全量还原，避免用户反复点单个关闭或防窥退出。
pub(crate) fn unconfirmed_recovered_index_error(device: &str) -> AppError {
    AppError::InvalidState(format!(
        "虚拟屏 {device} 来自上次会话的恢复记录，无法确认驱动索引归属；请先执行“恢复物理显示器”（全量还原）清理旧会话虚拟屏后重试"
    ))
}

/// 退出防窥与全量恢复先复核全局计数，失败时允许保底点亮被接管的物理屏。
pub(crate) fn verify_idd_recovery(
    port: &SystemVirtualDisplayPort,
    records: &[PluggedIddSlot],
) -> Result<(), AppError> {
    verify_idd_recovery_impl(port, records, true)
}

/// 普通单屏卸载只做只读复核：冲突必须零硬件副作用返回，不能借机点亮或改写物理拓扑。
pub(crate) fn verify_idd_recovery_without_relight(
    port: &SystemVirtualDisplayPort,
    records: &[PluggedIddSlot],
) -> Result<(), AppError> {
    verify_idd_recovery_impl(port, records, false)
}

/// 两类调用共用同一判据，只有“明确退出防窥/全量恢复”才允许在校验失败时点亮物理屏。
fn verify_idd_recovery_impl(
    port: &SystemVirtualDisplayPort,
    records: &[PluggedIddSlot],
    relight: bool,
) -> Result<(), AppError> {
    if !records
        .iter()
        .any(|record| record.protocol == IddDriverProtocol::MttVdd)
    {
        return Ok(());
    }
    let fail = |error: AppError, live: Option<&DisplayTopologySnapshot>| {
        if relight {
            recovery_error(port, error, live)
        } else {
            error
        }
    };
    let live = port
        .backend()
        .capture_topology_snapshot()
        .map_err(|error| fail(error.into(), None))?;
    if !port
        .backend()
        .observe_idd_slots(records, &live)
        .map_err(|error| fail(error.into(), Some(&live)))?
    {
        let error = AppError::Conflict(
            "无法确认全部虚拟屏的归属，已保留现有屏幕并暂停操作，请核对显示器列表后重试".to_owned(),
        );
        return Err(fail(error, Some(&live)));
    }
    Ok(())
}

/// 恢复文件或设备归属核验失败时尝试解除防窥熄屏，禁止拔屏或覆盖重试依据。
/// 先前已分离但尚未完成驱动清理的设备可能重新上线，每轮都要补齐临时句柄重新核验 CCD。
pub(crate) fn drain_all_virtual_displays_on_port(
    port: &SystemVirtualDisplayPort,
) -> Result<(), AppError> {
    let has_live = {
        let state = port.lock_state()?;
        !state.active_handles.is_empty() || !state.active_idd_slots.is_empty()
    };
    if !has_live && port.backend().mtt_reclamation_busy()? {
        return Err(AppError::from(state_err(
            "MttVDD 正被其它进程占用，已保留现有显示与恢复记录",
        )));
    }
    port.merge_persisted()
        .map_err(|error| recovery_error(port, error.into(), None))?;
    let (mut handles, idd_slots, in_proc_slots, baseline, ccd_base, conflict) = {
        let g = port.lock_state()?;
        (
            g.active_handles.clone(),
            g.active_idd_slots.clone(),
            g.in_process_slots.clone(),
            g.baseline_snapshot.clone(),
            g.baseline_ccd_snapshot.clone(),
            g.conflicting_slot_device(),
        )
    };
    if let Some(slot) = conflict {
        let error = AppError::InvalidState(format!(
            "虚拟屏槽位 {slot} 的设备记录冲突，已停止清理并保留恢复记录"
        ));
        return Err(recovery_error(port, error, None));
    }
    let mut failures = Vec::new();
    for entry in &idd_slots {
        let matched = handles
            .iter()
            .any(|handle| VirtualDisplayRuntimeState::effective_slot(handle) == entry.slot);
        if !matched {
            handles.push(idd_slot_handle(entry));
        }
    }
    verify_idd_recovery(port, &idd_slots)?;
    if !handles.is_empty()
        && let Some(ref snap) = baseline
        && let Err(e) =
            port.backend()
                .restore_topology_preserving_virtuals(snap, ccd_base.as_ref(), &[])
    {
        failures.push(format!("topology_restore: {e}"));
    }
    let handle_count = handles.len();
    let (mut restored, mut destroyed_in_proc) = (Vec::new(), Vec::new());
    for handle in handles {
        let slot_id = VirtualDisplayRuntimeState::effective_slot(&handle);
        match port.backend().destroy_virtual_display(&handle) {
            Ok(()) => {
                if in_proc_slots.contains(&slot_id) {
                    destroyed_in_proc.push(slot_id);
                }
                restored.push(handle);
            }
            Err(err) => failures.push(format!("display_id={}: {err}", handle.display_id)),
        }
    }
    let rem_idd: Vec<PluggedIddSlot> = idd_slots
        .into_iter()
        .filter(|s| !destroyed_in_proc.contains(&s.slot))
        .collect();
    let batch_completed = restored.len() == handle_count
        && !rem_idd.is_empty()
        && port
            .backend()
            .unplug_persisted_idd_slots(&rem_idd)
            .map_err(|e| failures.push(format!("unplug_idd_slots: {e}")))
            .is_ok();
    {
        let mut g = port.lock_state()?;
        for h in &restored {
            g.slot_owners
                .remove(&VirtualDisplayRuntimeState::effective_slot(h));
        }
        g.active_handles.retain(|x| !restored.contains(x));
        g.in_process_slots
            .retain(|s| !destroyed_in_proc.contains(s));
        g.active_idd_slots.retain(|entry| {
            !destroyed_in_proc.contains(&entry.slot)
                && !(batch_completed && rem_idd.contains(entry))
        });
        g.clear_all_if_drained();
    }
    if let Err(err) = port.sync_persisted() {
        failures.push(format!("sync_persisted_state: {err}"));
    }
    failures.is_empty().then_some(()).ok_or_else(|| {
        AppError::from(state_err(format!(
            "部分虚拟显示器未完全还原：{}",
            failures.join("；")
        )))
    })
}

/// 落盘的虚拟显示器恢复状态，供跨进程看门狗与冷启动自愈精确拔除 IddCx 槽位并还原物理主屏。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PersistedVirtualDisplayState {
    pub(crate) schema_version: u32,
    pub(crate) active_handles: Vec<VirtualDisplayHandle>,
    pub(crate) active_idd_slots: Vec<PluggedIddSlot>,
    pub(crate) slot_owners: HashMap<u8, VirtualDisplayOwnerKind>,
    pub(crate) baseline_snapshot: Option<DisplayTopologySnapshot>,
    pub(crate) baseline_ccd_snapshot: Option<CcdActiveTopologySnapshot>,
}

/// 计算指定配置根目录下跨进程虚拟显示器恢复状态文件的完整路径。
pub fn virtual_display_state_path(config_root: &Path) -> PathBuf {
    config_root.join(VIRTUAL_DISPLAY_STATE_FILENAME)
}

/// 从磁盘加载跨进程虚拟显示器恢复状态；文件不存在返回 `Ok(None)`。
pub(crate) fn load_persisted_state(
    path: &Path,
) -> Result<Option<PersistedVirtualDisplayState>, InfraError> {
    ensure_regular_or_missing(path)?;
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(InfraError::storage_io("读取状态元数据", e)),
    };
    if len > MAX_PERSISTED_STATE_BYTES {
        return Err(state_err(format!("状态文件过大（{len} 字节）")));
    }
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(InfraError::storage_io("读取虚拟显示器状态文件", e)),
    };
    let parsed: PersistedVirtualDisplayState =
        serde_json::from_str(&raw).map_err(|e| state_err(format!("解析状态文件失败：{e}")))?;
    if parsed.schema_version != VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION {
        return Err(state_err("不支持的状态版本"));
    }
    Ok(Some(parsed))
}

/// 原子持久化虚拟显示器活跃句柄、槽位归属与 GDI/CCD 双基线快照；全部为空时删除状态文件。
pub(crate) fn save_persisted_state(
    path: &Path,
    g: &VirtualDisplayRuntimeState,
) -> Result<(), InfraError> {
    if g.active_handles.is_empty() && g.active_idd_slots.is_empty() && g.baseline_snapshot.is_none()
    {
        return remove_persisted_state(path);
    }
    let payload = PersistedVirtualDisplayState {
        schema_version: VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION,
        active_handles: g.active_handles.clone(),
        active_idd_slots: g.active_idd_slots.clone(),
        slot_owners: g.slot_owners.clone(),
        baseline_snapshot: g.baseline_snapshot.clone(),
        baseline_ccd_snapshot: g.baseline_ccd_snapshot.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| state_err(format!("序列化状态失败：{e}")))?;
    atomic_write_file(path, &bytes)
}

/// 幂等移除虚拟显示器恢复状态文件。
pub(crate) fn remove_persisted_state(path: &Path) -> Result<(), InfraError> {
    ensure_regular_or_missing(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(InfraError::storage_io("清理虚拟显示器恢复状态文件", err)),
    }
}
