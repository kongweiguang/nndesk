//! 多显示器虚拟桌面拓扑缓存、设备身份冲突隔离与归一化坐标精确映射。
//!
//! 设计原因：与输入注入器工厂及光标状态追踪解耦，确保热插拔、分辨率静默回退和
//! 负坐标副屏的绝对坐标换算逻辑集中在单一职责模块中维护。
//!
//! @author kongweiguang

use nndesk_session_core::ports::media::DisplayInfo;

/// 单个显示器在操作系统虚拟桌面坐标系中的矩形区域（支持负坐标左/上扩展屏）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl DesktopRect {
    /// 由 `DisplayInfo` 构造桌面矩形区域。
    pub const fn from_display(info: &DisplayInfo) -> Self {
        Self {
            left: info.x,
            top: info.y,
            width: info.width,
            height: info.height,
        }
    }
}

/// 操作系统整个虚拟桌面边界（对应 Win32 `SM_XVIRTUALSCREEN` / `SM_YVIRTUALSCREEN` / 宽高）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtualDesktopBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// 校验输入注入器缓存的多屏拓扑联合外接矩形是否与操作系统实时虚拟桌面边界完全一致。
///
/// 根因修复：当虚拟显示器（如 MttVDD）发生静默分辨率回退（如 3456×2234 回落至 1920×1080）或用户在
/// 系统设置中修改分辨率时，实时 `GetSystemMetrics(SM_CXVIRTUALSCREEN/SM_CYVIRTUALSCREEN)` 会立即变化，
/// 而注入器缓存的 `DisplayInfo` 若未同步则必然触发本函数返回 `false`，驱动按需无感自愈刷新。
pub fn cached_topology_matches_virtual_desktop(
    displays: &std::collections::HashMap<u16, DesktopRect>,
    vdesk: VirtualDesktopBounds,
) -> bool {
    if displays.is_empty() || vdesk.width == 0 || vdesk.height == 0 {
        return false;
    }
    let mut min_left = i64::MAX;
    let mut min_top = i64::MAX;
    let mut max_right = i64::MIN;
    let mut max_bottom = i64::MIN;
    for rect in displays.values() {
        if rect.width == 0 || rect.height == 0 {
            return false;
        }
        let left = i64::from(rect.left);
        let top = i64::from(rect.top);
        let right = left + i64::from(rect.width);
        let bottom = top + i64::from(rect.height);
        min_left = min_left.min(left);
        min_top = min_top.min(top);
        max_right = max_right.max(right);
        max_bottom = max_bottom.max(bottom);
    }
    min_left == i64::from(vdesk.left)
        && min_top == i64::from(vdesk.top)
        && (max_right - min_left) == i64::from(vdesk.width)
        && (max_bottom - min_top) == i64::from(vdesk.height)
}

/// 结合实时虚拟桌面边界解析目标显示器矩形，防止残留的过大/越界缓存尺寸引发鼠标比例漂移。
///
/// 约束说明：
/// - 诊断快照可能只剩一个已知目标，不能把扩屏后的整个桌面当作该目标；
/// - 若目标屏缓存矩形超出实时 `vdesk` 边界（例如刷新暂未完成时仍持有旧的 3456×2234），
///   按 `vdesk` 交集钳制宽高，杜绝绝对鼠标映射出现 1.8x~2.06x 线性外溢漂移。
pub fn resolve_display_rect_aligned(
    displays: &std::collections::HashMap<u16, DesktopRect>,
    primary_display_id: Option<u16>,
    display_id: u16,
    vdesk: VirtualDesktopBounds,
) -> DesktopRect {
    let vdesk_rect = DesktopRect {
        left: vdesk.left,
        top: vdesk.top,
        width: vdesk.width,
        height: vdesk.height,
    };
    let raw = displays
        .get(&display_id)
        .copied()
        .or_else(|| primary_display_id.and_then(|id| displays.get(&id).copied()));
    let Some(rect) = raw else {
        return vdesk_rect;
    };
    let v_left = i64::from(vdesk.left);
    let v_top = i64::from(vdesk.top);
    let v_right = v_left + i64::from(vdesk.width);
    let v_bottom = v_top + i64::from(vdesk.height);
    let r_left = i64::from(rect.left);
    let r_top = i64::from(rect.top);
    let r_right = r_left + i64::from(rect.width);
    let r_bottom = r_top + i64::from(rect.height);
    if r_left >= v_left && r_top >= v_top && r_right <= v_right && r_bottom <= v_bottom {
        return rect;
    }
    let clamped_left = r_left.clamp(v_left, v_right);
    let clamped_top = r_top.clamp(v_top, v_bottom);
    let clamped_right = r_right.clamp(clamped_left, v_right);
    let clamped_bottom = r_bottom.clamp(clamped_top, v_bottom);
    let clamped_w = (clamped_right - clamped_left) as u32;
    let clamped_h = (clamped_bottom - clamped_top) as u32;
    if clamped_w == 0 || clamped_h == 0 {
        return vdesk_rect;
    }
    DesktopRect {
        left: clamped_left as i32,
        top: clamped_top as i32,
        width: clamped_w,
        height: clamped_h,
    }
}

