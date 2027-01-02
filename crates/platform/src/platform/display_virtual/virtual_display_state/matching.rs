//! 虚拟显示器驱动模式匹配、适配器优先级排序与 `DISP_CHANGE_*` 诊断文案映射。
//!
//! @author kongweiguang

use super::{VirtualDisplayDriverKind, classify_virtual_driver};
use crate::platform::virtual_display::{
    DisplayAdapterInfo, DisplayModeCandidate, VirtualDisplayProbeReport,
};

/// 从驱动上报的候选显示模式中选择与客户端请求 `(width, height, refresh_hz)` 最匹配的条目。
pub fn select_best_display_mode(
    candidates: &[DisplayModeCandidate],
    target_width: u32,
    target_height: u32,
    target_hz: u16,
) -> Option<DisplayModeCandidate> {
    candidates.iter().copied().min_by_key(|m| {
        (
            u8::from(m.width != target_width || m.height != target_height),
            u64::from(m.width.abs_diff(target_width)) + u64::from(m.height.abs_diff(target_height)),
            u32::from(m.refresh_hz.abs_diff(target_hz)),
            u8::from(m.bits_per_pel < 32),
        )
    })
}

/// 从已枚举适配器切片聚合探测报告并去重识别到的虚拟驱动种类。
pub fn probe_from_adapters(adapters: &[DisplayAdapterInfo]) -> VirtualDisplayProbeReport {
    let mut virtual_drivers = Vec::new();
    for a in adapters {
        if let Some(k) = a
            .detected_virtual_driver
            .or_else(|| classify_virtual_driver(&a.device_string, &a.device_id))
            && !virtual_drivers.contains(&k)
        {
            virtual_drivers.push(k);
        }
    }
    VirtualDisplayProbeReport {
        adapters: adapters.to_vec(),
        virtual_drivers,
    }
}

/// 规范化首选驱动选择器（空白或 `"auto"` 视为无偏好）。
fn normalize_preferred_selector(sel: Option<&str>) -> Option<&str> {
    sel.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
}

/// 筛选当前可用的虚拟显示器候选适配器并按驱动优先级排序。
pub fn rank_usable_virtual_adapters(
    adapters: &[DisplayAdapterInfo],
    is_usable: impl FnMut(&DisplayAdapterInfo) -> bool,
) -> Vec<(usize, DisplayAdapterInfo)> {
    rank_usable_virtual_adapters_with_preference(adapters, is_usable, None)
}

/// 筛选当前可用的虚拟显示器候选适配器，优先将命中 `preferred_selector` 的驱动置顶。
pub fn rank_usable_virtual_adapters_with_preference(
    adapters: &[DisplayAdapterInfo],
    mut is_usable: impl FnMut(&DisplayAdapterInfo) -> bool,
    preferred_selector: Option<&str>,
) -> Vec<(usize, DisplayAdapterInfo)> {
    let pref = normalize_preferred_selector(preferred_selector);
    let mut candidates: Vec<(usize, VirtualDisplayDriverKind, DisplayAdapterInfo)> = adapters
        .iter()
        .enumerate()
        .filter_map(|(idx, a)| {
            if a.mirroring_driver || !is_usable(a) {
                return None;
            }
            let kind = a
                .detected_virtual_driver
                .or_else(|| classify_virtual_driver(&a.device_string, &a.device_id))?;
            Some((
                idx,
                kind,
                DisplayAdapterInfo {
                    detected_virtual_driver: Some(kind),
                    ..a.clone()
                },
            ))
        })
        .collect();
    candidates.sort_by_key(|(_, kind, a)| {
        (
            u8::from(pref.is_some_and(|s| !kind.matches_selector(s))),
            kind.priority_rank(),
            !a.active,
            a.device_name.to_ascii_lowercase(),
        )
    });
    candidates.into_iter().map(|(i, _, a)| (i, a)).collect()
}

/// 从当前在线显示适配器列表中挑选刚完成插屏握手的未认领虚拟显示适配器。
pub fn pick_plugged_virtual_adapter(
    adapters: &[DisplayAdapterInfo],
    is_usable: impl FnMut(&DisplayAdapterInfo) -> bool,
    previously_claimed: &[String],
    preferred_selector: Option<&str>,
    allow_fallback: bool,
) -> Option<DisplayAdapterInfo> {
    let pref = normalize_preferred_selector(preferred_selector);
    let mut unclaimed = rank_usable_virtual_adapters_with_preference(adapters, is_usable, pref)
        .into_iter()
        .map(|(_, item)| item)
        .filter(|item| {
            !previously_claimed
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&item.device_name))
        });
    if let Some(sel) = pref
        && !allow_fallback
    {
        return unclaimed.find(|i| {
            i.detected_virtual_driver
                .is_some_and(|k| k.matches_selector(sel))
        });
    }
    unclaimed.next()
}

/// 将 Win32 `ChangeDisplaySettingsExW` 返回的 `DISP_CHANGE_*` 状态码翻译为可读中文诊断文案。
pub fn format_disp_change_error(code: i32) -> String {
    let desc = match code {
        0 => "显示配置变更成功（DISP_CHANGE_SUCCESSFUL, code=0）",
        1 => "驱动要求重启或尚未插入虚拟监视器（DISP_CHANGE_RESTART, code=1）",
        -1 => "显示驱动拒绝了该显示配置变更（DISP_CHANGE_FAILED, code=-1）",
        -2 => "不支持该分辨率或刷新率（DISP_CHANGE_BADMODE, code=-2）",
        -3 => "无法将显示配置写入系统注册表（DISP_CHANGE_NOTUPDATED, code=-3）",
        -4 => "显示配置标志组合无效（DISP_CHANGE_BADFLAGS, code=-4）",
        -5 => "显示配置参数无效（DISP_CHANGE_BADPARAM, code=-5）",
        -6 => "系统 DualView 状态阻止了本次显示配置变更（DISP_CHANGE_BADDUALVIEW, code=-6）",
        other => return format!("未知 Windows 显示配置错误（DISP_CHANGE code={other}）"),
    };
    desc.to_owned()
}
