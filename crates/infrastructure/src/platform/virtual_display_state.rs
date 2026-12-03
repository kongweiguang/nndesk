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
        DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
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

/// 单条经过安全校验的显示拓扑还原指令。
///
/// 设计约束：
/// - 物理显示器（`detected_virtual_driver.is_none()`）只允许恢复或无重叠平移，结构上绝不允许生成分离指令；
/// - 必选主屏项暂存失败时必须中止整批提交并回滚注册表，杜绝提交破坏性的半成品拓扑。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TopologyRestoreOp {
    /// 恢复基线中原先活跃的显示器（分辨率、刷新率、色深、坐标与可选主屏标记）。
    RestoreActive {
        entry: DisplayTopologyEntry,
        /// 是否属于本次拓扑恢复的必选主屏项。
        required_primary: bool,
    },
    /// 仅平移中途新接入的实时活跃物理屏坐标以消除重叠，绝不改变其启用状态或分辨率。
    ShiftLivePhysical {
        device_name: String,
        position_x: i32,
        position_y: i32,
    },
    /// 仅在实时拓扑中确认为虚拟驱动且不属于基线活跃屏时分离该虚拟显示器。
    DetachVirtual { device_name: String },
}

/// 显示拓扑还原的纯函数规划结果。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TopologyRestorePlan {
    pub ops: Vec<TopologyRestoreOp>,
    /// 当基线快照已完全过期（例如仅记录已停用的第三方虚拟屏，而当前已有健康物理屏在线）时置为 `true`。
    pub skipped_stale_snapshot: bool,
}

/// 综合字段标记与驱动特征串判定一条拓扑记录是否属于虚拟显示器驱动。
///
/// 设计原因：兼容旧版持久化状态文件或未预填 `detected_virtual_driver` 的调用方，避免误把虚拟屏或物理屏错判。
pub fn is_virtual_topology_entry(entry: &DisplayTopologyEntry) -> bool {
    entry.detected_virtual_driver.is_some()
        || classify_virtual_driver(&entry.device_string, &entry.device_id).is_some()
}

/// 判断两个屏幕矩形 `(x, y, width, height)` 是否存在非零面积重叠。
fn rects_overlap(a: (i32, i32, u32, u32), b: (i32, i32, u32, u32)) -> bool {
    let a_left = i64::from(a.0);
    let a_top = i64::from(a.1);
    let a_right = a_left + i64::from(a.2);
    let a_bottom = a_top + i64::from(a.3);
    let b_left = i64::from(b.0);
    let b_top = i64::from(b.1);
    let b_right = b_left + i64::from(b.2);
    let b_bottom = b_top + i64::from(b.3);
    a_left < b_right && b_left < a_right && a_top < b_bottom && b_top < a_bottom
}

/// 判断基线活跃条目与实时拓扑条目是否已处于完全一致的活跃几何与主屏状态（用于跳过无意义的 GDI 提交与屏幕闪烁）。
fn entry_matches_live(baseline: &DisplayTopologyEntry, live: &DisplayTopologyEntry) -> bool {
    live.active
        && live.primary == baseline.primary
        && live.position_x == baseline.position_x
        && live.position_y == baseline.position_y
        && live.width == baseline.width
        && live.height == baseline.height
        && live.refresh_hz.max(30) == baseline.refresh_hz.max(30)
}

