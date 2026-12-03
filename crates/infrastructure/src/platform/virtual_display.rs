//! 虚拟显示器（超级屏）拓扑安全管理器：驱动识别、物理拓扑快照保存、按需激活/分辨率匹配与跨进程幂等回滚。
//!
//! 设计原则：
//! - 首次激活虚拟显示器前强制采集并保存物理显示器拓扑快照（主屏、坐标、分辨率与刷新率）；
//! - 识别常见虚拟显示器驱动（GameViewer / Parsec / IddSample / MttVDD / SudoMaker / Oray / NNDesk）；
//! - 未安装受支持驱动或无法激活时返回清晰可操作引导报错，绝不返回假成功；
//! - 配置 `state_path` 时原子持久化活跃句柄与基线快照，保证子 Worker 崩溃跳过 `Drop` 后，
//!   父 Session 0 监管器或重启实例调用 `restore_all()` 仍可精确卸载虚拟屏并恢复物理主屏。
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
use serde::{Deserialize, Serialize};

pub use crate::platform::virtual_display_state::{
    VIRTUAL_DISPLAY_STATE_FILENAME, VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION, classify_virtual_driver,
    compute_primary_switch_shifts, device_name_from_token, format_disp_change_error,
    probe_from_adapters, rank_usable_virtual_adapters, select_best_display_mode,
    virtual_display_state_path,
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display_state::{
            load_persisted_state, remove_persisted_state, save_persisted_state,
        },
        virtual_display_win::{
            activate_windows_virtual_adapter, capture_host_topology_snapshot,
            detach_windows_virtual_adapter, enumerate_host_display_adapters,
            is_windows_virtual_adapter_usable, restore_host_topology_snapshot,
        },
    },
};

const MIN_VIRTUAL_WIDTH: u32 = 640;
const MAX_VIRTUAL_WIDTH: u32 = 7680;
const MIN_VIRTUAL_HEIGHT: u32 = 480;
const MAX_VIRTUAL_HEIGHT: u32 = 4320;
const MIN_VIRTUAL_REFRESH_HZ: u16 = 30;
const MAX_VIRTUAL_REFRESH_HZ: u16 = 240;

/// 识别到的常见虚拟显示器驱动家族分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayDriverKind {
    /// NNDesk 内置或适配的 IddCx 虚拟显示器驱动。
    NndeskIdd,
    /// 网易 UU 远程 / GameViewer 虚拟显示器驱动。
    GameViewerVdd,
    /// 开源 Virtual Display Driver / IddSampleDriver / MikeTheTech MttVDD / SudoMaker 系列。
    IddSampleOrMttVdd,
    /// Parsec Virtual Display Adapter。
    ParsecVdd,
    /// 贝锐向日葵 Oray / ToDesk 虚拟显示器驱动。
    OrayVdd,
    /// Spacedesk / Amyuni 等第三方通用虚拟显示器驱动。
    ThirdPartyVirtualDisplay,
}

impl VirtualDisplayDriverKind {
    /// 返回面向用户提示的驱动名称。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::NndeskIdd => "NNDesk Virtual Display (IddCx)",
            Self::GameViewerVdd => "GameViewer / UU Remote Virtual Display",
            Self::IddSampleOrMttVdd => "Virtual Display Driver (IddCx/MttVDD/SudoMaker)",
            Self::ParsecVdd => "Parsec Virtual Display Adapter",
            Self::OrayVdd => "Oray / ToDesk Virtual Display",
            Self::ThirdPartyVirtualDisplay => "第三方虚拟显示器驱动",
        }
    }

    /// 返回驱动选择优先级（数值越小优先级越高），优先选用标准 IddCx / Parsec 驱动而非通用空壳虚拟适配器。
    pub fn priority_rank(self) -> u8 {
        match self {
            Self::NndeskIdd => 0,
            Self::IddSampleOrMttVdd => 1,
            Self::ParsecVdd => 2,
            Self::GameViewerVdd => 3,
            Self::OrayVdd => 4,
            Self::ThirdPartyVirtualDisplay => 5,
        }
    }
}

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
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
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
    /// 计算现有活跃显示器的最右边界 X 坐标，用于在非主屏扩展模式下将新虚拟屏无重叠地摆放在右侧。
    pub fn right_most_active_edge(&self) -> i32 {
        self.entries
            .iter()
            .filter(|entry| entry.active && entry.width > 0)
            .map(|entry| entry.position_x.saturating_add(entry.width as i32))
            .max()
            .unwrap_or(1920)
    }

    /// 返回快照中活跃的物理主屏设备名（若存在）。
    pub fn primary_physical_device(&self) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.active && entry.primary && entry.detected_virtual_driver.is_none())
            .map(|entry| entry.device_name.as_str())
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

