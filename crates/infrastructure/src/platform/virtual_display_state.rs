//! 虚拟显示器跨进程恢复状态落盘与纯函数拓扑策略模块。
//!
//! 职责划分：
//! - 将活跃虚拟屏句柄与首次激活前采集的物理拓扑基线原子写入 `virtual_display_state.json`，
//!   保证子 `--worker` 进程强杀跳过 `Drop` 时，父 Session 0 监管器或重启实例仍能读取并执行 `restore_all()`；
//! - 提供无副作用的纯函数策略：驱动特征分类、候选显示模式最优匹配、探测聚合以及主屏切换无重叠坐标偏移计算。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_application::ports::media::VirtualDisplayHandle;
use serde::{Deserialize, Serialize};

use crate::{
    error::InfraError,
    platform::virtual_display::{
        DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologySnapshot,
        VirtualDisplayDriverKind, VirtualDisplayProbeReport,
    },
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 跨进程共享的虚拟显示器拓扑恢复状态文件名（位于配置数据目录下）。
pub const VIRTUAL_DISPLAY_STATE_FILENAME: &str = "virtual_display_state.json";

/// 持久化拓扑恢复状态文件的当前 schema 版本号。
pub const VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION: u32 = 1;

/// 防止异常超大文件耗尽内存的状态文件读取上限（2 MiB）。
const MAX_PERSISTED_STATE_BYTES: u64 = 2 * 1024 * 1024;

/// 落盘的虚拟显示器恢复状态，供跨进程看门狗在 Worker 崩溃后精确回收并还原物理主屏。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct PersistedVirtualDisplayState {
    pub(crate) schema_version: u32,
    pub(crate) active_handles: Vec<VirtualDisplayHandle>,
    pub(crate) baseline_snapshot: Option<DisplayTopologySnapshot>,
}

/// 计算指定配置根目录下跨进程虚拟显示器恢复状态文件的完整路径。
pub fn virtual_display_state_path(config_root: &Path) -> PathBuf {
    config_root.join(VIRTUAL_DISPLAY_STATE_FILENAME)
}

/// 从磁盘加载跨进程虚拟显示器恢复状态；文件不存在返回 `Ok(None)`，格式损坏或未知版本返回可读错误。
pub(crate) fn load_persisted_state(
    path: &Path,
) -> Result<Option<PersistedVirtualDisplayState>, InfraError> {
    ensure_regular_or_missing(path)?;
    let metadata = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(InfraError::storage_io("读取虚拟显示器状态文件元数据", err)),
    };
    if metadata.len() > MAX_PERSISTED_STATE_BYTES {
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "虚拟显示器恢复状态文件过大（{} 字节，上限 {} 字节），拒绝加载",
                metadata.len(),
                MAX_PERSISTED_STATE_BYTES
            ),
        });
    }

    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(InfraError::storage_io("读取虚拟显示器状态文件", err)),
    };
    let parsed: PersistedVirtualDisplayState =
        serde_json::from_str(&raw).map_err(|err| InfraError::VirtualDisplay {
            reason: format!("解析虚拟显示器恢复状态文件失败：{err}"),
        })?;
    if parsed.schema_version != VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION {
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "不支持的虚拟显示器恢复状态版本 {}（当前支持版本 {}）",
                parsed.schema_version, VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION
            ),
        });
    }
    Ok(Some(parsed))
}

/// 原子持久化虚拟显示器活跃句柄与基线快照；若两者均为空则自动删除状态文件以保持目录整洁。
pub(crate) fn save_persisted_state(
    path: &Path,
    active_handles: &[VirtualDisplayHandle],
    baseline_snapshot: Option<&DisplayTopologySnapshot>,
) -> Result<(), InfraError> {
    if active_handles.is_empty() && baseline_snapshot.is_none() {
        return remove_persisted_state(path);
    }
    let payload = PersistedVirtualDisplayState {
        schema_version: VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION,
        active_handles: active_handles.to_vec(),
        baseline_snapshot: baseline_snapshot.cloned(),
    };
    let bytes = serde_json::to_vec_pretty(&payload).map_err(|err| InfraError::VirtualDisplay {
        reason: format!("序列化虚拟显示器恢复状态失败：{err}"),
    })?;
    atomic_write_file(path, &bytes)
}

/// 幂等移除虚拟显示器恢复状态文件；文件已不存在时返回 `Ok(())`。
pub(crate) fn remove_persisted_state(path: &Path) -> Result<(), InfraError> {
    ensure_regular_or_missing(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(InfraError::storage_io("清理虚拟显示器恢复状态文件", err)),
    }
}

