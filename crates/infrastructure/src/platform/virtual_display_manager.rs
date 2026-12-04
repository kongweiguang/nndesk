//! 多槽位虚拟显示器与超级屏拓扑安全管理器（`SystemVirtualDisplayPort`）。
//!
//! 职责与红线：
//! - 支持按槽位动态挂载最多 **3 块扩展虚拟屏**（物理+虚拟合计上限 **5 块**）、按槽位单独拔除、无头自动建主屏与超级屏切换；
//! - 首次激活前原子保存物理基线至 `virtual_display_state.json`，崩溃后冷启动自动自愈还原。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_domain::VirtualDisplayMode;

use crate::{
    error::InfraError,
    platform::{
        virtual_display::{
            DisplayTopologySnapshot, VirtualDisplayDriverBackend, VirtualDisplayProbeReport,
            WindowsDisplayBackend, device_name_from_token, probe_from_adapters, slot_from_token,
        },
        virtual_display_state::{
            load_persisted_state, remove_persisted_state, save_persisted_state,
        },
        win_idd_driver::{
            MAX_EXTENDED_VIRTUAL_DISPLAYS, PluggedIddSlot, VirtualDisplayDiagnostic,
            VirtualDisplayMountMode, validate_virtual_slot_quota,
        },
    },
};

const MIN_VIRTUAL_WIDTH: u32 = 640;
const MAX_VIRTUAL_WIDTH: u32 = 7680;
const MIN_VIRTUAL_HEIGHT: u32 = 480;
const MAX_VIRTUAL_HEIGHT: u32 = 4320;
const MIN_VIRTUAL_REFRESH_HZ: u16 = 30;
const MAX_VIRTUAL_REFRESH_HZ: u16 = 240;

#[derive(Default)]
struct VirtualDisplayState {
    active_handles: Vec<VirtualDisplayHandle>,
    active_idd_slots: Vec<PluggedIddSlot>,
    in_process_slots: Vec<u8>,
    baseline_snapshot: Option<DisplayTopologySnapshot>,
}

/// 实现 `VirtualDisplayPort` 的多槽位虚拟屏与超级屏拓扑安全管理器。
#[derive(Clone)]
pub struct SystemVirtualDisplayPort {
    backend: Arc<dyn VirtualDisplayDriverBackend>,
    state: Arc<Mutex<VirtualDisplayState>>,
    state_path: Option<PathBuf>,
}

impl Default for SystemVirtualDisplayPort {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemVirtualDisplayPort {
    /// 构造默认宿主虚拟显示器管理器。
    pub fn new() -> Self {
        Self::with_backend(Arc::new(WindowsDisplayBackend::new()))
    }

    /// 构造启用跨进程恢复状态落盘（`virtual_display_state.json`）的虚拟显示器管理器。
    pub fn with_state_file(state_path: PathBuf) -> Self {
        Self::with_backend_and_state_file(Arc::new(WindowsDisplayBackend::new()), state_path)
    }