/// 超级屏驱动控制与拓扑快照后端抽象，便于生产接入 Windows GDI/IddCx、测试注入零副作用模拟后端。
pub trait VirtualDisplayDriverBackend: Send + Sync {
    /// 枚举当前主机显示适配器列表。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError>;

    /// 采集当前主机显示拓扑基线快照（默认从枚举结果降级构造空几何快照）。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let adapters = self.enumerate_adapters()?;
        Ok(DisplayTopologySnapshot {
            entries: adapters
                .into_iter()
                .map(|adapter| DisplayTopologyEntry {
                    device_name: adapter.device_name,
                    device_string: adapter.device_string,
                    device_id: adapter.device_id,
                    active: adapter.active,
                    primary: adapter.primary,
                    position_x: 0,
                    position_y: 0,
                    width: 0,
                    height: 0,
                    refresh_hz: 0,
                    bits_per_pel: 0,
                    detected_virtual_driver: adapter.detected_virtual_driver,
                })
                .collect(),
        })
    }

    /// 恢复此前保存的物理显示拓扑快照，默认实现按无额外拓扑状态幂等成功。
    fn restore_topology_snapshot(
        &self,
        _snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        Ok(())
    }

    /// 调用真实虚拟显示驱动创建或激活指定规格的虚拟显示器。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError>;

    /// 通过驱动卸载或分离指定虚拟显示器。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError>;
}

/// 基于 Windows GDI 显示配置 API 的生产级虚拟显示器后端。
#[derive(Clone, Debug, Default)]
pub struct WindowsDisplayBackend;

impl VirtualDisplayDriverBackend for WindowsDisplayBackend {
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        enumerate_host_display_adapters()
    }

    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        capture_host_topology_snapshot()
    }

    fn restore_topology_snapshot(
        &self,
        snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        restore_host_topology_snapshot(snapshot)
    }

    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let adapters = self.enumerate_adapters()?;
        let usable = rank_usable_virtual_adapters(&adapters, is_windows_virtual_adapter_usable);
        if usable.is_empty() {
            let skipped_unplugged: Vec<String> = adapters
                .iter()
                .filter(|item| item.detected_virtual_driver.is_some() && !item.mirroring_driver)
                .map(|item| format!("{}({})", item.device_name, item.device_string))
                .collect();
            let skipped_hint = if skipped_unplugged.is_empty() {
                String::new()
            } else {
                format!(
                    "；已跳过 {} 个未插屏或零可用模式的虚拟适配器（{}）",
                    skipped_unplugged.len(),
                    skipped_unplugged.join("、")
                )
            };
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "未找到已启用/已插屏的可用虚拟显示器驱动（请求 {}x{}@{}Hz，共扫描 {} 个显示适配器{}）；请安装并启用受支持的虚拟显示器驱动（如 Virtual Display Driver / Parsec VDD / GameViewer VDD）后重试",
                    spec.width,
                    spec.height,
                    spec.refresh_hz,
                    adapters.len(),
                    skipped_hint
                ),
            });
        }

        let snapshot = self.capture_topology_snapshot()?;
        let mut attempt_errors = Vec::new();
        for (idx, adapter) in usable {
            match activate_windows_virtual_adapter(
                &adapter,
                &snapshot,
                spec.width,
                spec.height,
                spec.refresh_hz,
                spec.make_primary,
            ) {
                Ok(()) => {
                    let display_id = u16::try_from(idx.saturating_add(1)).unwrap_or(1);
                    return Ok(VirtualDisplayHandle {
                        display_id,
                        token: adapter.device_name,
                    });
                }
                Err(err) => {
                    attempt_errors.push(format!(
                        "{}（{}）：{err}",
                        adapter.device_name, adapter.device_string
                    ));
                }
            }
        }

        Err(InfraError::VirtualDisplay {
            reason: format!(
                "所有候选虚拟显示器激活均失败（请求 {}x{}@{}Hz）：{}",
                spec.width,
                spec.height,
                spec.refresh_hz,
                attempt_errors.join("；")
            ),
        })
    }

    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        let Some(device_name) = device_name_from_token(&handle.token) else {
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "虚拟显示器句柄（display_id={}）缺少设备名令牌，无法安全分离",
                    handle.display_id
                ),
            });
        };
        detach_windows_virtual_adapter(device_name)
    }
}