/// 单个活跃显示器在拓扑重排时的目标平移记录 `(device_name, target_x, target_y)`。
pub type DisplayPositionShift = (String, i32, i32);

/// 分离当前主屏时的晋升计划：`(new_primary_device, other_active_display_shifts)`。
pub type PrimaryDetachPromotion = (String, Vec<DisplayPositionShift>);

/// 计算将 `new_primary_device` 设为主屏（原点 `(0, 0)`、宽度 `new_primary_width`）时，
/// 其余活跃显示器需要同步平移的目标 `(device_name, new_x, new_y)` 列表。
///
/// 约束说明：
/// - Windows GDI 要求主屏必须位于 `(0, 0)`，若不平移原主屏及左侧副屏，新旧主屏将重叠或触发 GDI 拒绝提交；
/// - 当其余活跃显示器的最小 X 小于 `new_primary_width` 时，将所有其他活跃显示器统一右移
///   `delta = new_primary_width - min_other_x`，既消除重叠又完整保留原有相对排列关系。
pub fn compute_primary_switch_shifts(
    snapshot: &DisplayTopologySnapshot,
    new_primary_device: &str,
    new_primary_width: u32,
) -> Vec<DisplayPositionShift> {
    let others: Vec<_> = snapshot
        .entries
        .iter()
        .filter(|entry| {
            entry.active
                && entry.width > 0
                && entry.height > 0
                && !entry.device_name.is_empty()
                && !entry.device_name.eq_ignore_ascii_case(new_primary_device)
        })
        .collect();
    if others.is_empty() {
        return Vec::new();
    }

    let min_other_x = others
        .iter()
        .map(|entry| entry.position_x)
        .min()
        .unwrap_or(0);
    let primary_right = i32::try_from(new_primary_width).unwrap_or(i32::MAX);
    if min_other_x >= primary_right {
        return Vec::new();
    }

    let shift_x = primary_right.saturating_sub(min_other_x);
    others
        .into_iter()
        .map(|entry| {
            (
                entry.device_name.clone(),
                entry.position_x.saturating_add(shift_x),
                entry.position_y,
            )
        })
        .collect()
}

/// 判断指定设备名在当前实时枚举出的显示适配器列表中是否正附着于桌面（`active == true`）。
///
/// 设计原因：恢复物理拓扑快照时，基线里往往包含多个从未插线的物理 HDMI/DP 空端口（`active == false`），
/// 对这些未附着设备执行 `0x0` 分离会触发 Win32 `DISP_CHANGE_BADMODE (-2)` 或 `DISP_CHANGE_FAILED (-1)`；
/// 仅对实时仍附着于桌面的非基线活跃设备执行分离，即可彻底消除假失败。
pub fn is_device_currently_attached(
    device_name: &str,
    live_adapters: &[DisplayAdapterInfo],
) -> bool {
    if device_name.is_empty() {
        return false;
    }
    live_adapters
        .iter()
        .any(|adapter| adapter.active && adapter.device_name.eq_ignore_ascii_case(device_name))
}

/// 计算在分离当前主屏 `detaching_device` 前应晋升为新主屏 `(0, 0)` 的备用活跃显示器，
/// 以及其余活跃显示器所需的刚性平移目标 `(device_name, shifted_x, shifted_y)` 列表。
///
/// 设计原因与取舍：
/// - Windows GDI 严禁在不指定新主屏的情况下单独提交分离当前主屏，必须将新主屏的 `CDS_SET_PRIMARY`
///   与原主屏分离在同一次 `CDS_NORESET` 暂存批次内合并提交；
/// - 若 `detaching_device` 当前并非主屏或没有其他活跃显示器可晋升，返回 `None`；
/// - 优先晋升物理显示器（`detected_virtual_driver.is_none()`），其次按最左坐标与设备名确定性挑选，
///   并将其他剩余活跃屏统一平移 `(-promote_x, -promote_y)` 以保持零重叠相对布局。
pub fn plan_primary_detach_promotion(
    snapshot: &DisplayTopologySnapshot,
    detaching_device: &str,
) -> Option<PrimaryDetachPromotion> {
    let is_detaching_primary = snapshot.entries.iter().any(|entry| {
        entry.active && entry.primary && entry.device_name.eq_ignore_ascii_case(detaching_device)
    });
    if !is_detaching_primary {
        return None;
    }

    let promote = snapshot
        .entries
        .iter()
        .filter(|entry| {
            entry.active
                && entry.width > 0
                && entry.height > 0
                && !entry.device_name.is_empty()
                && !entry.device_name.eq_ignore_ascii_case(detaching_device)
        })
        .min_by(|a, b| {
            a.detected_virtual_driver
                .is_some()
                .cmp(&b.detected_virtual_driver.is_some())
                .then_with(|| a.position_x.cmp(&b.position_x))
                .then_with(|| a.position_y.cmp(&b.position_y))
                .then_with(|| {
                    a.device_name
                        .to_ascii_lowercase()
                        .cmp(&b.device_name.to_ascii_lowercase())
                })
        })?;

    let origin_x = promote.position_x;
    let origin_y = promote.position_y;
    let other_shifts = snapshot
        .entries
        .iter()
        .filter(|entry| {
            entry.active
                && entry.width > 0
                && entry.height > 0
                && !entry.device_name.is_empty()
                && !entry.device_name.eq_ignore_ascii_case(detaching_device)
                && !entry.device_name.eq_ignore_ascii_case(&promote.device_name)
        })
        .map(|entry| {
            (
                entry.device_name.clone(),
                entry.position_x.saturating_sub(origin_x),
                entry.position_y.saturating_sub(origin_y),
            )
        })
        .collect();

    Some((promote.device_name.clone(), other_shifts))
}

