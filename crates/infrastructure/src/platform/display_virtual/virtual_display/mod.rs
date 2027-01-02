//! 虚拟显示器核心领域适配模型、`VirtualDisplayDriverBackend` 抽象与 `WindowsDisplayBackend` 生产实现。
//!
//! @author kongweiguang

mod destroy;
mod windows_backend;

pub use destroy::{
    execute_windows_virtual_display_destroy, should_try_preattached_preferred_first,
};
use nndesk_application::ports::media::{VirtualDisplayHandle, VirtualDisplaySpec};
use nndesk_domain::VirtualDisplayMode;
pub use nndesk_domain::{VirtualDisplayDriverKind, classify_virtual_driver};
use serde::{Deserialize, Serialize};
pub use windows_backend::WindowsDisplayBackend;

pub use crate::platform::{
    virtual_display_ccd_attach::*,
    virtual_display_ccd_restore::*,
    virtual_display_manager::{HEADLESS_RECLAIM_GRACE, SystemVirtualDisplayPort},
    virtual_display_state::*,
    virtual_display_win::{
        OnlineIddInterfaces, evaluate_virtual_display_capability, probe_online_idd_interfaces,
    },
};
use crate::{error::InfraError, platform::win_idd_driver::*};

/// 操作系统枚举出的单个显示适配器元数据。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayAdapterInfo {
    pub device_name: String,
    pub device_string: String,
    pub device_id: String,
    pub active: bool,
    pub primary: bool,
    pub mirroring_driver: bool,
    pub detected_virtual_driver: Option<VirtualDisplayDriverKind>,
}

/// 单个显示器在拓扑快照中的完整几何与模式记录。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayTopologyEntry {
    pub device_name: String,
    pub device_string: String,
    pub device_id: String,
    pub active: bool,
    pub primary: bool,
    pub position_x: i32,
    pub position_y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub bits_per_pel: u32,
    pub detected_virtual_driver: Option<VirtualDisplayDriverKind>,
}

/// 激活虚拟显示器前采集的完整物理显示拓扑基线快照。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayTopologySnapshot {
    pub entries: Vec<DisplayTopologyEntry>,
}

impl DisplayTopologySnapshot {
    /// 计算现有活跃显示器的最右边界 X 坐标。
    pub fn right_most_active_edge(&self) -> i32 {
        self.entries
            .iter()
            .filter(|entry| entry.active && entry.width > 0)
            .map(|entry| entry.position_x.saturating_add(entry.width as i32))
            .max()
            .unwrap_or(1920)
    }

    /// 计算排除指定设备 `excluded_device` 后其余活跃显示器的最右边缘 `(right_x, top_y)`。
    pub fn right_most_active_edge_excluding(&self, excluded_device: &str) -> (i32, i32) {
        let right_x = |e: &DisplayTopologyEntry| {
            e.position_x
                .saturating_add(i32::try_from(e.width).unwrap_or(i32::MAX))
        };
        self.entries
            .iter()
            .filter(|e| {
                e.active && e.width > 0 && !e.device_name.eq_ignore_ascii_case(excluded_device)
            })
            .max_by(|a, b| {
                right_x(a)
                    .cmp(&right_x(b))
                    .then_with(|| b.position_y.cmp(&a.position_y))
            })
            .map(|e| (right_x(e), e.position_y))
            .unwrap_or((0, 0))
    }

    /// 返回快照中活跃的物理主屏设备名（若存在）。
    pub fn primary_physical_device(&self) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.active && entry.primary && !is_virtual_topology_entry(entry))
            .map(|entry| entry.device_name.as_str())
    }

    /// 统计快照中当前活跃的物理显示器数量。
    pub fn active_physical_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.active && entry.width > 0 && !is_virtual_topology_entry(entry))
            .count()
    }
}

/// 虚拟显示器支持的候选显示模式（分辨率、刷新率与色深）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayModeCandidate {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub bits_per_pel: u32,
}