/// 兼容旧名称的宿主显示探测只读后端别名，保留导出避免破坏已有引用。
pub type OsProbeOnlyDisplayBackend = WindowsDisplayBackend;

/// 内部状态：同时守护活跃虚拟屏句柄表与首次激活前保存的物理拓扑基线快照。
#[derive(Default)]
struct VirtualDisplayState {
    active_handles: Vec<VirtualDisplayHandle>,
    baseline_snapshot: Option<DisplayTopologySnapshot>,
}

/// 实现 `VirtualDisplayPort` 的超级屏拓扑安全管理器，支持可选跨进程持久化恢复文件。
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
    /// 构造默认宿主虚拟显示器与物理拓扑管理器（仅进程内状态）。
    pub fn new() -> Self {
        Self::with_backend(Arc::new(WindowsDisplayBackend))
    }

    /// 构造启用跨进程恢复状态落盘的宿主虚拟显示器管理器（供 `--run-service` 与 `--worker` 共享）。
    pub fn with_state_file(state_path: PathBuf) -> Self {
        Self::with_backend_and_state_file(Arc::new(WindowsDisplayBackend), state_path)
    }

    /// 注入自定义驱动后端（用于 M4/M5 驱动接入或零副作用自动化集成测试）。
    pub fn with_backend(backend: Arc<dyn VirtualDisplayDriverBackend>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(VirtualDisplayState::default())),
            state_path: None,
        }
    }

    /// 注入自定义驱动后端并启用跨进程持久化状态文件（用于跨进程崩溃恢复集成测试）。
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

    /// 执行一次只读主机显示适配器与虚拟显示器驱动探测，返回结构化诊断报告。
    pub fn probe(&self) -> Result<VirtualDisplayProbeReport, AppError> {
        let adapters = self.backend.enumerate_adapters()?;
        Ok(probe_from_adapters(&adapters))
    }

    /// 执行一次只读物理拓扑快照采集，绝不修改宿主机任何显示配置。
    pub fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, AppError> {
        Ok(self.backend.capture_topology_snapshot()?)
    }

    /// 返回当前由本实例托管的活跃虚拟显示器句柄快照。
    pub fn active_handles(&self) -> Result<Vec<VirtualDisplayHandle>, AppError> {
        let guard = self.lock_state()?;
        Ok(guard.active_handles.clone())
    }

    /// 返回当前已保存的物理拓扑基线快照（若尚未激活虚拟屏则为 `None`）。
    pub fn saved_baseline_snapshot(&self) -> Result<Option<DisplayTopologySnapshot>, AppError> {
        let guard = self.lock_state()?;
        Ok(guard.baseline_snapshot.clone())
    }

    /// 获取内部状态锁。
    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, VirtualDisplayState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "虚拟显示器拓扑状态锁已中毒".to_owned(),
        })
    }

    /// 将磁盘上可能存在的跨进程恢复状态并入当前内存态，确保不丢失此前保存的物理基线与活跃句柄。
    fn merge_persisted_state_into_memory(&self) -> Result<(), InfraError> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        let Some(disk_state) = load_persisted_state(path)? else {
            return Ok(());
        };
        let mut guard = self.lock_state()?;
        if guard.baseline_snapshot.is_none() {
            guard.baseline_snapshot = disk_state.baseline_snapshot;
        }
        for handle in disk_state.active_handles {
            if !guard.active_handles.iter().any(|item| item == &handle) {
                guard.active_handles.push(handle);
            }
        }
        Ok(())
    }

    /// 将最新内存状态原子同步到跨进程状态文件（若状态全空则自动清理状态文件）。
    fn sync_persisted_state(&self) -> Result<(), InfraError> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        let (handles, baseline) = {
            let guard = self.lock_state()?;
            (
                guard.active_handles.clone(),
                guard.baseline_snapshot.clone(),
            )
        };
        save_persisted_state(path, &handles, baseline.as_ref())
    }
}

impl VirtualDisplayPort for SystemVirtualDisplayPort {
    /// 校验规格、首次激活前保存物理拓扑快照并原子落盘，委托底层驱动激活虚拟显示器。
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;

        // 若磁盘已有上一轮未清理的原始物理基线，先合并保留，避免用已切换后的脏拓扑覆盖原始物理基线。
        self.merge_persisted_state_into_memory()?;

        let need_baseline = {
            let guard = self.lock_state()?;
            guard.baseline_snapshot.is_none()
        };
        let fresh_baseline = if need_baseline {
            Some(self.backend.capture_topology_snapshot()?)
        } else {
            None
        };

