//! 多槽位虚拟显示器、所有权隔离（`HeadlessPrimary` / `PrivacyTakeover` / `UserManual`）与多会话引用计数安全管理器。
//!
//! @author kongweiguang

mod port_impl;
mod rebind;
mod sessions;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use nndesk_proto::VirtualDisplayMode;
use nndesk_session_core::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplaySpec},
};
use rebind::{apply_handle_device_rebindings, queue_device_rebindings};

use crate::{
    error::InfraError,
    platform::{
        virtual_display::{
            DisplayTopologySnapshot, VirtualDisplayDriverBackend, VirtualDisplayOwnerKind,
            VirtualDisplayProbeReport, probe_from_adapters,
        },
        virtual_display_state::*,
        virtual_display_topology::validate_virtual_display_spec,
        win_idd_driver::*,
    },
};

/// 最后一个认证会话断开后，无头自动主虚拟屏保留等待断线重连的宽限期（15 秒）。
pub const HEADLESS_RECLAIM_GRACE: Duration = Duration::from_secs(15);

/// 统一首选驱动的空白与 `auto` 归一化，避免不同平台后端对自动选择产生不同理解。
fn normalize_preferred_driver(preferred: Option<String>) -> Option<String> {
    preferred
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
}

/// 实现 `VirtualDisplayPort` 的多槽位虚拟屏与超级屏拓扑安全管理器。
#[derive(Clone)]
pub struct SystemVirtualDisplayPort {
    backend: Arc<dyn VirtualDisplayDriverBackend>,
    /// 端口层保存同一份首选状态，轻量及 macOS 后端即使没有原生偏好存储也不会静默丢失配置。
    preferred_driver: Arc<Mutex<Option<String>>>,
    state: Arc<Mutex<VirtualDisplayRuntimeState>>,
    mount_lock: Arc<Mutex<()>>,
    pending_device_rebindings: Arc<Mutex<Vec<(String, String)>>>,
    state_path: Option<PathBuf>,
    uses_os_backend: bool,
}

impl Default for SystemVirtualDisplayPort {
    /// 构造默认生产虚拟显示器管理器。
    fn default() -> Self {
        Self::new()
    }
}

impl SystemVirtualDisplayPort {
    /// 同一驱动的挂载串行执行，避免等待设备到达期间阻塞状态查询。
    pub fn new() -> Self {
        Self {
            backend: Self::default_platform_backend(),
            preferred_driver: Arc::new(Mutex::new(None)),
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            mount_lock: Arc::default(),
            pending_device_rebindings: Arc::default(),
            state_path: None,
            uses_os_backend: true,
        }
    }

    /// 落盘仅改变恢复路径，沿用生产后端及同一套挂载互斥约束。
    pub fn with_state_file(state_path: PathBuf) -> Self {
        Self {
            state_path: Some(state_path),
            ..Self::new()
        }
    }

    /// 按编译目标平台选择默认虚拟屏驱动后端（macOS 选 `MacVirtualDisplayBackend`，其余选 `WindowsDisplayBackend`）。
    fn default_platform_backend() -> Arc<dyn VirtualDisplayDriverBackend> {
        #[cfg(target_os = "macos")]
        return Arc::new(crate::platform::mac_virtual_display::MacVirtualDisplayBackend::new());
        #[cfg(not(target_os = "macos"))]
        Arc::new(crate::platform::virtual_display::WindowsDisplayBackend::new())
    }

    /// 注入后端仍需共享挂载锁，保证克隆端口不会同时认领一个槽位。
    pub fn with_backend(backend: Arc<dyn VirtualDisplayDriverBackend>) -> Self {
        // 保留注入后端已有的首选值；若旧实现保存了未经归一化的字面值，同步写回，避免端口与后端读出不同状态。
        let existing = backend.preferred_driver();
        let preferred_driver = normalize_preferred_driver(existing.clone());
        if existing != preferred_driver {
            backend.set_preferred_driver(preferred_driver.clone());
        }
        Self {
            backend,
            preferred_driver: Arc::new(Mutex::new(preferred_driver)),
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            mount_lock: Arc::default(),
            pending_device_rebindings: Arc::default(),
            state_path: None,
            uses_os_backend: false,
        }
    }