/// 单个已缓存显示器的稳定设备名与桌面几何，用于按稳定设备身份核对延迟到达的定位输入。
#[derive(Clone, Debug, Eq, PartialEq)]
struct CachedDisplayTarget {
    device_name: String,
    rect: Option<DesktopRect>,
}

/// 面向定位输入的安全显示器拓扑缓存：
/// - 广播快照只更新几何和诊断信息。会话内曾指向多个设备的编号没有可用的输入代际，必须隔离至重连；
/// - 自愈核对（`reconcile_live_displays`）严格按稳定 `device_name` 原地更新既有 `display_id` 的矩形，
///   被拔除的屏幕立即清除矩形，保留设备名以便原屏恢复，同时置位 `needs_resync` 通知上层重新广播拓扑；
/// - 单屏尺寸刷新（`update_target_rect`）可在虚拟桌面总边界不变（如副屏高度缩小）时即时校正该屏坐标；
/// - `resolve_input_target` 在编号缺失或对应设备已消失时返回 `None` 并置位 `needs_resync`，暂停本次定位输入绝不回退主屏。
#[derive(Clone, Debug, Default)]
pub struct DisplayInputTopologyCache {
    targets: std::collections::HashMap<u16, CachedDisplayTarget>,
    published_names: std::collections::HashMap<u16, Option<String>>,
    primary_display_id: Option<u16>,
    pub(super) needs_resync: bool,
}

impl DisplayInputTopologyCache {
    /// 显式切换独占虚拟屏/恢复物理屏后重置历史设备名绑定，避免新屏接管旧 `display_id` 被误判为冲突。
    pub fn reset_and_update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.published_names.clear();
        self.needs_resync = false;
        self.update_displays(displays);
    }

    /// 两条广播路径都在发送前调用。失败、重发和本地发送成功均不能排除旧输入，故冲突记为不可逆的 None。
    pub fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.targets.clear();
        self.primary_display_id = None;
        self.needs_resync |= displays.is_empty();
        for info in &displays {
            let binding = self
                .published_names
                .entry(info.id)
                .or_insert_with(|| Some(info.name.clone()));
            if binding.as_ref().is_some_and(|name| {
                !name.eq_ignore_ascii_case(&info.name) || !unique_display(&displays, info)
            }) {
                *binding = None;
                self.needs_resync = true;
            }
            if info.is_primary {
                self.primary_display_id = Some(info.id);
            }
            self.targets.insert(
                info.id,
                CachedDisplayTarget {
                    device_name: info.name.clone(),
                    rect: Some(DesktopRect::from_display(info)),
                },
            );
        }
        if self.primary_display_id.is_none() {
            self.primary_display_id = self.targets.keys().copied().min();
        }
    }

    /// 实时枚举只能改变已发布设备的可用性，不能增删绑定。短暂漏枚举后仅同名且唯一的原屏可恢复。
    pub fn reconcile_live_displays(&mut self, live_displays: &[DisplayInfo]) {
        self.needs_resync |= live_displays.len() != self.targets.len();
        let mut primary = None;
        for (&old_id, cached) in &mut self.targets {
            let matched = live_displays
                .iter()
                .find(|display| display.name.eq_ignore_ascii_case(&cached.device_name))
                .filter(|display| unique_display(live_displays, display));
            let rect = matched.map(DesktopRect::from_display);
            self.needs_resync |=
                cached.rect != rect || matched.is_none_or(|live| live.id != old_id);
            cached.rect = rect;
            if matched.is_some_and(|live| live.is_primary) {
                primary = Some(old_id);
            }
        }
        self.primary_display_id = primary.or_else(|| {
            self.targets
                .iter()
                .filter_map(|(&id, entry)| entry.rect.map(|_| id))
                .min()
        });
    }

    /// 单屏几何只允许更新在线目标，离线绑定必须经完整的唯一身份核验后才能重新启用。
    pub fn update_target_rect(&mut self, display_id: u16, live_rect: DesktopRect) -> bool {
        let Some(rect) = self
            .targets
            .get_mut(&display_id)
            .and_then(|entry| entry.rect.as_mut())
        else {
            return false;
        };
        if live_rect.width == 0 || live_rect.height == 0 || *rect == live_rect {
            return false;
        }
        *rect = live_rect;
        self.needs_resync = true;
        true
    }

    /// 查询指定 `display_id` 对应的稳定设备名（供单屏快速 `EnumDisplaySettingsExW` 核验使用）。
    pub fn device_name(&self, display_id: u16) -> Option<&str> {
        self.targets
            .get(&display_id)
            .map(|entry| entry.device_name.as_str())
            .filter(|name| !name.trim().is_empty())
    }

    /// 已经发生身份冲突的编号无法通过重复探测恢复，避免每次移动反复发起重同步。
    pub(super) fn ambiguous(&self, display_id: u16) -> bool {
        self.published_names
            .get(&display_id)
            .is_some_and(Option::is_none)
    }

    /// 只返回在线矩形，避免调用方将离线身份记录误作有效几何。
    pub fn display_rect(&self, display_id: u16) -> Option<DesktopRect> {
        self.targets.get(&display_id).and_then(|entry| entry.rect)
    }

    /// 返回当前解析出的主显示器编号。
    pub fn primary_display_id(&self) -> Option<u16> {
        self.primary_display_id
    }

    /// 返回当前是否已标记需要由上层重新枚举并广播最新 `DisplayTopology`。
    pub fn needs_resync(&self) -> bool {
        self.needs_resync
    }

    /// 消费并重置 `needs_resync` 标志。
    pub fn take_needs_resync(&mut self) -> bool {
        std::mem::replace(&mut self.needs_resync, false)
    }

    /// 离线设备仍保留身份，但不能参与联合桌面边界计算。
    pub fn rects_map(&self) -> std::collections::HashMap<u16, DesktopRect> {
        self.targets
            .iter()
            .filter_map(|(&id, entry)| entry.rect.map(|rect| (id, rect)))
            .collect()
    }

    /// 判断当前缓存联合边界是否与实时虚拟桌面一致。
    pub fn matches_virtual_desktop(&self, vdesk: VirtualDesktopBounds) -> bool {
        cached_topology_matches_virtual_desktop(&self.rects_map(), vdesk)
    }

    /// 缓存可能只含在线设备的子集，不能据此推断单屏。矩形越界时等待重新核验，避免裁切改变坐标比例。
    pub fn resolve_input_target(
        &mut self,
        display_id: u16,
        vdesk: VirtualDesktopBounds,
    ) -> Option<DesktopRect> {
        if self.ambiguous(display_id) {
            return None;
        }
        let Some(rect) = self.display_rect(display_id) else {
            self.needs_resync = true;
            return None;
        };
        if rect.width <= 1 || rect.height <= 1 {
            self.needs_resync = true;
            return None;
        }
        let v_left = i64::from(vdesk.left);
        let v_top = i64::from(vdesk.top);
        let v_right = v_left + i64::from(vdesk.width);
        let v_bottom = v_top + i64::from(vdesk.height);
        let r_left = i64::from(rect.left);
        let r_top = i64::from(rect.top);
        let r_right = r_left + i64::from(rect.width);
        let r_bottom = r_top + i64::from(rect.height);
        if r_left >= v_left && r_top >= v_top && r_right <= v_right && r_bottom <= v_bottom {
            return Some(rect);
        }
        self.needs_resync = true;
        None
    }
}