        let handle = self.backend.create_virtual_display(spec)?;

        {
            let mut guard = self.lock_state()?;
            if guard.baseline_snapshot.is_none() {
                guard.baseline_snapshot = fresh_baseline;
            }
            if !guard.active_handles.iter().any(|item| item == &handle) {
                guard.active_handles.push(handle.clone());
            }
        }
        self.sync_persisted_state()?;
        Ok(handle)
    }

    /// 精确还原指定虚拟显示器句柄；当最后一个虚拟屏移除时自动按基线快照恢复原物理主屏拓扑并清理落盘文件。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.merge_persisted_state_into_memory()?;

        let tracked = {
            let guard = self.lock_state()?;
            guard.active_handles.iter().any(|item| item == handle)
        };
        if !tracked {
            return Err(AppError::NotFound(format!(
                "未找到受托管的虚拟显示器句柄（display_id={}）",
                handle.display_id
            )));
        }

        self.backend.destroy_virtual_display(handle)?;

        let maybe_baseline = {
            let mut guard = self.lock_state()?;
            guard.active_handles.retain(|item| item != handle);
            if guard.active_handles.is_empty() {
                guard.baseline_snapshot.clone()
            } else {
                None
            }
        };

        if let Some(baseline) = maybe_baseline {
            self.backend.restore_topology_snapshot(&baseline)?;
            let mut guard = self.lock_state()?;
            if guard.active_handles.is_empty() {
                guard.baseline_snapshot = None;
            }
        }
        self.sync_persisted_state()?;
        Ok(())
    }

    /// 紧急全量还原所有由 NNDesk 创建的虚拟显示器并恢复物理基线快照；优先合并磁盘状态以支持跨进程看门狗。
    fn restore_all(&self) -> Result<(), AppError> {
        let mut failures = Vec::new();
        if let Err(err) = self.merge_persisted_state_into_memory() {
            failures.push(format!("load_persisted_state: {err}"));
        }

        let (handles, baseline) = {
            let guard = self.lock_state()?;
            (
                guard.active_handles.clone(),
                guard.baseline_snapshot.clone(),
            )
        };
        if handles.is_empty() && baseline.is_none() {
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

        let mut restored = Vec::new();
        for handle in handles {
            match self.backend.destroy_virtual_display(&handle) {
                Ok(()) => restored.push(handle),
                Err(err) => failures.push(format!("display_id={}: {err}", handle.display_id)),
            }
        }

        // 即使个别虚拟屏句柄卸载报错，仍强制尝试按基线快照恢复物理主屏，杜绝物理屏黑屏。
        let mut baseline_restored = false;
        if let Some(ref snapshot) = baseline {
            match self.backend.restore_topology_snapshot(snapshot) {
                Ok(()) => baseline_restored = true,
                Err(err) => failures.push(format!("topology_restore: {err}")),
            }
        }

        {
            let mut guard = self.lock_state()?;
            guard.active_handles.retain(|item| !restored.contains(item));
            if guard.active_handles.is_empty() && (baseline.is_none() || baseline_restored) {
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

/// 校验客户端请求的虚拟显示器分辨率与刷新率位于合理安全范围内。
fn validate_virtual_display_spec(spec: VirtualDisplaySpec) -> Result<(), InfraError> {
    if !(MIN_VIRTUAL_WIDTH..=MAX_VIRTUAL_WIDTH).contains(&spec.width)
        || !(MIN_VIRTUAL_HEIGHT..=MAX_VIRTUAL_HEIGHT).contains(&spec.height)
    {
        return Err(InfraError::invalid_input(
            "virtual_display.resolution",
            format!(
                "虚拟显示器分辨率 {}x{} 超出支持范围（{MIN_VIRTUAL_WIDTH}x{MIN_VIRTUAL_HEIGHT}..={MAX_VIRTUAL_WIDTH}x{MAX_VIRTUAL_HEIGHT}）",
                spec.width, spec.height
            ),
        ));
    }
    if !(MIN_VIRTUAL_REFRESH_HZ..=MAX_VIRTUAL_REFRESH_HZ).contains(&spec.refresh_hz) {
        return Err(InfraError::invalid_input(
            "virtual_display.refresh_hz",
            format!(
                "虚拟显示器刷新率 {}Hz 超出支持范围（{MIN_VIRTUAL_REFRESH_HZ}..={MAX_VIRTUAL_REFRESH_HZ}）",
                spec.refresh_hz
            ),
        ));
    }
    Ok(())
}
