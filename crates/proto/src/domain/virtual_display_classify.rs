//! 虚拟显示器驱动家族分类单一真值、GDI 活跃监视器筛选与 DXGI 双遍输出枚举准入规则。
//!
//! 设计背景与根因约束：
//! - 物理笔记本内屏与外接显示器的 PnP 硬件实例 ID（如 `DISPLAY\BOE0A5F\4&1a2b3idd&0&UID265988`、
//!   `MONITOR\SDD2240\...`、`MONITOR\MTT1400\...`）中经常偶然包含 `idd`、`vdd`、`sdd`、`mtt` 等短子串；
//! - 本模块作为跨 `nndesk-domain` / `nndesk-media` / `nndesk-infrastructure` 的全局唯一真值，
//!   严禁对硬件 `device_id` 做 3 字母宽泛子串匹配，仅精确匹配已知虚拟屏驱动家族签名与明确的虚拟显示器描述词组；
//! - 同时统一封装 GDI `DISPLAY_DEVICE_ACTIVE` 活跃监视器过滤及 DXGI Pass 0（硬件）+ Pass 1（软件标志虚拟屏）
//!   双遍枚举排序去重算法，彻底消除抓屏端与分辨率/DPI 控制端之间的 `display_id` 错位。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// Microsoft Basic Render Driver 的 PCI Vendor ID。
pub const MS_BASIC_RENDER_VENDOR_ID: u32 = 0x1414;

/// Microsoft Basic Render Driver 的 PCI Device ID。
pub const MS_BASIC_RENDER_DEVICE_ID: u32 = 0x008C;

/// Win32 GDI `DISPLAY_DEVICE_ACTIVE` 状态位（`0x0000_0001`），标识监视器条目当前真实在线点亮。
pub const DISPLAY_MONITOR_ACTIVE_FLAG: u32 = 0x0000_0001;

/// 识别到的常见虚拟显示器驱动家族分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayDriverKind {
    NndeskIdd,
    SudoVda,
    GameViewerVdd,
    IddSampleOrMttVdd,
    ParsecVdd,
    OrayVdd,
    ThirdPartyVirtualDisplay,
}

impl VirtualDisplayDriverKind {
    /// 返回面向用户提示的驱动家族可读名称。
    ///
    /// 设计约束：保持与驱动健康诊断及设置页选择器文案稳定一致。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::NndeskIdd => "NNDesk Virtual Display (IddCx)",
            Self::SudoVda => "SudoVDA Virtual Display (SudoMaker)",
            Self::GameViewerVdd => "GameViewer / UU Remote Virtual Display",
            Self::IddSampleOrMttVdd => "Virtual Display Driver (IddCx/MttVDD)",
            Self::ParsecVdd => "Parsec Virtual Display Adapter",
            Self::OrayVdd => "Oray / ToDesk Virtual Display",
            Self::ThirdPartyVirtualDisplay => "第三方虚拟显示器驱动 (Amyuni/Spacedesk)",
        }
    }

    /// 返回跨持久化与 UI 下拉选择器通用的稳定驱动家族标识。
    ///
    /// 设计约束：序列化键名一旦发布不可随意更改，保证历史配置文件前向兼容。
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::NndeskIdd => "nndesk_idd",
            Self::SudoVda => "sudo_vda",
            Self::IddSampleOrMttVdd => "mtt_vdd",
            Self::ParsecVdd => "parsec_vdd",
            Self::GameViewerVdd => "gameviewer_vdd",
            Self::OrayVdd => "oray_vdd",
            Self::ThirdPartyVirtualDisplay => "third_party_vdd",
        }
    }

    /// 判断当前驱动家族是否匹配给定用户偏好选择器（支持稳定 ID、协议 ID 或中英文展示名关键字）。
    ///
    /// 设计取舍：空字符串与 `"auto"` 统一视为自动优选模式，在此处返回 `false` 交由默认优先级排序处理。
    pub fn matches_selector(self, selector: &str) -> bool {
        let lower = selector.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "auto" {
            return false;
        }
        let own_display = self.display_name().to_ascii_lowercase();
        if self.stable_id() == lower || own_display.contains(&lower) || lower.contains(&own_display)
        {
            return true;
        }
        match self {
            Self::NndeskIdd => lower.contains("nndesk"),
            Self::SudoVda => lower.contains("sudo"),
            Self::IddSampleOrMttVdd => {
                lower.contains("mtt")
                    || lower.contains("iddsample")
                    || lower.contains("mikethetech")
            }
            Self::ParsecVdd => lower.contains("parsec"),
            Self::GameViewerVdd => lower.contains("gameviewer") || lower.contains("uu"),
            Self::OrayVdd => {
                lower.contains("oray") || lower.contains("todesk") || lower.contains("sunlogin")
            }
            Self::ThirdPartyVirtualDisplay => {
                lower == "amyuni_usbmmidd_v2"
                    || lower.contains("amyuni")
                    || lower.contains("usbmmidd")
                    || lower.contains("spacedesk")
            }
        }
    }

    /// 返回驱动自动选择优先级（数值越小优先级越高）。
    ///
    /// 设计取舍：将 `SudoVda` 排在 `NndeskIdd` 之后、`IddSampleOrMttVdd` 之前，
    /// 便于主机同时存在多套虚拟屏驱动时优先利用原生动态分辨率协议。
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::NndeskIdd => 0,
            Self::SudoVda => 1,
            Self::IddSampleOrMttVdd => 2,
            Self::ParsecVdd => 3,
            Self::GameViewerVdd => 4,
            Self::OrayVdd => 5,
            Self::ThirdPartyVirtualDisplay => 6,
        }
    }
}