/// 空名、重复名或重复编号均不能用于唯一寻址，禁止依赖枚举顺序选中第一块屏。
fn unique_display(displays: &[DisplayInfo], target: &DisplayInfo) -> bool {
    !target.name.trim().is_empty()
        && displays
            .iter()
            .filter(|display| {
                display.id == target.id || display.name.eq_ignore_ascii_case(&target.name)
            })
            .count()
            == 1
}

/// 将目标显示器内的归一化绝对坐标（`0..=65535`）精确映射到全虚拟桌面绝对坐标（`0..=65535`），
/// 彻底兼容任意多屏排列（包含位于主屏左侧或上方的负坐标显示器）。
pub fn map_normalized_to_virtual_desktop(
    display: DesktopRect,
    virtual_desktop: VirtualDesktopBounds,
    x_norm: u16,
    y_norm: u16,
) -> (i32, i32) {
    if display.width <= 1
        || display.height <= 1
        || virtual_desktop.width <= 1
        || virtual_desktop.height <= 1
    {
        return (i32::from(x_norm), i32::from(y_norm));
    }
    let px = f64::from(display.left)
        + (f64::from(x_norm) / f64::from(u16::MAX)) * f64::from(display.width - 1);
    let py = f64::from(display.top)
        + (f64::from(y_norm) / f64::from(u16::MAX)) * f64::from(display.height - 1);

    let vx = (((px - f64::from(virtual_desktop.left)) * f64::from(u16::MAX))
        / f64::from(virtual_desktop.width - 1))
    .clamp(0.0, f64::from(u16::MAX))
    .round() as i32;
    let vy = (((py - f64::from(virtual_desktop.top)) * f64::from(u16::MAX))
        / f64::from(virtual_desktop.height - 1))
    .clamp(0.0, f64::from(u16::MAX))
    .round() as i32;
    (vx, vy)
}