/// 本机显示适配器与虚拟显示器驱动探测结果摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualDisplayProbeReport {
    pub adapters: Vec<DisplayAdapterInfo>,
    pub virtual_drivers: Vec<VirtualDisplayDriverKind>,
}

impl VirtualDisplayProbeReport {
    /// 判断当前系统是否至少识别到一个虚拟显示器驱动。
    pub fn has_virtual_driver(&self) -> bool {
        !self.virtual_drivers.is_empty()
    }
}

/// 超级屏驱动控制与拓扑快照后端抽象。
pub trait VirtualDisplayDriverBackend: Send + Sync {
    /// 核对全局计数并返回是否可批量清理，逐屏驱动不受全局屏数影响。
    fn observe_idd_slots(
        &self,
        _records: &[PluggedIddSlot],
        _live: &DisplayTopologySnapshot,
    ) -> Result<bool, InfraError> {
        Ok(true)
    }

    /// 枚举当前主机显示适配器列表。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError>;

    /// 采集当前主机显示拓扑基线快照。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let entries = self
            .enumerate_adapters()?
            .into_iter()
            .map(|a| DisplayTopologyEntry {
                device_name: a.device_name,
                device_string: a.device_string,
                device_id: a.device_id,
                active: a.active,
                primary: a.primary,
                detected_virtual_driver: a.detected_virtual_driver,
                ..DisplayTopologyEntry::default()
            })
            .collect();
        Ok(DisplayTopologySnapshot { entries })
    }

    /// 采集会前 `QDC_ONLY_ACTIVE_PATHS` 的原始活跃 CCD 路由与 `(paths, modes)` 缓冲快照（默认返回 `Ok(None)`）。
    fn capture_ccd_topology_snapshot(
        &self,
    ) -> Result<Option<CcdActiveTopologySnapshot>, InfraError> {
        Ok(None)
    }

    /// 恢复此前保存的物理显示拓扑快照。
    fn restore_topology_snapshot(
        &self,
        _snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        Ok(())
    }

    /// 结合原始 CCD 缓冲快照执行三级保底物理屏恢复，并保留 `preserved_virtual_devices` 中的活跃虚拟屏。
    fn restore_topology_preserving_virtuals(
        &self,
        snapshot: &DisplayTopologySnapshot,
        _ccd_snapshot: Option<&CcdActiveTopologySnapshot>,
        _preserved_virtual_devices: &[String],
    ) -> Result<(), InfraError> {
        self.restore_topology_snapshot(snapshot)
    }

    /// 专供 `MonitorPowerOff` 真熄屏：将指定虚拟屏置为 `(0, 0)` 主屏、关断所有物理屏信号并保留用户扩展虚拟屏在线。
    fn blank_physical_displays_for_privacy(
        &self,
        _primary_virtual_device: &str,
        _virtual_width: u32,
        _preserved_virtual_devices: &[String],
    ) -> Result<(), InfraError> {
        Ok(())
    }

    /// 调用虚拟显示驱动创建或激活指定规格的虚拟显示器。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError>;

    /// 按显式槽位与挂载模式握手挂载虚拟屏，默认委托 `create_virtual_display`。
    fn create_virtual_display_in_slot(
        &self,
        _slot: u8,
        spec: VirtualDisplaySpec,
        _mode: VirtualDisplayMountMode,
        _claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let handle = self.create_virtual_display(spec)?;
        Ok((handle, None))
    }

    /// 通过驱动卸载或分离指定虚拟显示器。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError>;

    /// 对已挂载的虚拟显示器原地切换分辨率与刷新率（不卸载驱动、不动物理屏拓扑）。
    /// 返回 `Ok(None)` 表示当前驱动或目标模式不支持原地切换，调用方回退到卸载后重挂。
    fn resize_virtual_display_in_place(
        &self,
        _handle: &VirtualDisplayHandle,
        _width: u32,
        _height: u32,
        _refresh_hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, InfraError> {
        Ok(None)
    }

    /// 冷启动或全量清理时按持久化槽位表通知 IddCx 驱动彻底拔屏。
    fn unplug_persisted_idd_slots(&self, _slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        Ok(())
    }

    /// 当受管虚拟屏在 Windows PnP 重排后改名时，同步更新底层驱动控制器内部槽位台账。
    fn sync_renamed_slot_device(
        &self,
        _slot: u8,
        _old_device: &str,
        _new_device: &str,
    ) -> Result<(), InfraError> {
        Ok(())
    }

    /// 崩溃恢复的受保护屏被单独关闭后同步释放其驱动屏数；无驱动状态的后端无需处理。
    fn release_protected_idd_slot(&self, _record: &PluggedIddSlot) -> Result<(), InfraError> {
        Ok(())
    }

    /// 实时拓扑是否保证包含刚创建或正在借用的虚拟屏。真实平台后端默认由端口的平台后端判定为权威；
    /// 仅注入的轻量/模拟后端需要显式返回 `true` 才会走严格核验，未声明时允许专属屏暂未出现，
    /// 但实时出现的同名物理屏/歧义仍会被拒绝。
    fn topology_reports_virtual_displays(&self) -> bool {
        false
    }

    /// 设置用户首选虚拟显示器驱动标识（`None` 或 `"auto"` 表示自动选择，默认无操作）。
    fn set_preferred_driver(&self, _preferred: Option<String>) {}

    /// 读取当前首选驱动；不支持该能力的轻量后端返回 `None`（自动选择）。
    fn preferred_driver(&self) -> Option<String> {
        None
    }

    /// 探测其它进程是否持有 MttVDD 跨进程占用锁（启动自愈必须先于任何拆屏/XML/PnP 操作检查）。
    fn mtt_reclamation_busy(&self) -> Result<bool, InfraError> {
        Ok(false)
    }

    /// 启动自愈时尝试恢复上次失败/崩溃遗留的 MttVDD 事务恢复日志。
    fn recover_pending_mtt_transaction(&self) -> Result<bool, InfraError> {
        Ok(false)
    }

    /// 仅无任何托管槽位时回收空闲 MttVDD（有物理输出时停用，无头时保留 count=1）。
    fn reset_idle_managed_mtt(&self) -> Result<(), InfraError> {
        Ok(())
    }

    /// 取出最近一次 PnP 重启产生的旧 `\.\DISPLAY#` 到新名称映射，供端口同步句柄/记录；状态锁中毒显式报错。
    fn take_device_rebindings(&self) -> Result<Vec<(String, String)>, InfraError> {
        Ok(Vec::new())
    }
}