/// 按显示适配器描述与设备 ID 匹配已知虚拟显示器驱动特征，不误报普通物理 GPU。
pub fn classify_virtual_driver(
    device_string: &str,
    device_id: &str,
) -> Option<VirtualDisplayDriverKind> {
    let combined = format!(
        "{} {}",
        device_string.to_ascii_lowercase(),
        device_id.to_ascii_lowercase()
    );
    if combined.contains("nndesk") && (combined.contains("virtual") || combined.contains("idd")) {
        return Some(VirtualDisplayDriverKind::NndeskIdd);
    }
    if combined.contains("gameviewer")
        || combined.contains("uuremote")
        || combined.contains("uu remote")
    {
        return Some(VirtualDisplayDriverKind::GameViewerVdd);
    }
    if combined.contains("parsec virtual display") || combined.contains("parsecvda") {
        return Some(VirtualDisplayDriverKind::ParsecVdd);
    }
    if combined.contains("oray") || combined.contains("sunlogin") || combined.contains("todesk") {
        return Some(VirtualDisplayDriverKind::OrayVdd);
    }
    if combined.contains("iddsampledriver")
        || combined.contains("mttvdd")
        || combined.contains("mikethetech")
        || combined.contains("sudomaker")
        || combined.contains("virtual display driver")
        || combined.contains("indirect display")
    {
        return Some(VirtualDisplayDriverKind::IddSampleOrMttVdd);
    }
    if combined.contains("spacedesk")
        || combined.contains("amyuni")
        || combined.contains("virtual display")
    {
        return Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay);
    }
    None
}

/// 从驱动上报的候选显示模式中选择与客户端请求 `(width, height, refresh_hz)` 最匹配的条目：
/// 优先精确匹配分辨率与刷新率，其次匹配分辨率与最接近刷新率，最后按面积与刷新率最小距离兜底。
pub fn select_best_display_mode(
    candidates: &[DisplayModeCandidate],
    target_width: u32,
    target_height: u32,
    target_hz: u16,
) -> Option<DisplayModeCandidate> {
    if candidates.is_empty() {
        return None;
    }
    candidates.iter().copied().min_by_key(|mode| {
        let exact_res_penalty =
            u8::from(mode.width != target_width || mode.height != target_height);
        let res_distance = u64::from(mode.width.abs_diff(target_width))
            .saturating_add(u64::from(mode.height.abs_diff(target_height)));
        let hz_distance = u32::from(mode.refresh_hz.abs_diff(target_hz));
        let bpp_penalty = u8::from(mode.bits_per_pel < 32);
        (exact_res_penalty, res_distance, hz_distance, bpp_penalty)
    })
}

/// 从已枚举适配器切片聚合探测报告并去重识别到的虚拟驱动种类。
pub fn probe_from_adapters(adapters: &[DisplayAdapterInfo]) -> VirtualDisplayProbeReport {
    let mut virtual_drivers = Vec::new();
    for adapter in adapters {
        let detected = adapter
            .detected_virtual_driver
            .or_else(|| classify_virtual_driver(&adapter.device_string, &adapter.device_id));
        if let Some(kind) = detected
            && !virtual_drivers.contains(&kind)
        {
            virtual_drivers.push(kind);
        }
    }
    VirtualDisplayProbeReport {
        adapters: adapters.to_vec(),
        virtual_drivers,
    }
}

