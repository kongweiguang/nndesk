//! 远程会话显示器页签与控制中心标题纯函数格式化：消费 EDID `model_name`、Win32 设备名清洗、
//! 独占虚拟屏与多槽位扩展虚拟屏统一序号命名。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use nndesk_application::DisplayDescriptor;

/// 单块显示器的统一命名解析结果（顶栏页签、显示器选择器与控制中心屏幕列表共享同一真值）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedDisplayLabel {
    pub display_id: u16,
    pub title: String,
    pub is_virtual: bool,
    pub is_exclusive_virtual: bool,
    pub physical_ordinal: Option<usize>,
    pub virtual_ordinal: Option<usize>,
}

/// 拓扑未下发前提供基础主屏占位标签；拓扑到达后按真实显示器清单渲染。
pub fn effective_display_tabs(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    if !displays.is_empty() {
        return displays.to_vec();
    }
    vec![DisplayDescriptor::default()]
}

/// 判断给定显示器是否属于独占虚拟屏（兼容新版「独占虚拟屏」与旧版被控端上报的「超级屏」名称）。
pub fn is_exclusive_virtual_display(display: &DisplayDescriptor, physical_count: usize) -> bool {
    display.is_virtual
        && (physical_count == 0
            || display.name.contains("独占虚拟屏")
            || display.name.contains("超级屏"))
}

/// 统一计算全部显示器的物理屏序号、扩展虚拟屏序号与展示标题，
/// 彻底保证顶栏页签、显示器下拉列表与控制中心屏幕列表对同一块物理屏输出 100% 一致的序号与名称。
pub fn resolve_display_labels(displays: &[DisplayDescriptor]) -> Vec<ResolvedDisplayLabel> {
    let physical_count = displays.iter().filter(|d| !d.is_virtual).count();
    let mut physical_ordinal = 0usize;
    let mut virtual_ordinal = 0usize;

    displays
        .iter()
        .map(|display| {
            let (phys_ord, virt_ord, list_index) = if display.is_virtual {
                virtual_ordinal += 1;
                (None, Some(virtual_ordinal), 0)
            } else {
                let idx = physical_ordinal;
                physical_ordinal += 1;
                (Some(idx + 1), None, idx)
            };
            let is_exclusive = is_exclusive_virtual_display(display, physical_count);
            let title =
                format_display_tab_title(display, list_index, virt_ord.unwrap_or(0), is_exclusive);
            ResolvedDisplayLabel {
                display_id: display.id,
                title,
                is_virtual: display.is_virtual,
                is_exclusive_virtual: is_exclusive,
                physical_ordinal: phys_ord,
                virtual_ordinal: virt_ord,
            }
        })
        .collect()
}

/// 按多屏上下文生成页签标题：
/// - 独占虚拟屏：`独占虚拟屏`
/// - 扩展虚拟屏：`虚拟屏 1`、`虚拟屏 2`…
/// - 物理屏：含 EDID 型号时展示 `显示屏 1 (Q27G2G3R4B)`，无型号时展示 `显示屏 1`。
pub fn format_display_tab_title(
    display: &DisplayDescriptor,
    list_index: usize,
    virtual_ordinal: usize,
    is_exclusive_virtual: bool,
) -> String {
    if is_exclusive_virtual {
        return "独占虚拟屏".to_owned();
    }
    if display.is_virtual {
        return format!("虚拟屏 {}", virtual_ordinal.max(1));
    }
    let base = display_tab_label(display);
    if base.starts_with("显示屏 ") {
        return base;
    }
    let num = list_index.saturating_add(1);
    format!("显示屏 {num} ({base})")
}