/// 根据“激活前保存的基线快照”与“此刻实时拓扑快照”生成严格安全、可验证的显示拓扑还原计划。
///
/// 核心不变式：
/// 1. 绝不分离任何物理显示器（无论基线中它当时是否 `active`，例如中途热插拔物理副屏或基线拍自第三方黑屏/虚拟屏态）；
/// 2. 若基线里不存在任何活跃物理屏（仅含第三方虚拟屏如 GameViewer）而当前桌面已有健康物理屏在线，
///    绝不把当前物理桌面倒退回过期虚拟屏快照；仅清理确实属于非基线且实时残留的虚拟屏；
/// 3. 中途新接入的物理副屏若与恢复后的基线屏坐标重叠，仅做无重叠右移而不关闭；
/// 4. 若当前桌面已与目标拓扑完全一致且无残留非基线虚拟屏，返回空计划以实现零副作用幂等。
pub fn plan_topology_restore(
    baseline: &DisplayTopologySnapshot,
    live_snapshot: &DisplayTopologySnapshot,
) -> TopologyRestorePlan {
    if baseline.entries.is_empty() {
        return TopologyRestorePlan::default();
    }

    let find_live = |device_name: &str| -> Option<&DisplayTopologyEntry> {
        live_snapshot
            .entries
            .iter()
            .find(|item| item.device_name.eq_ignore_ascii_case(device_name))
    };
    let is_valid_active = |entry: &DisplayTopologyEntry| -> bool {
        entry.active && entry.width > 0 && entry.height > 0 && !entry.device_name.is_empty()
    };

    let baseline_active: Vec<&DisplayTopologyEntry> = baseline
        .entries
        .iter()
        .filter(|entry| is_valid_active(entry))
        .collect();
    let baseline_active_physical: Vec<&DisplayTopologyEntry> = baseline_active
        .iter()
        .copied()
        .filter(|entry| !is_virtual_topology_entry(entry))
        .collect();
    let live_active_physical: Vec<&DisplayTopologyEntry> = live_snapshot
        .entries
        .iter()
        .filter(|entry| is_valid_active(entry) && !is_virtual_topology_entry(entry))
        .collect();

    // 场景保护：基线仅记录第三方虚拟屏（无活跃物理屏），但用户本机此刻已处于正常物理屏状态。
    // 绝不尝试切回过期虚拟屏或关闭物理屏，仅安全清理确属非基线且当前仍挂在桌面的多余虚拟屏。
    if baseline_active_physical.is_empty() && !live_active_physical.is_empty() {
        let detach_targets: Vec<&DisplayTopologyEntry> = live_snapshot
            .entries
            .iter()
            .filter(|live| {
                live.active
                    && !live.device_name.is_empty()
                    && is_virtual_topology_entry(live)
                    && !baseline_active
                        .iter()
                        .any(|b| b.device_name.eq_ignore_ascii_case(&live.device_name))
            })
            .collect();
        if detach_targets.is_empty() {
            return TopologyRestorePlan {
                ops: Vec::new(),
                skipped_stale_snapshot: true,
            };
        }

        let mut ops = Vec::new();
        if let Some(primary_detach) = detach_targets.iter().find(|live| live.primary)
            && let Some((promote_device, other_shifts)) =
                plan_primary_detach_promotion(live_snapshot, &primary_detach.device_name)
            && let Some(promote_live) = find_live(&promote_device)
        {
            let mut promoted = promote_live.clone();
            promoted.primary = true;
            promoted.position_x = 0;
            promoted.position_y = 0;
            ops.push(TopologyRestoreOp::RestoreActive {
                entry: promoted,
                required_primary: true,
            });
            for (other_device, shifted_x, shifted_y) in other_shifts {
                if !detach_targets
                    .iter()
                    .any(|d| d.device_name.eq_ignore_ascii_case(&other_device))
                {
                    ops.push(TopologyRestoreOp::ShiftLivePhysical {
                        device_name: other_device,
                        position_x: shifted_x,
                        position_y: shifted_y,
                    });
                }
            }
        }
        for target in detach_targets {
            ops.push(TopologyRestoreOp::DetachVirtual {
                device_name: target.device_name.clone(),
            });
        }
        return TopologyRestorePlan {
            ops,
            skipped_stale_snapshot: false,
        };
    }

    // 筛选需要恢复的基线活跃屏：物理屏均纳入，基线原有虚拟屏仅在实时仍在线或当前无活跃物理屏时才纳入。
    let mut restore_entries: Vec<&DisplayTopologyEntry> = baseline_active
        .iter()
        .copied()
        .filter(|entry| {
            if !is_virtual_topology_entry(entry) {
                true
            } else {
                live_active_physical.is_empty()
                    || find_live(&entry.device_name).is_some_and(|live| live.active)
            }
        })
        .collect();
    restore_entries.sort_by(|a, b| {
        (!a.primary)
            .cmp(&(!b.primary))
            .then_with(|| a.position_x.cmp(&b.position_x))
            .then_with(|| a.position_y.cmp(&b.position_y))
            .then_with(|| {
                a.device_name
                    .to_ascii_lowercase()
                    .cmp(&b.device_name.to_ascii_lowercase())
            })
    });

    // 找出实时在线但不在恢复列表中的物理屏（例如中途热插拔的物理副屏）：绝不分离，仅在坐标重叠时平移。
    let mut planned_rects: Vec<(i32, i32, u32, u32)> = restore_entries
        .iter()
        .map(|e| (e.position_x, e.position_y, e.width, e.height))
        .collect();
    let mut max_right: i32 = restore_entries
        .iter()
        .map(|e| {
            e.position_x
                .saturating_add(i32::try_from(e.width).unwrap_or(i32::MAX))
        })
        .max()
        .unwrap_or(0);
    let mut shift_ops = Vec::new();
    let mut extra_live_physical: Vec<&DisplayTopologyEntry> = live_active_physical
        .iter()
        .copied()
        .filter(|live| {
            !restore_entries
                .iter()
                .any(|entry| entry.device_name.eq_ignore_ascii_case(&live.device_name))
        })
        .collect();
    extra_live_physical.sort_by(|a, b| {
        a.position_x
            .cmp(&b.position_x)
            .then_with(|| a.position_y.cmp(&b.position_y))
            .then_with(|| {
                a.device_name
                    .to_ascii_lowercase()
                    .cmp(&b.device_name.to_ascii_lowercase())
            })
    });
    for live in extra_live_physical {
        let live_rect = (live.position_x, live.position_y, live.width, live.height);
        let overlaps = planned_rects
            .iter()
            .any(|&rect| rects_overlap(live_rect, rect));
        if overlaps {
            let target_x = max_right;
            let target_y = live.position_y;
            shift_ops.push(TopologyRestoreOp::ShiftLivePhysical {
                device_name: live.device_name.clone(),
                position_x: target_x,
                position_y: target_y,
            });
            planned_rects.push((target_x, target_y, live.width, live.height));
            max_right = target_x.saturating_add(i32::try_from(live.width).unwrap_or(i32::MAX));
        } else {
            planned_rects.push((live.position_x, live.position_y, live.width, live.height));
            max_right = max_right.max(
                live.position_x
                    .saturating_add(i32::try_from(live.width).unwrap_or(i32::MAX)),
            );
        }
    }

    // 仅分离实时已附着、确认为虚拟驱动且不属于基线活跃屏的虚拟显示器，结构上绝不触碰物理屏。
    let mut detach_targets: Vec<String> = live_snapshot
        .entries
        .iter()
        .filter(|live| {
            live.active
                && !live.device_name.is_empty()
                && is_virtual_topology_entry(live)
                && !baseline_active
                    .iter()
                    .any(|b| b.device_name.eq_ignore_ascii_case(&live.device_name))
        })
        .map(|live| live.device_name.clone())
        .collect();

    // 防零屏幕兜底：若分离这些虚拟屏后桌面上既没有待恢复屏也没有其他存活屏，禁止把系统分离成零屏幕。
    let surviving_live_count = live_snapshot
        .entries
        .iter()
        .filter(|live| {
            live.active
                && !detach_targets
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&live.device_name))
        })
        .count();
    if restore_entries.is_empty() && surviving_live_count == 0 {
        detach_targets.clear();
    }

    // 幂等零副作用优化：所有待恢复屏均已与当前实时状态一致，且无需平移或分离任何虚拟屏，跳过 GDI 调用。
    let all_restore_already_matched = restore_entries.iter().all(|entry| {
        find_live(&entry.device_name).is_some_and(|live| entry_matches_live(entry, live))
    });
    if detach_targets.is_empty() && shift_ops.is_empty() && all_restore_already_matched {
        return TopologyRestorePlan {
            ops: Vec::new(),
            skipped_stale_snapshot: false,
        };
    }

    let mut ops =
        Vec::with_capacity(restore_entries.len() + shift_ops.len() + detach_targets.len());
    for entry in restore_entries {
        ops.push(TopologyRestoreOp::RestoreActive {
            entry: entry.clone(),
            required_primary: entry.primary,
        });
    }
    ops.extend(shift_ops);
    for device_name in detach_targets {
        ops.push(TopologyRestoreOp::DetachVirtual { device_name });
    }

    TopologyRestorePlan {
        ops,
        skipped_stale_snapshot: false,
    }
}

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