/// 按显示适配器/监视器描述 `device_string` 与硬件 `device_id` 精确识别虚拟显示器驱动家族。
///
/// 设计原因与安全约束：
/// - 严禁对 `device_id` 进行 `"idd"`、`"vdd"`、`"sdd"`、`"mtt"`、`"virtual"` 等短宽泛子串匹配，
///   杜绝含偶然十六进制片段或三字母面板厂商码的物理显示屏（如 `2240x1400` 笔记本内屏）被误报为超级屏；
/// - 通用虚拟屏词组（`"virtual display"` / `"virtual monitor"`）仅在可读描述 `device_string` 中匹配。
pub fn classify_virtual_driver(
    device_string: &str,
    device_id: &str,
) -> Option<VirtualDisplayDriverKind> {
    let desc = device_string.trim().to_ascii_lowercase();
    let hw_id = device_id.trim().to_ascii_lowercase();
    let has_either = |needle: &str| desc.contains(needle) || hw_id.contains(needle);

    if has_either("nndesk") && (has_either("virtual") || has_either("idd")) {
        return Some(VirtualDisplayDriverKind::NndeskIdd);
    }
    if has_either("gameviewer") || has_either("uuremote") || has_either("uu remote") {
        return Some(VirtualDisplayDriverKind::GameViewerVdd);
    }
    if has_either("parsec virtual display")
        || has_either("parsecvda")
        || hw_id.contains("parsec\\vda")
        || desc.contains("parsec vdd")
        || desc.contains("parsec idd")
        || hw_id.contains("parsec_vdd")
    {
        return Some(VirtualDisplayDriverKind::ParsecVdd);
    }
    if has_either("oray") || has_either("sunlogin") || has_either("todesk") {
        return Some(VirtualDisplayDriverKind::OrayVdd);
    }
    if has_either("sudomaker") || has_either("sudovda") {
        return Some(VirtualDisplayDriverKind::SudoVda);
    }
    if has_either("iddsampledriver")
        || has_either("mttvdd")
        || has_either("mikethetech")
        || desc.contains("vdd by mtt")
        || has_either("virtual display driver")
        || has_either("indirect display")
    {
        return Some(VirtualDisplayDriverKind::IddSampleOrMttVdd);
    }
    if has_either("spacedesk")
        || has_either("amyuni")
        || has_either("usbmmidd")
        || desc.contains("virtual display")
        || desc.contains("virtual monitor")
    {
        return Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay);
    }
    None
}

/// 判断 DXGI 适配器是否为纯 `Microsoft Basic Render Driver` 兜底软件光栅化适配器（而非 IddCx 虚拟屏适配器）。
///
/// 设计原因：部分 IddCx 间接显示驱动携带 `DXGI_ADAPTER_FLAG_SOFTWARE`，但其描述具有明确虚拟屏签名；
/// 仅当 PCI ID 严格为 `0x1414:0x008C` 且描述不属于任何已知虚拟屏驱动时才归类为基础软件渲染器。
pub fn is_microsoft_basic_render_adapter(
    vendor_id: u32,
    device_id: u32,
    adapter_desc: &str,
) -> bool {
    vendor_id == MS_BASIC_RENDER_VENDOR_ID
        && device_id == MS_BASIC_RENDER_DEVICE_ID
        && classify_virtual_driver(adapter_desc, "").is_none()
}