/// 格式化单块显示器友好标签：虚拟屏默认返回 `独占虚拟屏`，Win32 内核路径 `\\.\DISPLAY<N>` 及通用占位名
/// （`显示器` / `显示器 N` / `显示屏 N` / `Display N` / `Monitor N`）统一归一化为 `显示屏 <N>`，
/// 若协议上报真实 EDID `model_name` 或名称尾部附带型号则拼接为 `显示屏 <N> (<型号>)`。
pub fn display_tab_label(display: &DisplayDescriptor) -> String {
    if display.is_virtual {
        if let Some(rest) = display.name.trim().strip_prefix("虚拟屏") {
            let suffix = rest.trim();
            if !suffix.is_empty() {
                return format!("虚拟屏 {suffix}");
            }
        }
        return "独占虚拟屏".to_owned();
    }
    let edid_model = display
        .model_name
        .as_deref()
        .and_then(extract_clean_model_suffix);
    let trimmed = display.name.trim();
    if let Some((num, tail)) = parse_generic_display_name(trimmed, display.id) {
        if let Some(model) = edid_model.or_else(|| extract_clean_model_suffix(tail)) {
            return format!("显示屏 {num} ({model})");
        }
        return format!("显示屏 {num}");
    }
    edid_model.unwrap_or(trimmed).to_owned()
}

/// 识别空白、Win32 设备路径及中英文通用占位显示器名（`显示器` / `显示器 N` / `显示屏 N` / `Display N` / `Monitor N`），
/// 提取展示序号与可能附带在名称尾部的型号后缀。
fn parse_generic_display_name(trimmed: &str, fallback_id: u16) -> Option<(String, &str)> {
    let fallback_num = || fallback_id.saturating_add(1).to_string();
    if trimmed.is_empty() || is_generic_pnp_placeholder(trimmed) {
        return Some((fallback_num(), ""));
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some(prefix_len) = lower
        .strip_prefix(r"\\.\display")
        .map(|r| trimmed.len() - r.len())
        .or_else(|| {
            lower
                .strip_prefix(r"\\?\display")
                .map(|r| trimmed.len() - r.len())
        })
    {
        let after = trimmed[prefix_len..].trim_start();
        let digits: String = after.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        let num = if digits.is_empty() {
            fallback_num()
        } else {
            digits.clone()
        };
        let tail = after[digits.len()..].trim();
        let clean_tail = if tail.starts_with('\\') { "" } else { tail };
        return Some((num, clean_tail));
    }

    if let Some(rest) = trimmed
        .strip_prefix("显示器")
        .or_else(|| trimmed.strip_prefix("显示屏"))
    {
        return parse_placeholder_ordinal_and_tail(rest, fallback_id);
    }

    for ascii_prefix in ["display", "monitor"] {
        if trimmed.len() >= ascii_prefix.len()
            && trimmed.is_char_boundary(ascii_prefix.len())
            && trimmed[..ascii_prefix.len()].eq_ignore_ascii_case(ascii_prefix)
        {
            return parse_placeholder_ordinal_and_tail(&trimmed[ascii_prefix.len()..], fallback_id);
        }
    }

    None
}

/// 解析通用前缀之后的序号与括号后缀；若紧跟普通字母词根（如 `DisplayPort-1`）则判定为非占位名。
fn parse_placeholder_ordinal_and_tail(rest: &str, fallback_id: u16) -> Option<(String, &str)> {
    if !rest.is_empty()
        && !rest.starts_with(|c: char| {
            c.is_whitespace() || c.is_ascii_digit() || matches!(c, '#' | '-' | '_' | '(' | '（')
        })
    {
        return None;
    }
    let after_sep =
        rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '-' | '_'));
    let digits: String = after_sep
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    let tail = after_sep[digits.len()..].trim();
    if !tail.is_empty() && !tail.starts_with(['(', '（', '-', '·', ':']) {
        return None;
    }
    let num = if digits.is_empty() {
        fallback_id.saturating_add(1).to_string()
    } else {
        digits
    };
    Some((num, tail))
}

