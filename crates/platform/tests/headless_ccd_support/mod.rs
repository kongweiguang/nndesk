//! Wave 5 无头虚拟屏、CCD 三级保底恢复与所有权隔离集成测试桩模块。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_platform::{
    CcdActiveTopologySnapshot, CcdConfigApplier, CcdLuid, CcdPathValidationEntry, CcdRouteRecord,
    CcdRouteTriple, DisplayAdapterInfo, DisplayTopologyEntry, DisplayTopologySnapshot, InfraError,
    VirtualDisplayDriverBackend,
};
use nndesk_proto::VirtualDisplayDriverKind;
use nndesk_session_core::ports::media::{VirtualDisplayHandle, VirtualDisplaySpec};

/// 支持按层级注入确定性失败的模拟 CCD 配置提交器。
pub struct TieredApplier {
    pub fails: (bool, bool, bool),
    pub calls: Vec<(&'static str, Vec<String>)>,
}

impl TieredApplier {
    /// 构造指定第 ①/②/③ 级是否注入失败的模拟提交器。
    pub fn new(f1: bool, f2: bool, f3: bool) -> Self {
        Self {
            fails: (f1, f2, f3),
            calls: Vec::new(),
        }
    }

    /// 记录当前恢复层调用并按预设标志返回成功或模拟错误。
    fn rec(&mut self, tag: &'static str, fail: bool, p: &[String]) -> Result<(), InfraError> {
        self.calls.push((tag, p.to_vec()));
        (!fail)
            .then_some(())
            .ok_or_else(|| InfraError::VirtualDisplay { reason: tag.into() })
    }
}

impl CcdConfigApplier for TieredApplier {
    /// 模拟第 ① 级精确还原原始活跃 CCD `(paths, modes)` 缓冲。
    fn apply_exact_saved_buffers(
        &mut self,
        _: &CcdActiveTopologySnapshot,
        p: &[String],
    ) -> Result<(), InfraError> {
        self.rec("tier1", self.fails.0, p)
    }

    /// 模拟第 ② 级 `SDC_USE_DATABASE_CURRENT` 回退。
    fn apply_database_current(&mut self) -> Result<(), InfraError> {
        self.rec("tier2", self.fails.1, &[])
    }

    /// 模拟第 ③ 级 `SDC_TOPOLOGY_EXTEND` 兜底点亮。
    fn apply_topology_extend(&mut self) -> Result<(), InfraError> {
        self.rec("tier3", self.fails.2, &[])
    }
}

/// 构造单适配器 CCD 硬件路由三元组。
pub fn mk_triple(low: u32, src: u32, dst: u32) -> CcdRouteTriple {
    let adapter_id = CcdLuid {
        low_part: low,
        high_part: 0,
    };
    CcdRouteTriple {
        adapter_id,
        source_id: src,
        target_id: dst,
    }
}

/// 构造单条活跃 CCD 路径校验摘要条目。
pub fn mk_path(low: u32, src: u32, dst: u32, sm: u32, tm: u32) -> CcdPathValidationEntry {
    CcdPathValidationEntry {
        triple: mk_triple(low, src, dst),
        active: true,
        source_mode_idx: sm,
        target_mode_idx: tm,
    }
}

/// 构造会前活跃 CCD 硬件路由快照记录。
pub fn mk_route(
    low: u32,
    src: u32,
    dst: u32,
    name: &str,
    virt: bool,
    x: i32,
    w: u32,
) -> CcdRouteRecord {
    CcdRouteRecord {
        triple: mk_triple(low, src, dst),
        gdi_device_name: name.to_owned(),
        is_virtual: virt,
        position_x: x,
        width: w,
        height: 1080,
        ..CcdRouteRecord::default()
    }
}

/// 构造单条 GDI 显示器拓扑快照记录。
pub fn mk_topo(
    name: &str,
    active: bool,
    primary: bool,
    x: i32,
    w: u32,
    vk: Option<VirtualDisplayDriverKind>,
) -> DisplayTopologyEntry {
    let (ds, id) = if vk.is_some() {
        ("MttVDD", "ROOT\\MTTVDD")
    } else {
        ("RTX", "PCI\\1")
    };
    DisplayTopologyEntry {
        device_name: name.to_owned(),
        device_string: ds.to_owned(),
        device_id: id.to_owned(),
        active,
        primary,
        position_x: x,
        width: w,
        height: 1080,
        refresh_hz: 144,
        bits_per_pel: 32,
        detected_virtual_driver: vk,
        ..DisplayTopologyEntry::default()
    }
}

/// 记录物理屏开关状态与调用序列的虚拟显示器所有权测试后端。
pub struct OwnershipBackend {
    pub phys_on: Mutex<bool>,
    pub events: Mutex<Vec<String>>,
}

impl OwnershipBackend {
    /// 构造指定初始物理屏在线状态的模拟驱动后端。
    pub fn new(on: bool) -> Self {
        Self {
            phys_on: Mutex::new(on),
            events: Mutex::new(Vec::new()),
        }
    }

    /// 追加一条驱动操作审计日志。
    fn log(&self, msg: String) {
        self.events.lock().unwrap().push(msg);
    }
}

impl VirtualDisplayDriverBackend for OwnershipBackend {
    /// 返回空适配器列表供拓扑快照主控分支使用。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        Ok(Vec::new())
    }

    /// 按内部 `phys_on` 状态返回含物理主屏或无头空拓扑快照。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let entries = if *self.phys_on.lock().unwrap() {
            vec![mk_topo(r"\\.\DISPLAY1", true, true, 0, 2560, None)]
        } else {
            Vec::new()
        };
        Ok(DisplayTopologySnapshot { entries })
    }

    /// 模拟防窥真熄屏关断物理屏并记录保留的用户扩展虚拟屏列表。
    fn blank_physical_displays_for_privacy(
        &self,
        p: &str,
        _: u32,
        keep: &[String],
    ) -> Result<(), InfraError> {
        *self.phys_on.lock().unwrap() = false;
        self.log(format!("blank:{p}:keep={}", keep.join(",")));
        Ok(())
    }

    /// 模拟恢复物理屏点亮并保留指定虚拟屏列表。
    fn restore_topology_preserving_virtuals(
        &self,
        _: &DisplayTopologySnapshot,
        _: Option<&CcdActiveTopologySnapshot>,
        keep: &[String],
    ) -> Result<(), InfraError> {
        *self.phys_on.lock().unwrap() = true;
        self.log(format!("restore:keep={}", keep.join(",")));
        Ok(())
    }

    /// 模拟在目标槽位创建虚拟屏句柄。
    fn create_virtual_display(
        &self,
        s: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let tok = format!(r"slot={};device=\\.\DISPLAY{}", s.slot, s.slot + 10);
        self.log(format!("create:{}", s.slot));
        Ok(VirtualDisplayHandle::with_slot_mode(
            u16::from(s.slot) + 10,
            s.slot,
            s.mode,
            tok,
        ))
    }

    /// 模拟卸载指定槽位虚拟屏。
    fn destroy_virtual_display(&self, h: &VirtualDisplayHandle) -> Result<(), InfraError> {
        self.log(format!("destroy:{}", h.slot));
        Ok(())
    }
}