/// DXGI 输出准入判定的拓扑上下文标志（合并重复布尔参数，消除长参数列表）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DxgiOutputIncludeContext {
    pub already_claimed_device_name: bool,
    pub has_other_active_outputs: bool,
    pub corroborated_by_valid_gdi: bool,
}

/// 判定单个附着桌面的 DXGI 输出是否应纳入活跃显示器拓扑序列（无 GDI 交叉核验版本）。
///
/// 设计取舍：保留原有 7 参数签名供未提供 GDI 快照的调用方复用；
/// 无 GDI 活跃佐证时，仍严格拒绝非虚拟纯 `Microsoft Basic Render Driver` 与其他活跃输出并存。
pub fn should_include_dxgi_adapter_output(
    vendor_id: u32,
    device_id: u32,
    adapter_flags: u32,
    adapter_desc: &str,
    is_virtual_output: bool,
    already_claimed_device_name: bool,
    has_other_active_outputs: bool,
) -> bool {
    let candidate = WindowsDxgiOutputCandidate {
        device_name: String::new(),
        vendor_id,
        device_id,
        adapter_flags,
        adapter_desc: adapter_desc.to_owned(),
        is_software_adapter: false,
        is_virtual_output,
    };
    should_include_dxgi_adapter_output_with_gdi(
        &candidate,
        DxgiOutputIncludeContext {
            already_claimed_device_name,
            has_other_active_outputs,
            corroborated_by_valid_gdi: false,
        },
    )
}

/// 判定单个附着桌面的 DXGI 输出是否应纳入活跃显示器拓扑序列（支持 GDI 活跃佐证）。
///
/// 设计原因与约束：
/// 1. 允许携带 `DXGI_ADAPTER_FLAG_SOFTWARE` 的 IddCx 虚拟屏适配器进入候选（于 Pass 1 扫描）；
/// 2. 严格按小写 GDI `DeviceName`（如 `\\.\display1`）去重，防止同一桌面输出被硬件与软件适配器重复认领；
/// 3. 对非虚拟屏纯 `Microsoft Basic Render Driver (0x1414:0x008C)`：
///    - 若不存在其他活跃输出（如无 GPU 虚拟机唯一主屏），直接保留兜底；
///    - 若已存在其他活跃输出，仅当其 `DeviceName` 未被认领 **且** 受到有效附着、非镜像、正尺寸的 GDI 设备佐证时才保留，
///      既修复混合环境扩展屏（如 Issue #65）被静默吞掉的缺陷，又继续拦截无佐证的幽灵 Basic Render 输出。
pub fn should_include_dxgi_adapter_output_with_gdi(
    candidate: &WindowsDxgiOutputCandidate,
    context: DxgiOutputIncludeContext,
) -> bool {
    if context.already_claimed_device_name {
        return false;
    }
    if is_microsoft_basic_render_adapter(
        candidate.vendor_id,
        candidate.device_id,
        &candidate.adapter_desc,
    ) && !candidate.is_virtual_output
        && context.has_other_active_outputs
        && !context.corroborated_by_valid_gdi
    {
        return false;
    }
    true
}

/// GDI `EnumDisplayDevicesW(lpDevice, mon_idx, ...)` 枚举出的单条子监视器快照记录。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdiMonitorRecord {
    pub device_string: String,
    pub device_id: String,
    pub state_flags: u32,
}

impl GdiMonitorRecord {
    /// 判断该监视器条目是否带有 `DISPLAY_DEVICE_ACTIVE`（`0x0000_0001`）活跃点亮标志。
    pub const fn is_active(&self) -> bool {
        (self.state_flags & DISPLAY_MONITOR_ACTIVE_FLAG) != 0
    }
}

/// 从指定显示输出下枚举的子监视器条目（最多扫描前 16 槽位）中筛选当前真实活跃的监视器记录。
///
/// 设计原因与约束：
/// - Windows 同一 `\\.\DISPLAYx` 下常在 `mon_idx = 0` 残留已断开或已卸载的历史虚拟监视器条目（`StateFlags` 无 `ACTIVE` 位），
///   而当前真实点亮的物理显示屏位于后续 `mon_idx` 且携带 `DISPLAY_DEVICE_ACTIVE`；
/// - 因此必须严格筛选 `is_active() == true` 的真实活跃条目，杜绝非活跃死残留条目将物理屏误染为虚拟屏。
pub fn select_active_gdi_monitor(monitors: &[GdiMonitorRecord]) -> Option<&GdiMonitorRecord> {
    monitors.iter().take(16).find(|record| record.is_active())
}

