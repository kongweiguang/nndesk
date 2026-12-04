//! 远程会话显示器页签与控制中心标题纯函数格式化：消费 EDID `model_name`、Win32 设备名清洗、
//! 超级屏与多槽位扩展虚拟屏序号命名。
//!
//! @author kongweiguang

use nndesk_application::DisplayDescriptor;

/// 拓扑未下发前提供基础主屏占位标签；拓扑到达后按真实显示器清单渲染。
pub fn effective_display_tabs(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    if !displays.is_empty() {
        return displays.to_vec();
    }
    vec![DisplayDescriptor::default()]
}

/// 按多屏上下文生成页签标题：
/// - 超级屏：`超级屏`
/// - 扩展虚拟屏：`虚拟屏 1`、`虚拟屏 2`…
/// - 物理屏：含 EDID 型号时展示 `显示屏 1 (Q27G2G3R4B)`，无型号时展示 `显示屏 1`。
pub fn format_display_tab_title(
    display: &DisplayDescriptor,
    list_index: usize,
    virtual_ordinal: usize,
    is_super_screen: bool,
) -> String {
    if is_super_screen {
        return "超级屏".to_owned();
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

/// 格式化单块显示器友好标签：虚拟屏默认返回`超级屏`，Win32 内核路径 `\\.\DISPLAY<N>` 及通用占位名
///（`显示器` / `显示器 N` / `显示屏 N` / `Display N` / `Monitor N`）统一归一化为 `显示屏 <N>`，
/// 若协议上报真实 EDID `model_name` 或名称尾部附带型号则拼接为 `显示屏 <N> (<型号>)`。
pub fn display_tab_label(display: &DisplayDescriptor) -> String {
    if display.is_virtual {
        if let Some(rest) = display.name.trim().strip_prefix("虚拟屏") {
            let suffix = rest.trim();
            if !suffix.is_empty() {
                return format!("虚拟屏 {suffix}");
            }
        }
        return "超级屏".to_owned();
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
