//! MttVDD `vdd_settings.xml` 纯文本校验与补丁转换（不执行文件 I/O）。
//!
//! 设计约束：
//! - 仅替换唯一的 `vdd_settings/monitors/count` 数值，保留模板注释、缩进、换行、GPU/EDID 与其它配置；
//! - 始终把 `1920x1080@60Hz` 置于 `<resolutions>` 首位并清除后续重复项；
//! - 客户端请求的自定义模式不在既有模板中时，按原模板缩进/换行最小化插入，并对 `<resolutions>`
//!   执行去重与安全条数上限（`MTT_VDD_MAX_RESOLUTIONS`）尾部裁剪，防止 MttVDD 模式表膨胀触发 `WUDFHost` 堆损坏崩溃；
//! - 所有转换输入与输出均限制在 1 MiB 内，畸形/重复结构节点显式拒绝。
//!
//! @author kongweiguang

mod resolutions;

use roxmltree::{Document, Node};

use crate::error::InfraError;
pub use resolutions::ensure_mtt_vdd_default_resolution_head;
use resolutions::{
    dedup_and_cap_resolutions_transform, ensure_default_resolution_head_transform,
    merge_requested_resolution_transform,
};

/// 受支持 MttVDD 配置文件的最大字节数（1 MiB），拒绝异常膨胀或恶意文件。
pub const MTT_VDD_MAX_XML_BYTES: u64 = 1024 * 1024;

/// MttVDD 事务恢复日志（JSON 内嵌旧 XML 原文）的独立上限：2 倍 XML 上限 + 64 KiB 元数据余量。
pub const MTT_VDD_RECOVERY_MAX_BYTES: u64 = 2 * MTT_VDD_MAX_XML_BYTES + 64 * 1024;

/// `<resolutions>` 允许保留的最大分辨率条目数。
///
/// 设计原因：MttVDD `26.12.3` 在 `<resolutions>` 随移动端/折叠屏自定义模式无限追加膨胀（如 26+ 条叠加
/// 全局高刷列表）后会触发 `WUDFHost.exe` `0xc0000374` 堆损坏崩溃；限制在 16 条以内既完整覆盖内置预设与
/// 常用自定义模式，又将驱动模式表控制在安全预算内。
pub const MTT_VDD_MAX_RESOLUTIONS: usize = 16;

/// 剥离 UTF-8 BOM 并返回解析输入与原始字符串中的字节偏移。
pub(super) fn split_bom(xml: &str) -> (&str, usize) {
    match xml.strip_prefix('\u{feff}') {
        Some(rest) => (rest, '\u{feff}'.len_utf8()),
        None => (xml, 0),
    }
}

/// 解析 XML 文档并把解析错误转换为统一配置损坏错误。
pub(super) fn invalid_xml(reason: impl Into<String>) -> InfraError {
    InfraError::invalid_input("vdd_settings_xml", reason)
}

/// 检查元素是否为指定本地名（忽略 XML 命名空间前缀差异，MttVDD 无命名空间）。
pub(super) fn element_named<'a, 'input>(node: Node<'a, 'input>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

/// 校验解析后的 XML 大小不超过 XML 上限。
pub(super) fn ensure_xml_within_limit(xml: &str) -> Result<(), InfraError> {
    if xml.len() as u64 > MTT_VDD_MAX_XML_BYTES {
        return Err(invalid_xml(format!(
            "vdd_settings.xml 超过 1 MiB 上限（{} 字节）",
            xml.len()
        )));
    }
    Ok(())
}

/// 查找唯一的 `vdd_settings/monitors/count` 文本节点，返回原始文本范围与该文本切片。
fn locate_unique_count_text<'a>(
    doc: &'a Document<'a>,
    parse_input: &'a str,
) -> Result<(std::ops::Range<usize>, &'a str), InfraError> {
    let root = doc.root_element();
    if root.tag_name().name() != "vdd_settings" {
        return Err(invalid_xml("根节点必须是 <vdd_settings>"));
    }
    let monitor_nodes: Vec<Node<'a, 'a>> = root
        .children()
        .filter(|node| element_named(*node, "monitors"))
        .collect();
    if monitor_nodes.len() != 1 {
        return Err(invalid_xml(format!(
            "<vdd_settings> 必须且只能包含一个 <monitors>（实际 {} 个）",
            monitor_nodes.len()
        )));
    }
    let counts: Vec<Node<'a, 'a>> = monitor_nodes[0]
        .children()
        .filter(|node| element_named(*node, "count"))
        .collect();
    if counts.len() != 1 {
        return Err(invalid_xml(format!(
            "<vdd_settings>/<monitors> 必须且只能包含一个 <count>（实际 {} 个）",
            counts.len()
        )));
    }
    let count = counts[0];
    if count.children().any(|child| child.is_element()) {
        return Err(invalid_xml("<count> 内不能包含子元素"));
    }
    let texts: Vec<Node<'a, 'a>> = count.children().filter(|n| n.is_text()).collect();
    if texts.len() != 1 {
        return Err(invalid_xml("<count> 必须包含唯一文本数值"));
    }
    let range = texts[0].range();
    let raw = &parse_input[range.clone()];
    let value = raw.trim();
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_xml("<count> 必须是非负十进制整数"));
    }
    let parsed = value
        .parse::<u32>()
        .map_err(|_| invalid_xml("<count> 数值溢出"))?;
    if parsed > u32::from(u8::MAX) {
        return Err(invalid_xml("<count> 数值超出受支持范围"));
    }
    Ok((range, raw))
}