/// 判断字符串是否为操作系统通用即插即用监视器占位词。
fn is_generic_pnp_placeholder(raw: &str) -> bool {
    raw.eq_ignore_ascii_case("generic pnp monitor")
        || raw.eq_ignore_ascii_case("generic non-pnp monitor")
        || raw.eq_ignore_ascii_case("default monitor")
        || raw == "通用即插即用监视器"
        || raw == "通用非即插即用监视器"
}

/// 从 EDID 字段或设备名尾部提取干净的真实显示器型号（剔除空括号、通用 PnP 与纯序号占位词）。
fn extract_clean_model_suffix(raw: &str) -> Option<&str> {
    let trimmed = raw
        .trim()
        .trim_start_matches(['-', '·', ':'])
        .trim()
        .trim_start_matches(['(', '（'])
        .trim_end_matches([')', '）'])
        .trim();
    if trimmed.is_empty()
        || is_generic_pnp_placeholder(trimmed)
        || parse_generic_display_name(trimmed, 0).is_some_and(|(_, tail)| tail.is_empty())
    {
        None
    } else {
        Some(trimmed)
    }
}

/// 从扩展虚拟屏友好名中解析 0-based 槽位编号（如 `虚拟屏 2` / `Virtual 2` → `Some(1)`）。
fn parse_virtual_slot_from_name(name: &str) -> Option<u8> {
    let trimmed = name.trim();
    let suffix = trimmed
        .strip_prefix("虚拟屏")
        .or_else(|| {
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("virtual") {
                Some(&trimmed["virtual".len()..])
            } else {
                None
            }
        })?
        .trim_start_matches(|c: char| !c.is_ascii_digit());
    let digits: String = suffix.chars().take_while(|c| c.is_ascii_digit()).collect();
    let one_based = digits.parse::<usize>().ok()?;
    one_based.checked_sub(1).and_then(|s| u8::try_from(s).ok())
}

/// 从 `0..max_virtual_displays` 中查找最小未使用扩展虚拟屏槽位，
/// 彻底根治销毁槽位 0 后再新建虚拟屏撞上既有槽位 1 的碰撞 Bug。
pub fn find_next_available_virtual_slot(
    displays: &[DisplayDescriptor],
    tracked_slots: &[u8],
    max_virtual_displays: usize,
) -> Option<u8> {
    let active_virtual_count = displays.iter().filter(|d| d.is_virtual).count();
    if active_virtual_count >= max_virtual_displays {
        return None;
    }
    let mut used = vec![false; max_virtual_displays];
    for &slot in tracked_slots {
        if let Some(occupied) = used.get_mut(usize::from(slot)) {
            *occupied = true;
        }
    }
    for disp in displays.iter().filter(|d| d.is_virtual) {
        if let Some(slot) = parse_virtual_slot_from_name(&disp.name)
            && let Some(occupied) = used.get_mut(usize::from(slot))
        {
            *occupied = true;
        }
    }
    used.iter()
        .position(|&occupied| !occupied)
        .and_then(|idx| u8::try_from(idx).ok())
}

/// 挂起虚拟屏挂载槽位在收到 `accepted: true` 回执后等待远端拓扑出现新虚拟屏 ID 的最长宽限时长（3 秒）。
///
/// 设计原因：Windows IddCx 驱动创建虚拟屏并经由 DXGI 枚举广播新拓扑可能略晚于 `SystemControlAck` 到达；
/// 保留短窗口以便 `reconcile_virtual_display_slots` 精确绑定 `display_id -> slot`，
/// 若驱动复用既有虚拟屏或未上报新 ID，则到期自动释放，彻底杜绝 UI 永久卡死在「等待上一块虚拟显示器操作确认」。
pub const VIRTUAL_DISPLAY_SLOT_RECONCILE_GRACE: Duration = Duration::from_secs(3);

/// 挂起中的扩展虚拟屏挂载槽位状态：携带发起时间戳与回执确认时间戳，防止无新拓扑 ID 到达时永久死锁。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingAttachVirtualSlot {
    pub slot: u8,
    pub started_at: Instant,
    pub acked_at: Option<Instant>,
}