/// 判断显示适配器设备 ID 是否严格属于 `Root\MttVDD` 硬件 ID（支持实例后缀，拒绝 `Root\MttVDD2` 等近似名）。
pub fn is_mtt_vdd_adapter_device_id(device_id: &str) -> bool {
    let lower = device_id.trim().to_ascii_lowercase();
    lower == r"root\mttvdd" || lower.starts_with(r"root\mttvdd\")
}

/// 组装携带槽位号、显示模式与设备令牌的 `VirtualDisplayHandle`。
pub(super) fn make_slot_handle(
    id: u16,
    slot: u8,
    mode: VirtualDisplayMode,
    dev: &str,
) -> VirtualDisplayHandle {
    VirtualDisplayHandle::with_slot_mode(id, slot, mode, format!("slot={slot};device={dev}"))
}

/// 首次插屏和冷启动重试共用设备令牌，编号仅供展示，避免因系统重排而拔错槽位。
pub(super) fn idd_slot_handle(entry: &PluggedIddSlot) -> VirtualDisplayHandle {
    let mode = if entry.mode == VirtualDisplayMountMode::SuperScreenExclusive {
        VirtualDisplayMode::SuperScreenExclusive
    } else {
        VirtualDisplayMode::Extend
    };
    make_slot_handle(
        u16::from(entry.slot) + 1,
        entry.slot,
        mode,
        &entry.device_name,
    )
}

/// 兼容旧名称的宿主显示探测后端别名。
pub type OsProbeOnlyDisplayBackend = WindowsDisplayBackend;