/// 从 XML 文本解析当前 `monitors/count`，同时验证 XML 结构与唯一 count 约束。
pub fn parse_mtt_vdd_settings_count(xml: &str) -> Result<u8, InfraError> {
    let (parse_input, _) = split_bom(xml);
    let doc = Document::parse(parse_input).map_err(|err| invalid_xml(err.to_string()))?;
    let (_, raw) = locate_unique_count_text(&doc, parse_input)?;
    raw.trim()
        .parse::<u16>()
        .ok()
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| invalid_xml("<count> 数值超出受支持范围"))
}

/// 解析单个 `<resolution>` 三元组 `(width, height, refresh_rate)`；字段缺失或非数字返回 `None`。
pub(super) fn parse_resolution_node(node: Node<'_, '_>) -> Option<(u32, u32, u16)> {
    let field = |name: &str| -> Option<&str> {
        node.children()
            .find(|child| element_named(*child, name))?
            .children()
            .find(|child| child.is_text())?
            .text()
            .map(str::trim)
    };
    let width = field("width")?.parse::<u32>().ok()?;
    let height = field("height")?.parse::<u32>().ok()?;
    let hz = field("refresh_rate")?.parse::<u16>().ok()?;
    Some((width, height, hz))
}

/// 生成给定模式的分辨率块（按给定缩进与换行风格）。
pub(super) fn resolution_block(indent: &str, nl: &str, mode: (u32, u32, u16)) -> String {
    let (width, height, hz) = mode;
    format!(
        "{indent}<resolution>{nl}{indent}  <width>{width}</width>{nl}{indent}  <height>{height}</height>{nl}{indent}  <refresh_rate>{hz}</refresh_rate>{nl}{indent}</resolution>"
    )
}

/// 把独占一行的元素范围扩展为完整行删除范围 `[line_start, line_end_including_newline)`；
/// 若该元素与同一行上的其它节点共享行（行首前导非纯空白或行尾存在同行内容），则仅返回元素自身范围 `range`，
/// 确保删除后既不粘连下一行也不误剥同行兄弟节点的缩进。
pub(super) fn full_line_removal_range(
    bytes: &[u8],
    range: std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    let line_start = bytes[..range.start]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |idx| idx + 1);
    let leading_only_ws = bytes[line_start..range.start]
        .iter()
        .all(|&byte| matches!(byte, b' ' | b'\t'));
    let mut end = range.end;
    while end < bytes.len() && matches!(bytes[end], b' ' | b'\t') {
        end += 1;
    }
    let trailing_at_eol = if bytes[end..].starts_with(b"\r\n") {
        end += 2;
        true
    } else if bytes[end..].starts_with(b"\n") {
        end += 1;
        true
    } else {
        end == bytes.len()
    };
    if leading_only_ws && trailing_at_eol {
        line_start..end
    } else {
        range
    }
}

/// 应用互不重叠的文本编辑（按起始偏移降序，避免偏移漂移）；重叠范围显式断言拒绝。
pub(super) fn apply_text_edits(
    xml: &str,
    mut edits: Vec<(std::ops::Range<usize>, String)>,
) -> String {
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut next_end = xml.len();
    for (range, _) in &edits {
        assert!(
            range.start <= range.end && range.end <= next_end,
            "文本编辑范围越界或重叠：{range:?}（下一上界 {next_end}，文档长度 {}）",
            xml.len()
        );
        next_end = range.start;
    }
    let mut result = xml.to_owned();
    for (range, replacement) in edits {
        result.replace_range(range, &replacement);
    }
    result
}