impl PendingAttachVirtualSlot {
    /// 构造一次新发起的扩展虚拟屏槽位挂载挂起状态。
    pub const fn new(slot: u8, started_at: Instant) -> Self {
        Self {
            slot,
            started_at,
            acked_at: None,
        }
    }

    /// 首次收到 `accepted: true` 回执时记录确认时间，进入有界拓扑对账宽限期（重复回执不顺延截止时间）。
    pub fn mark_acked(&mut self, now: Instant) {
        if self.acked_at.is_none() {
            self.acked_at = Some(now);
        }
    }

    /// 判定挂起槽位是否已超时：已收到回执按 3 秒拓扑对账宽限期计算，未收到回执按 `ack_timeout` 计算。
    pub fn is_expired(&self, now: Instant, ack_timeout: Duration) -> bool {
        if let Some(acked_at) = self.acked_at {
            now.saturating_duration_since(acked_at) >= VIRTUAL_DISPLAY_SLOT_RECONCILE_GRACE
        } else {
            now.saturating_duration_since(self.started_at) >= ack_timeout
        }
    }
}

/// 在收到虚拟显示器相关 `SystemControlAck` 后推进挂起槽位状态：
/// - `virtual_display_accepted == true`：若槽位尚未被前置拓扑绑定，标记 `acked_at = Some(now)` 并返回 `true`（提示调用方启动宽限期定时巡检）；
/// - 其他虚拟屏控制回执（拒绝或 `DetachVirtualDisplay`）：立即清空挂起槽位并返回 `false`。
pub fn on_virtual_display_ack_for_pending_slot(
    pending_attach_virtual_slot: &mut Option<PendingAttachVirtualSlot>,
    virtual_display_accepted: bool,
    now: Instant,
) -> bool {
    if virtual_display_accepted {
        if let Some(pending) = pending_attach_virtual_slot.as_mut() {
            pending.mark_acked(now);
            return true;
        }
        false
    } else {
        *pending_attach_virtual_slot = None;
        false
    }
}

/// 若挂起中的虚拟屏挂载槽位已超过回执等待超时（8 秒）或回执确认后的拓扑对账宽限期（3 秒），
/// 自动清理并返回 `true`，彻底消除 `accepted: true` 但未出现新虚拟屏 ID 时的永久 UI 死锁。
pub fn expire_pending_attach_virtual_slot(
    pending_attach_virtual_slot: &mut Option<PendingAttachVirtualSlot>,
    now: Instant,
    ack_timeout: Duration,
) -> bool {
    if pending_attach_virtual_slot.is_some_and(|pending| pending.is_expired(now, ack_timeout)) {
        *pending_attach_virtual_slot = None;
        true
    } else {
        false
    }
}

/// 依据最新远端显示器拓扑快照回收已移除的虚拟屏槽位，并将新出现的虚拟屏 `display_id` 绑定到在途槽位。
///
/// 设计原因：销毁虚拟屏时不再乐观提前删除 `virtual_display_slots`，统一在远端拓扑确认移除后由本函数回收，
/// 彻底杜绝销毁被拒或超时后槽位映射提前丢失导致下次新建碰撞。
pub fn reconcile_virtual_display_slots(
    displays: &[DisplayDescriptor],
    virtual_display_slots: &mut HashMap<u16, u8>,
    pending_attach_virtual_slot: &mut Option<PendingAttachVirtualSlot>,
) {
    let active_virtual_ids: Vec<u16> = displays
        .iter()
        .filter(|d| d.is_virtual)
        .map(|d| d.id)
        .collect();
    virtual_display_slots.retain(|id, _| active_virtual_ids.contains(id));
    if let Some(pending) = *pending_attach_virtual_slot
        && let Some(&new_id) = active_virtual_ids
            .iter()
            .find(|id| !virtual_display_slots.contains_key(id))
    {
        virtual_display_slots.insert(new_id, pending.slot);
        *pending_attach_virtual_slot = None;
    }
}