    /// 注入自定义驱动后端。
    pub fn with_backend(backend: Arc<dyn VirtualDisplayDriverBackend>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(VirtualDisplayState::default())),
            state_path: None,
        }
    }

    /// 注入自定义驱动后端并启用跨进程持久化状态文件。
    pub fn with_backend_and_state_file(
        backend: Arc<dyn VirtualDisplayDriverBackend>,
        state_path: PathBuf,
    ) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(VirtualDisplayState::default())),
            state_path: Some(state_path),
        }
    }

    /// 执行只读显示适配器探测。
    pub fn probe(&self) -> Result<VirtualDisplayProbeReport, AppError> {
        let adapters = self.backend.enumerate_adapters()?;
        Ok(probe_from_adapters(&adapters))
    }

    /// 执行只读物理拓扑快照采集。
    pub fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, AppError> {
        Ok(self.backend.capture_topology_snapshot()?)
    }

    /// 返回当前活跃虚拟屏句柄列表。
    pub fn active_handles(&self) -> Result<Vec<VirtualDisplayHandle>, AppError> {
        Ok(self.lock_state()?.active_handles.clone())
    }

    /// 返回首次激活前保存的物理拓扑基线快照。
    pub fn saved_baseline_snapshot(&self) -> Result<Option<DisplayTopologySnapshot>, AppError> {
        Ok(self.lock_state()?.baseline_snapshot.clone())
    }

    /// 进程冷启动自检入口：自动清理并还原崩溃遗留的虚拟屏槽位。
    pub fn startup_self_heal(&self) -> Result<(), AppError> {
        self.restore_all()
    }

    /// 无物理显示器（无头主机）自动创建 1 块虚拟主屏。
    pub fn ensure_headless_primary_display(
        &self,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        let snapshot = self.backend.capture_topology_snapshot()?;
        if snapshot.active_physical_count() > 0 || !self.active_handles()?.is_empty() {
            return Ok(None);
        }
        let spec = VirtualDisplaySpec::super_screen(width, height, refresh_hz);
        let handle = self.attach_slot(0, spec, VirtualDisplayMountMode::HeadlessPrimary)?;
        Ok(Some(handle))
    }

    /// 按槽位动态挂载虚拟屏，严格执行 3 扩展屏与 5 总屏配额检查，并在入表前统一归一化句柄 `slot`/`mode`。
    pub fn attach_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        self.merge_persisted_state_into_memory()?;

        let live_snapshot = self.backend.capture_topology_snapshot()?;
        let (current_virtual_count, claimed_devices, need_baseline) = {
            let guard = self.lock_state()?;
            let claimed: Vec<String> = guard
                .active_handles
                .iter()
                .filter_map(|h| device_name_from_token(&h.token).map(str::to_owned))
                .collect();
            (
                guard.active_handles.len(),
                claimed,
                guard.baseline_snapshot.is_none(),
            )
        };

        validate_virtual_slot_quota(
            slot,
            current_virtual_count,
            live_snapshot.active_physical_count(),
            mode,
        )
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;

        let (mut handle, maybe_idd_slot) =
            self.backend
                .create_virtual_display_in_slot(slot, spec, mode, &claimed_devices)?;
        handle.slot = slot;
        handle.mode = if mode == VirtualDisplayMountMode::SuperScreenExclusive {
            VirtualDisplayMode::SuperScreenExclusive
        } else {
            VirtualDisplayMode::Extend
        };

        {
            let mut guard = self.lock_state()?;
            if need_baseline && guard.baseline_snapshot.is_none() {
                guard.baseline_snapshot = Some(live_snapshot);
            }
            if !guard.active_handles.iter().any(|item| item == &handle) {
                guard.active_handles.push(handle.clone());
            }
            if let Some(idd_slot) = maybe_idd_slot {
                if !guard.in_process_slots.contains(&idd_slot.slot) {
                    guard.in_process_slots.push(idd_slot.slot);
                }
                if !guard
                    .active_idd_slots
                    .iter()
                    .any(|s| s.slot == idd_slot.slot)
                {
                    guard.active_idd_slots.push(idd_slot);
                }
            }
        }
        self.sync_persisted_state()?;
        Ok(handle)
    }

    /// 按槽位号单独拔除指定虚拟屏而不影响其余活跃虚拟屏。
    pub fn detach_slot(&self, slot: u8) -> Result<(), AppError> {
        self.merge_persisted_state_into_memory()?;
        let target = {
            let guard = self.lock_state()?;
            guard
                .active_handles
                .iter()
                .find(|h| h.slot == slot || slot_from_token(&h.token) == Some(slot))
                .cloned()
        };
        let Some(handle) = target else {
            return Err(AppError::NotFound(format!(
                "未找到槽位 slot={slot} 的活跃虚拟显示器"
            )));
        };
        self.restore_physical_topology(&handle)
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, VirtualDisplayState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "虚拟显示器拓扑状态锁已中毒".to_owned(),
        })
    }

    fn next_free_slot(&self) -> Result<u8, InfraError> {
        let guard = self.lock_state()?;
        for candidate in 0..(MAX_EXTENDED_VIRTUAL_DISPLAYS as u8) {
            let used = guard
                .active_handles
                .iter()
                .any(|h| h.slot == candidate || slot_from_token(&h.token) == Some(candidate));
            if !used && guard.active_handles.len() < MAX_EXTENDED_VIRTUAL_DISPLAYS {
                return Ok(candidate);
            }
        }
        u8::try_from(guard.active_handles.len()).map_err(|_| InfraError::VirtualDisplay {
            reason: "虚拟显示器槽位编号溢出".to_owned(),
        })
    }

    fn merge_persisted_state_into_memory(&self) -> Result<(), InfraError> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        let Some(disk_state) = load_persisted_state(path)? else {
            return Ok(());
        };
        if disk_state.active_handles.is_empty() && disk_state.active_idd_slots.is_empty() {
            let _ = remove_persisted_state(path);
            return Ok(());
        }
        let mut guard = self.lock_state()?;
        if guard.baseline_snapshot.is_none() {
            guard.baseline_snapshot = disk_state.baseline_snapshot;
        }
        for handle in disk_state.active_handles {
            if !guard.active_handles.iter().any(|item| item == &handle) {
                guard.active_handles.push(handle);
            }
        }
        for slot in disk_state.active_idd_slots {
            if !guard
                .active_idd_slots
                .iter()
                .any(|item| item.slot == slot.slot)
            {
                guard.active_idd_slots.push(slot);
            }
        }
        Ok(())
    }

    fn sync_persisted_state(&self) -> Result<(), InfraError> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        let (handles, slots, baseline) = {
            let guard = self.lock_state()?;
            (
                guard.active_handles.clone(),
                guard.active_idd_slots.clone(),
                guard.baseline_snapshot.clone(),
            )
        };
        save_persisted_state(path, &handles, &slots, baseline.as_ref())
    }
}

