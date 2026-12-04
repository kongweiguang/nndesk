//! 虚拟显示器跨进程恢复状态原子落盘（`virtual_display_state.json`）与驱动分类/模式匹配模块。
//!
//! 职责划分：
//! - 将活跃虚拟屏句柄、IddCx 驱动槽位记录与首次激活前采集的物理拓扑基线原子写入 `virtual_display_state.json`，
//!   保证子 `--worker` 崩溃或宿主机断电重启后，父监管器或冷启动自检仍能精确拔除驱动槽位并还原物理主屏；
//! - 提供无副作用的驱动特征识别、候选分辨率匹配与 `DISP_CHANGE_*` 中文诊断。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_application::ports::media::VirtualDisplayHandle;
use serde::{Deserialize, Serialize};

pub use crate::platform::virtual_display_topology::{
    TopologyRestoreOp, TopologyRestorePlan, compute_primary_switch_shifts,
    is_device_currently_attached, is_virtual_topology_entry, plan_primary_detach_promotion,
    plan_topology_restore,
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::{
            DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologySnapshot,
            VirtualDisplayDriverKind, VirtualDisplayProbeReport,
        },
        win_idd_driver::PluggedIddSlot,
    },
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 跨进程共享的虚拟显示器拓扑恢复状态文件名（位于配置数据目录下）。
pub const VIRTUAL_DISPLAY_STATE_FILENAME: &str = "virtual_display_state.json";

/// 持久化拓扑恢复状态文件的当前 schema 版本号（新增字段使用 `#[serde(default)]` 无缝前向兼容）。
pub const VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION: u32 = 1;

/// 防止异常超大文件耗尽内存的状态文件读取上限（2 MiB）。
const MAX_PERSISTED_STATE_BYTES: u64 = 2 * 1024 * 1024;

/// 落盘的虚拟显示器恢复状态，供跨进程看门狗与冷启动自愈精确拔除 IddCx 槽位并还原物理主屏。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct PersistedVirtualDisplayState {
    pub(crate) schema_version: u32,
    pub(crate) active_handles: Vec<VirtualDisplayHandle>,
    #[serde(default)]
    pub(crate) active_idd_slots: Vec<PluggedIddSlot>,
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

/// 原子持久化虚拟显示器活跃句柄、IddCx 槽位与基线快照；若全部为空则自动删除状态文件。
pub(crate) fn save_persisted_state(
    path: &Path,
    active_handles: &[VirtualDisplayHandle],
    active_idd_slots: &[PluggedIddSlot],
    baseline_snapshot: Option<&DisplayTopologySnapshot>,
) -> Result<(), InfraError> {
    if active_handles.is_empty() && active_idd_slots.is_empty() && baseline_snapshot.is_none() {
        return remove_persisted_state(path);
    }
    let payload = PersistedVirtualDisplayState {
        schema_version: VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION,
        active_handles: active_handles.to_vec(),
        active_idd_slots: active_idd_slots.to_vec(),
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
        || combined.contains("usbmmidd")
        || combined.contains("mobile monitor")
        || combined.contains("virtual display")
    {
        return Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay);
    }
    None
}

/// 从驱动上报的候选显示模式中选择与客户端请求 `(width, height, refresh_hz)` 最匹配的条目。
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

/// 筛选当前可用的虚拟显示器候选适配器并按驱动优先级排序，自动过滤镜像驱动与未插屏零模式空壳适配器。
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

/// 从 `VirtualDisplayHandle.token` 中提取精确的 Win32 显示设备名（如 `\\.\DISPLAY2`），兼容 `slot=N;device=\\.\DISPLAY2` 复合令牌。
pub fn device_name_from_token(token: &str) -> Option<&str> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    for segment in trimmed.split(';') {
        let part = segment.trim();
        if let Some(rest) = part.strip_prefix("device=") {
            let dev = rest.trim();
            return (!dev.is_empty()).then_some(dev);
        }
    }
    if trimmed.starts_with("slot=") {
        return None;
    }
    Some(trimmed)
}

/// 从复合令牌 `slot=N;device=\\.\DISPLAYx` 中提取可选槽位号 `slot`（若未编码槽位号则返回 `None`）。
pub fn slot_from_token(token: &str) -> Option<u8> {
    for segment in token.trim().split(';') {
        let part = segment.trim();
        if let Some(rest) = part.strip_prefix("slot=")
            && let Ok(slot) = rest.trim().parse::<u8>()
        {
            return Some(slot);
        }
    }
    None
}