    /// 保留注入后端的挂载约束，仅额外打开持久化恢复。
    pub fn with_backend_and_state_file(
        backend: Arc<dyn VirtualDisplayDriverBackend>,
        state_path: PathBuf,
    ) -> Self {
        Self {
            state_path: Some(state_path),
            ..Self::with_backend(backend)
        }
    }

    /// 获取底层驱动后端引用供内部模块协同编排。
    pub(crate) fn backend(&self) -> &dyn VirtualDisplayDriverBackend {
        self.backend.as_ref()
    }
    /// 设置用户首选虚拟显示器驱动标识（`None` 或 `"auto"` 表示自动选择）。
    ///
    /// 端口与原生后端同步更新：前者保证跨平台读回一致，后者保留 Windows 实际选驱所需的控制器状态。
    pub fn set_preferred_driver(&self, preferred: Option<String>) {
        let normalized = normalize_preferred_driver(preferred);
        let mut stored = self
            .preferred_driver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 同一把锁覆盖后端与端口更新，避免并发设置让实际选驱状态和读回状态交错成不同值。
        self.backend.set_preferred_driver(normalized.clone());
        *stored = normalized;
    }
    /// 读取当前首选虚拟显示驱动；`None` 表示自动选择。
    pub fn preferred_driver(&self) -> Option<String> {
        self.preferred_driver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
    /// 执行只读显示适配器探测。
    pub fn probe(&self) -> Result<VirtualDisplayProbeReport, AppError> {
        Ok(probe_from_adapters(&self.backend.enumerate_adapters()?))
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
    /// 查询指定虚拟屏槽位当前的所有权分类。
    pub fn slot_owner(&self, slot: u8) -> Result<Option<VirtualDisplayOwnerKind>, AppError> {
        Ok(self.lock_state()?.slot_owners.get(&slot).copied())
    }
    /// 查询当前无头自动主虚拟屏的并发活跃认证会话引用计数。
    pub fn headless_session_ref_count(&self) -> Result<usize, AppError> {
        Ok(self.lock_state()?.headless_session_refs)
    }
    /// 查询当前防窥真熄屏接管（`PrivacyTakeover`）的活跃引用计数。
    pub fn privacy_takeover_ref_count(&self) -> Result<usize, AppError> {
        Ok(self.lock_state()?.privacy_takeover_refs)
    }

    /// 按槽位动态挂载虚拟屏（`HeadlessPrimary` 标记为无头所有权，其余默认 `UserManual`）。
    pub fn attach_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let owner = if mode == VirtualDisplayMountMode::HeadlessPrimary {
            VirtualDisplayOwnerKind::HeadlessPrimary
        } else {
            VirtualDisplayOwnerKind::UserManual
        };
        self.attach_slot_with_owner(slot, spec, mode, owner)
    }

    /// 挂载与防窥均先取操作锁再短暂访问状态簿，禁止持有状态锁等待操作锁或调用后端。
    pub(crate) fn lock_mount(&self) -> Result<MutexGuard<'_, ()>, InfraError> {
        self.mount_lock
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "虚拟显示器挂载锁已中毒".to_owned(),
            })
    }

    /// 显式槽位与自动分配共同使用加锁后的校验入口，避免防窥选槽后递归加锁。
    pub fn attach_slot_with_owner(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        owner: VirtualDisplayOwnerKind,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let mount = self.lock_mount()?;
        self.attach_slot_with_owner_locked(&mount, slot, spec, mode, owner)
    }

    /// 在挂载锁内从同一份合并状态计算配额和设备排除名单，防止选槽时已避开的旧屏在驱动枚举时被重用。
    pub(crate) fn attach_slot_with_owner_locked(
        &self,
        _mount: &MutexGuard<'_, ()>,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        owner: VirtualDisplayOwnerKind,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        self.merge_persisted()?;
        let live_snapshot = self.backend.capture_topology_snapshot()?;
        let (virt_count, claimed, need_base, records) = {
            let g = self.lock_state()?;
            if g.is_slot_occupied(slot) {
                return Err(AppError::Conflict(format!(
                    "虚拟屏槽位 {slot} 已被占用，请选择其他槽位"
                )));
            }
            (
                g.active_slot_count(&live_snapshot),
                g.claimed_devices(None),
                g.baseline_snapshot.is_none(),
                g.active_idd_slots.clone(),
            )
        };
        let live_ccd = need_base
            .then(|| self.backend.capture_ccd_topology_snapshot())
            .transpose()?
            .flatten();
        let qmode = if owner == VirtualDisplayOwnerKind::PrivacyTakeover {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            mode
        };
        validate_virtual_slot_quota(
            slot,
            virt_count,
            live_snapshot.active_physical_count(),
            qmode,
        )
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;

        self.backend.observe_idd_slots(&records, &live_snapshot)?;
        let (mut handle, maybe_idd) = self
            .backend
            .create_virtual_display_in_slot(slot, spec, mode, &claimed)?;
        let rebindings = self.backend.take_device_rebindings()?;
        queue_device_rebindings(&self.pending_device_rebindings, &rebindings);
        handle.slot = slot;
        handle.mode = if qmode == VirtualDisplayMountMode::SuperScreenExclusive {
            VirtualDisplayMode::SuperScreenExclusive
        } else {
            VirtualDisplayMode::Extend
        };
        {
            let mut g = self.lock_state()?;
            apply_handle_device_rebindings(&mut g, &rebindings);
            if need_base && g.baseline_snapshot.is_none() {
                (g.baseline_snapshot, g.baseline_ccd_snapshot) = (Some(live_snapshot), live_ccd);
            }
            g.slot_owners.insert(slot, owner);
            if !g.active_handles.contains(&handle) {
                g.active_handles.push(handle.clone());
            }
            // 归属以句柄为准：预挂载等无驱动记录的屏同样是本进程绑定，不能因磁盘缺失被误判为恢复项。
            if !g.in_process_slots.contains(&slot) {
                g.in_process_slots.push(slot);
            }
            if let Some(idd) = maybe_idd
                && !g.active_idd_slots.iter().any(|s| s.slot == idd.slot)
            {
                g.active_idd_slots.push(idd);
            }
        }
        self.sync_persisted()?;
        Ok(handle)
    }

    /// 按槽位号单独拔除指定虚拟屏而不影响其余活跃虚拟屏。
    pub fn detach_slot(&self, slot: u8) -> Result<(), AppError> {
        use nndesk_session_core::ports::media::VirtualDisplayPort;

        self.merge_persisted()?;
        let target = self
            .lock_state()?
            .active_handles
            .iter()
            .find(|h| VirtualDisplayRuntimeState::effective_slot(h) == slot)
            .cloned()
            .ok_or_else(|| AppError::NotFound(format!("未找到槽位 slot={slot}")))?;
        self.restore_physical_topology(&target)
    }

    /// 获取虚拟显示器运行时状态互斥锁守卫。
    pub(crate) fn lock_state(
        &self,
    ) -> Result<MutexGuard<'_, VirtualDisplayRuntimeState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "虚拟显示器状态锁已中毒".to_owned(),
        })
    }

    /// 合并跨进程持久化状态文件中的遗留句柄与基线快照。
    /// 合并前先按磁盘权威记录收敛内存态：另一个实例已清理的恢复项不能继续当作自有设备参与归零，
    /// 本进程绑定的槽位与尚未落盘的自有记录不受影响。
    pub(crate) fn merge_persisted(&self) -> Result<(), InfraError> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        let disk = load_persisted_state(path)?;
        let mut state = self.lock_state()?;
        match disk {
            Some(disk) if disk.active_handles.is_empty() && disk.active_idd_slots.is_empty() => {
                state.drop_recovered_entries();
                drop(state);
                let _ = remove_persisted_state(path);
            }
            Some(disk) => {
                state.drop_recovered_entries();
                state.merge_disk(disk);
            }
            None => {
                state.drop_recovered_entries();
            }
        }
        Ok(())
    }

    /// 将当前内存态活跃句柄与基线快照同步原子落盘。
    pub(crate) fn sync_persisted(&self) -> Result<(), InfraError> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        save_persisted_state(path, &*self.lock_state()?)
    }
}