impl VirtualDisplayPort for SystemVirtualDisplayPort {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let slot = if usize::from(spec.slot) < MAX_EXTENDED_VIRTUAL_DISPLAYS {
            let in_use = self
                .lock_state()?
                .active_handles
                .iter()
                .any(|h| h.slot == spec.slot || slot_from_token(&h.token) == Some(spec.slot));
            if in_use {
                self.next_free_slot()?
            } else {
                spec.slot
            }
        } else {
            self.next_free_slot()?
        };
        let mode = if spec.make_primary || spec.mode == VirtualDisplayMode::SuperScreenExclusive {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            VirtualDisplayMountMode::Extended
        };
        let mut adjusted = spec;
        adjusted.slot = slot;
        self.attach_slot(slot, adjusted, mode)
    }

    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.merge_persisted_state_into_memory()?;
        let (matched_handle, restore_baseline_first) = {
            let guard = self.lock_state()?;
            let found = guard
                .active_handles
                .iter()
                .find(|item| *item == handle || item.display_id == handle.display_id)
                .cloned();
            let is_last = guard.active_handles.len() == 1 && found.is_some();
            let baseline = if is_last {
                guard.baseline_snapshot.clone()
            } else {
                None
            };
            (found, baseline)
        };
        let Some(target_handle) = matched_handle else {
            return Err(AppError::NotFound(format!(
                "未找到受托管的虚拟显示器句柄（display_id={}）",
                handle.display_id
            )));
        };

        if let Some(ref baseline) = restore_baseline_first {
            self.backend.restore_topology_snapshot(baseline)?;
        }
        self.backend.destroy_virtual_display(&target_handle)?;

        let target_slot = slot_from_token(&target_handle.token).unwrap_or(target_handle.slot);
        {
            let mut guard = self.lock_state()?;
            guard.active_handles.retain(|item| item != &target_handle);
            guard
                .active_idd_slots
                .retain(|item| item.slot != target_slot);
            guard.in_process_slots.retain(|&s| s != target_slot);
            if guard.active_handles.is_empty() {
                guard.active_idd_slots.clear();
                guard.in_process_slots.clear();
                guard.baseline_snapshot = None;
            }
        }
        self.sync_persisted_state()?;
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        let mut failures = Vec::new();
        if let Err(err) = self.merge_persisted_state_into_memory() {
            failures.push(format!("load_persisted_state: {err}"));
        }

        let (handles, idd_slots, in_proc_slots, baseline) = {
            let guard = self.lock_state()?;
            (
                guard.active_handles.clone(),
                guard.active_idd_slots.clone(),
                guard.in_process_slots.clone(),
                guard.baseline_snapshot.clone(),
            )
        };
        if handles.is_empty() && idd_slots.is_empty() {
            self.lock_state()?.baseline_snapshot = None;
            if let Some(ref path) = self.state_path
                && let Err(err) = remove_persisted_state(path)
            {
                failures.push(format!("remove_persisted_state: {err}"));
            }
            return if failures.is_empty() {
                Ok(())
            } else {
                Err(AppError::from(InfraError::VirtualDisplay {
                    reason: format!("虚拟显示器恢复状态异常：{}", failures.join("；")),
                }))
            };
        }

        if let Some(ref snapshot) = baseline
            && let Err(err) = self.backend.restore_topology_snapshot(snapshot)
        {
            failures.push(format!("topology_restore: {err}"));
        }

        let mut restored = Vec::new();
        let mut destroyed_in_proc_slots = Vec::new();
        for handle in handles {
            let slot_id = slot_from_token(&handle.token).unwrap_or(handle.slot);
            match self.backend.destroy_virtual_display(&handle) {
                Ok(()) => {
                    if in_proc_slots.contains(&slot_id) {
                        destroyed_in_proc_slots.push(slot_id);
                    }
                    restored.push(handle);
                }
                Err(err) => failures.push(format!("display_id={}: {err}", handle.display_id)),
            }
        }
        let remaining_idd_slots: Vec<PluggedIddSlot> = idd_slots
            .into_iter()
            .filter(|s| !destroyed_in_proc_slots.contains(&s.slot))
            .collect();
        let mut remaining_unplugged_ok = true;
        if !remaining_idd_slots.is_empty()
            && let Err(err) = self
                .backend
                .unplug_persisted_idd_slots(&remaining_idd_slots)
        {
            remaining_unplugged_ok = false;
            failures.push(format!("unplug_idd_slots: {err}"));
        }

        {
            let mut guard = self.lock_state()?;
            guard.active_handles.retain(|item| !restored.contains(item));
            guard
                .in_process_slots
                .retain(|s| !destroyed_in_proc_slots.contains(s));
            guard
                .active_idd_slots
                .retain(|s| !destroyed_in_proc_slots.contains(&s.slot));
            if remaining_unplugged_ok {
                guard.active_idd_slots.clear();
            }
            if guard.active_handles.is_empty() && guard.active_idd_slots.is_empty() {
                guard.in_process_slots.clear();
                guard.baseline_snapshot = None;
            }
        }
        if let Err(err) = self.sync_persisted_state() {
            failures.push(format!("sync_persisted_state: {err}"));
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::from(InfraError::VirtualDisplay {
                reason: format!("部分虚拟显示器未能完全还原：{}", failures.join("；")),
            }))
        }
    }
}

fn validate_virtual_display_spec(spec: VirtualDisplaySpec) -> Result<(), InfraError> {
    if !(MIN_VIRTUAL_WIDTH..=MAX_VIRTUAL_WIDTH).contains(&spec.width)
        || !(MIN_VIRTUAL_HEIGHT..=MAX_VIRTUAL_HEIGHT).contains(&spec.height)
    {
        return Err(InfraError::invalid_input(
            "virtual_display.resolution",
            format!(
                "虚拟显示器分辨率 {}x{} 超出支持范围",
                spec.width, spec.height
            ),
        ));
    }
    if !(MIN_VIRTUAL_REFRESH_HZ..=MAX_VIRTUAL_REFRESH_HZ).contains(&spec.refresh_hz) {
        return Err(InfraError::invalid_input(
            "virtual_display.refresh_hz",
            format!("虚拟显示器刷新率 {}Hz 超出支持范围", spec.refresh_hz),
        ));
    }
    Ok(())
}