/// 规范化 Windows 显示拓扑中每块显示器的底层采集源分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum WindowsDisplayCaptureSource {
    /// 存在可用 DXGI 输出绑定（硬件或软件/IddCx/GDI 佐证 Basic Render）。
    Dxgi,
    /// 仅在 GDI 活跃桌面枚举中可见、无对应 DXGI 输出绑定，采集时须直连 GDI。
    GdiOnly,
}

/// 供规范拓扑归并算法消费的单条已附着桌面 DXGI 输出候选记录（不含任何 Win32 句柄）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowsDxgiOutputCandidate {
    pub device_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub adapter_flags: u32,
    pub adapter_desc: String,
    pub is_software_adapter: bool,
    pub is_virtual_output: bool,
}

/// 供规范拓扑归并算法消费的单条真实 GDI 显示器候选记录（严禁混入 `GetSystemMetrics` 合成兜底项）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowsGdiDisplayCandidate {
    pub device_name: String,
    pub attached_to_desktop: bool,
    pub mirroring_driver: bool,
    pub has_positive_mode: bool,
    pub is_virtual: bool,
}

impl WindowsGdiDisplayCandidate {
    /// 判断该 GDI 条目是否为可采信的真实活跃桌面显示器（附着桌面、非镜像驱动、正像素尺寸且设备名非空）。
    pub fn is_valid_desktop_display(&self) -> bool {
        self.attached_to_desktop
            && !self.mirroring_driver
            && self.has_positive_mode
            && !self.device_name.trim().is_empty()
    }
}

/// 经 `resolve_windows_display_topology` 归并去重并统一编号后的规范 Windows 显示器条目。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedWindowsDisplay {
    pub display_id: u16,
    pub device_name: String,
    pub is_virtual: bool,
    pub capture_source: WindowsDisplayCaptureSource,
    /// 若来源为 `Dxgi`，记录在输入 `dxgi_candidates` 中的原始索引。
    pub dxgi_candidate_index: Option<usize>,
    /// 若在输入 `gdi_candidates` 中存在有效同设备名佐证或来源为 `GdiOnly`，记录首个有效索引。
    pub gdi_candidate_index: Option<usize>,
}