/// 筛选当前可用的虚拟显示器候选适配器并按驱动优先级排序，避免误选零可用模式的空壳虚拟适配器。
///
/// 排序与筛选规则：
/// - 仅保留识别到虚拟驱动且非镜像驱动（`!mirroring_driver`）的适配器；
/// - 必须通过调用方提供的 `is_usable` 可用性探针（例如 `EnumDisplaySettingsExW` 返回非空模式或已挂载桌面）；
/// - 按 `VirtualDisplayDriverKind::priority_rank` 升序排列（`NndeskIdd` > `IddSampleOrMttVdd` > `ParsecVdd` >
///   `GameViewerVdd` > `OrayVdd` > `ThirdPartyVirtualDisplay`），同优先级下优先已激活适配器。
pub fn rank_usable_virtual_adapters<F>(
    adapters: &[DisplayAdapterInfo],
    mut is_usable: F,
) -> Vec<(usize, DisplayAdapterInfo)>
where
    F: FnMut(&DisplayAdapterInfo) -> bool,
{
    let mut candidates: Vec<(usize, VirtualDisplayDriverKind, DisplayAdapterInfo)> = adapters
        .iter()
        .enumerate()
        .filter_map(|(idx, adapter)| {
            if adapter.mirroring_driver {
                return None;
            }
            let kind = adapter
                .detected_virtual_driver
                .or_else(|| classify_virtual_driver(&adapter.device_string, &adapter.device_id))?;
            if !is_usable(adapter) {
                return None;
            }
            let mut normalized = adapter.clone();
            normalized.detected_virtual_driver = Some(kind);
            Some((idx, kind, normalized))
        })
        .collect();

    candidates.sort_by(|(_, kind_a, a), (_, kind_b, b)| {
        kind_a
            .priority_rank()
            .cmp(&kind_b.priority_rank())
            .then_with(|| (!a.active).cmp(&(!b.active)))
            .then_with(|| {
                a.device_name
                    .to_ascii_lowercase()
                    .cmp(&b.device_name.to_ascii_lowercase())
            })
    });

    candidates
        .into_iter()
        .map(|(idx, _, adapter)| (idx, adapter))
        .collect()
}

/// 将 Win32 `ChangeDisplaySettingsExW` 返回的 `DISP_CHANGE_*` 状态码翻译为可读中文诊断文案。
///
/// 设计约束：避免把裸数字（如 `Win32 错误码 1`）直接暴露给用户或日志，便于定位未插屏或不支持的分辨率。
pub fn format_disp_change_error(code: i32) -> String {
    match code {
        0 => "显示配置变更成功（DISP_CHANGE_SUCCESSFUL, code=0）".to_owned(),
        1 => "驱动要求重启或尚未插入虚拟监视器（DISP_CHANGE_RESTART, code=1）".to_owned(),
        -1 => "显示驱动拒绝了该显示配置变更（DISP_CHANGE_FAILED, code=-1）".to_owned(),
        -2 => "不支持该分辨率或刷新率（DISP_CHANGE_BADMODE, code=-2）".to_owned(),
        -3 => "无法将显示配置写入系统注册表（DISP_CHANGE_NOTUPDATED, code=-3）".to_owned(),
        -4 => "显示配置标志组合无效（DISP_CHANGE_BADFLAGS, code=-4）".to_owned(),
        -5 => "显示配置参数无效（DISP_CHANGE_BADPARAM, code=-5）".to_owned(),
        -6 => "系统 DualView 状态阻止了本次显示配置变更（DISP_CHANGE_BADDUALVIEW, code=-6）"
            .to_owned(),
        other => format!("未知 Windows 显示配置错误（DISP_CHANGE code={other}）"),
    }
}

/// 从 `VirtualDisplayHandle.token` 中提取精确的 Win32 显示设备名（如 `\\.\DISPLAY2`），供被控端匹配 DXGI 输出。
///
/// 约束说明：支持直接存储 `\\.\DISPLAYx` 或带 `device=` 前缀的令牌格式，空串与空白令牌返回 `None`。
pub fn device_name_from_token(token: &str) -> Option<&str> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = trimmed
        .strip_prefix("device=")
        .map(str::trim)
        .unwrap_or(trimmed);
    if candidate.is_empty() {
        None
    } else {
        Some(candidate)
    }
}