/// 读取指定字节位置所在行的纯空白缩进前缀。
pub(super) fn line_indent_at(xml: &str, position: usize) -> Option<String> {
    let line_start = xml[..position].rfind('\n').map_or(0, |idx| idx + 1);
    let prefix = &xml[line_start..position];
    (!prefix.is_empty() && prefix.bytes().all(|b| matches!(b, b' ' | b'\t')))
        .then(|| prefix.to_owned())
}

/// 查找唯一的 `<resolutions>` 子元素；超过一个视为畸形配置。
pub(super) fn unique_resolutions_node<'a, 'input>(
    root: Node<'a, 'input>,
) -> Result<Option<Node<'a, 'input>>, InfraError> {
    let nodes: Vec<Node<'a, 'input>> = root
        .children()
        .filter(|node| element_named(*node, "resolutions"))
        .collect();
    if nodes.len() > 1 {
        return Err(invalid_xml(format!(
            "<vdd_settings> 最多只能包含一个 <resolutions>（实际 {} 个）",
            nodes.len()
        )));
    }
    Ok(nodes.first().copied())
}

/// 仅修改唯一 `vdd_settings/monitors/count` 数值、把默认分辨率置顶，并按需合并请求的自定义模式与裁剪超限条目，
/// 同时保护 `protected_modes` 中列出的其他活跃槽位模式不被尾部裁剪淘汰。
///
/// 设计原因：所有 MttVDD 虚拟输出共享同一份 `<resolutions>` 列表；若仅受保护条目本身超过
/// `MTT_VDD_MAX_RESOLUTIONS`，保留全部受保护条目是有意取舍，避免已激活的兄弟槽位在 PnP 重启后丢失当前模式。
pub fn patch_mtt_vdd_settings_xml_with_protected_modes(
    xml: &str,
    monitor_count: u8,
    requested_mode: Option<(u32, u32, u16)>,
    protected_modes: &[(u32, u32, u16)],
) -> Result<String, InfraError> {
    ensure_xml_within_limit(xml)?;
    let updated_count = {
        let (parse_input, offset) = split_bom(xml);
        let doc = Document::parse(parse_input).map_err(|err| invalid_xml(err.to_string()))?;
        let (range, raw) = locate_unique_count_text(&doc, parse_input)?;
        let value = raw.trim();
        if value
            .parse::<u32>()
            .map(|v| v > u32::from(u8::MAX))
            .unwrap_or(true)
        {
            return Err(invalid_xml("<count> 数值超出受支持范围"));
        }
        let leading = raw.len() - raw.trim_start().len();
        let start = offset + range.start + leading;
        let end = start + value.len();
        apply_text_edits(xml, vec![(start..end, monitor_count.to_string())])
    };
    ensure_xml_within_limit(&updated_count)?;
    let with_default_head = ensure_default_resolution_head_transform(&updated_count)?;
    let merged = merge_requested_resolution_transform(&with_default_head, requested_mode)?;
    let bounded = dedup_and_cap_resolutions_transform(
        &merged,
        MTT_VDD_MAX_RESOLUTIONS,
        requested_mode,
        protected_modes,
    )?;
    ensure_xml_within_limit(&bounded)?;
    Ok(bounded)
}

/// 仅修改唯一 `vdd_settings/monitors/count` 数值、把默认分辨率置顶，并按需合并请求的自定义模式与裁剪超限条目。
pub fn patch_mtt_vdd_settings_xml_with_mode(
    xml: &str,
    monitor_count: u8,
    requested_mode: Option<(u32, u32, u16)>,
) -> Result<String, InfraError> {
    patch_mtt_vdd_settings_xml_with_protected_modes(xml, monitor_count, requested_mode, &[])
}

/// 仅修改唯一 `vdd_settings/monitors/count` 数值并把默认分辨率置顶，保留模板注释、缩进与所有其它配置。
pub fn patch_mtt_vdd_settings_xml(xml: &str, monitor_count: u8) -> Result<String, InfraError> {
    patch_mtt_vdd_settings_xml_with_mode(xml, monitor_count, None)
}