/// 将真实 DXGI 输出候选与真实 GDI 显示器候选归并为全局唯一的规范 Windows 显示拓扑。
///
/// 排序、准入与编号单一真值契约（供 `nndesk-media` 采集/输入与 `nndesk-infrastructure` 分辨率/DPI 共享）：
/// 1. Pass 0 保留硬件 DXGI 适配器输出顺序；
/// 2. Pass 1 保留软件/IddCx DXGI 适配器输出顺序；
/// 3. 按去首尾空白后的小写 Windows `DeviceName` 全局去重；
/// 4. 当已存在其他活跃输出时，非虚拟纯 `Microsoft Basic Render Driver (0x1414:0x008C)` 仅在设备名未认领
///    且受到有效 GDI 活跃非镜像正尺寸设备佐证时才保留，杜绝幽灵项与重复项；
/// 5. 末尾按 GDI 枚举顺序追加剩余未被认领的有效 GDI-only 设备（标记为 `GdiOnly`）；
/// 6. 全部归并完成后统一分配 `0, 1, 2, ...` 内部 `display_id`，严禁混入合成 `GetSystemMetrics` 记录。
pub fn resolve_windows_display_topology(
    dxgi_candidates: &[WindowsDxgiOutputCandidate],
    gdi_candidates: &[WindowsGdiDisplayCandidate],
) -> Vec<ResolvedWindowsDisplay> {
    let mut valid_gdi_by_key: HashMap<String, (usize, bool)> = HashMap::new();
    for (gdi_idx, gdi) in gdi_candidates.iter().enumerate() {
        if !gdi.is_valid_desktop_display() {
            continue;
        }
        let key = gdi.device_name.trim().to_ascii_lowercase();
        valid_gdi_by_key
            .entry(key)
            .or_insert((gdi_idx, gdi.is_virtual));
    }

    let non_basic_dxgi_keys: HashSet<String> = dxgi_candidates
        .iter()
        .filter_map(|item| {
            let trimmed = item.device_name.trim();
            if trimmed.is_empty()
                || (is_microsoft_basic_render_adapter(
                    item.vendor_id,
                    item.device_id,
                    &item.adapter_desc,
                ) && !item.is_virtual_output)
            {
                None
            } else {
                Some(trimmed.to_ascii_lowercase())
            }
        })
        .collect();

    let mut resolved = Vec::new();
    let mut claimed = HashSet::<String>::new();

    for software_pass in [false, true] {
        for (dxgi_idx, item) in dxgi_candidates.iter().enumerate() {
            if item.is_software_adapter != software_pass {
                continue;
            }
            let trimmed_name = item.device_name.trim();
            if trimmed_name.is_empty() {
                continue;
            }
            let key = trimmed_name.to_ascii_lowercase();
            let gdi_match = valid_gdi_by_key.get(&key).copied();
            // 预判完整候选集中是否已存在任意其他有效显示器（非 Basic Render DXGI 或有效 GDI-only），
            // 确保 Basic Render 独显兜底判定与候选枚举顺序彻底无关。
            let has_other_viable_display = !resolved.is_empty()
                || non_basic_dxgi_keys.iter().any(|other| other != &key)
                || valid_gdi_by_key.keys().any(|other| other != &key);
            if should_include_dxgi_adapter_output_with_gdi(
                item,
                DxgiOutputIncludeContext {
                    already_claimed_device_name: claimed.contains(&key),
                    has_other_active_outputs: has_other_viable_display,
                    corroborated_by_valid_gdi: gdi_match.is_some(),
                },
            ) {
                claimed.insert(key);
                let Ok(display_id) = u16::try_from(resolved.len()) else {
                    break;
                };
                let (gdi_candidate_index, gdi_is_virtual) = match gdi_match {
                    Some((idx, is_virt)) => (Some(idx), is_virt),
                    None => (None, false),
                };
                resolved.push(ResolvedWindowsDisplay {
                    display_id,
                    device_name: trimmed_name.to_owned(),
                    is_virtual: item.is_virtual_output || gdi_is_virtual,
                    capture_source: WindowsDisplayCaptureSource::Dxgi,
                    dxgi_candidate_index: Some(dxgi_idx),
                    gdi_candidate_index,
                });
            }
        }
    }

    for (gdi_idx, gdi) in gdi_candidates.iter().enumerate() {
        if !gdi.is_valid_desktop_display() {
            continue;
        }
        let trimmed_name = gdi.device_name.trim();
        let key = trimmed_name.to_ascii_lowercase();
        if !claimed.insert(key) {
            continue;
        }
        let Ok(display_id) = u16::try_from(resolved.len()) else {
            break;
        };
        resolved.push(ResolvedWindowsDisplay {
            display_id,
            device_name: trimmed_name.to_owned(),
            is_virtual: gdi.is_virtual,
            capture_source: WindowsDisplayCaptureSource::GdiOnly,
            dxgi_candidate_index: None,
            gdi_candidate_index: Some(gdi_idx),
        });
    }

    resolved
}

/// 供 DXGI 双遍枚举排序去重算法消费的单条已附着桌面输出原始元数据。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DxgiRawOutputMeta {
    pub device_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub adapter_flags: u32,
    pub adapter_desc: String,
    pub is_software_adapter: bool,
    pub is_virtual_output: bool,
}

impl From<&DxgiRawOutputMeta> for WindowsDxgiOutputCandidate {
    /// 将既有 `DxgiRawOutputMeta` 无损转换为规范拓扑候选记录，确保两条入口共享单一实现。
    fn from(meta: &DxgiRawOutputMeta) -> Self {
        Self {
            device_name: meta.device_name.clone(),
            vendor_id: meta.vendor_id,
            device_id: meta.device_id,
            adapter_flags: meta.adapter_flags,
            adapter_desc: meta.adapter_desc.clone(),
            is_software_adapter: meta.is_software_adapter,
            is_virtual_output: meta.is_virtual_output,
        }
    }
}

/// 按与 `resolve_windows_display_topology` 完全一致的双遍规则生成活跃 DXGI 显示输出 `DeviceName` 序列。
///
/// 设计约束：直接委托 `resolve_windows_display_topology(candidates, &[])`，消除重复排序/去重/过滤逻辑；
/// 由于未传入 GDI 佐证，存在其他活跃输出时非虚拟纯 `Microsoft Basic Render Driver` 仍被排除。
pub fn select_two_pass_dxgi_device_names(raw_outputs: &[DxgiRawOutputMeta]) -> Vec<String> {
    let candidates: Vec<WindowsDxgiOutputCandidate> = raw_outputs
        .iter()
        .map(WindowsDxgiOutputCandidate::from)
        .collect();
    resolve_windows_display_topology(&candidates, &[])
        .into_iter()
        .map(|item| item.device_name)
        .collect()
}
