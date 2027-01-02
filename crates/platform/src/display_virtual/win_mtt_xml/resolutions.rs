//! MttVDD `vdd_settings.xml` 的 `<resolutions>` 列表置顶、合并、去重与上限裁剪转换。
//!
//! @author kongweiguang

use std::collections::HashSet;

use roxmltree::{Document, Node};

use super::{
    apply_text_edits, element_named, ensure_xml_within_limit, full_line_removal_range, invalid_xml,
    line_indent_at, parse_resolution_node, resolution_block, split_bom, unique_resolutions_node,
};
use crate::{error::InfraError, platform::win_idd_mtt::MTT_VDD_DEFAULT_RESOLUTION};

/// 纯转换：确保 `<resolutions>` 首项是 `1920x1080@60Hz`，并清除后续重复的默认分辨率条目。
pub(super) fn ensure_default_resolution_head_transform(xml: &str) -> Result<String, InfraError> {
    let (parse_input, offset) = split_bom(xml);
    let doc = Document::parse(parse_input).map_err(|err| invalid_xml(err.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "vdd_settings" {
        return Err(invalid_xml("根节点必须是 <vdd_settings>"));
    }
    let nl = if xml.contains("\r\n") { "\r\n" } else { "\n" };
    let Some(resolutions) = unique_resolutions_node(root)? else {
        let root_range = root.range();
        let close_rel = parse_input[root_range.clone()]
            .rfind("</")
            .ok_or_else(|| invalid_xml("无法定位 </vdd_settings> 结束标签"))?;
        let close_abs = offset + root_range.start + close_rel;
        let close_line_start = xml[..close_abs].rfind('\n').map_or(0, |idx| idx + 1);
        let close_prefix = &xml[close_line_start..close_abs];
        let close_on_own_line = close_line_start > 0
            && close_prefix
                .bytes()
                .all(|byte| matches!(byte, b' ' | b'\t'));
        let outer_indent = if close_on_own_line { close_prefix } else { "" };
        let child_indent = root
            .children()
            .find(|node| node.is_element())
            .and_then(|node| line_indent_at(xml, offset + node.range().start))
            .unwrap_or_else(|| format!("{outer_indent}  "));
        let resolution_indent = format!("{child_indent}  ");
        let block = resolution_block(&resolution_indent, nl, MTT_VDD_DEFAULT_RESOLUTION);
        let resolutions_block =
            format!("{child_indent}<resolutions>{nl}{block}{nl}{child_indent}</resolutions>");
        let (insert_at, snippet) = if close_on_own_line {
            (close_line_start, format!("{resolutions_block}{nl}"))
        } else {
            (
                close_abs,
                format!("{nl}{resolutions_block}{nl}{outer_indent}"),
            )
        };
        return Ok(apply_text_edits(xml, vec![(insert_at..insert_at, snippet)]));
    };

    let res_range = resolutions.range();
    let res_text = &parse_input[res_range.clone()];
    let open_rel_end = res_text
        .find('>')
        .map(|idx| idx + 1)
        .ok_or_else(|| invalid_xml("<resolutions> 开始标签不完整"))?;
    let self_closing = res_text[..open_rel_end].trim_end().ends_with("/>");
    if self_closing {
        let outer_indent =
            line_indent_at(xml, offset + res_range.start).unwrap_or_else(|| "  ".to_owned());
        let block_indent = format!("{outer_indent}  ");
        let block = resolution_block(&block_indent, nl, MTT_VDD_DEFAULT_RESOLUTION);
        let replacement = format!("<resolutions>{nl}{block}{nl}{outer_indent}</resolutions>");
        let result = apply_text_edits(
            xml,
            vec![(
                (offset + res_range.start)..(offset + res_range.end),
                replacement,
            )],
        );
        return Ok(result);
    }

    let resolution_nodes: Vec<Node<'_, '_>> = resolutions
        .children()
        .filter(|node| element_named(*node, "resolution"))
        .collect();
    let first_is_default = resolution_nodes
        .first()
        .is_some_and(|node| parse_resolution_node(*node) == Some(MTT_VDD_DEFAULT_RESOLUTION));

    // 收集需要删除的重复默认分辨率整行范围：首位已是默认时保留首项，否则全部移除后统一插到首位。
    let mut removals = Vec::new();
    for (idx, node) in resolution_nodes.iter().enumerate() {
        if parse_resolution_node(*node) != Some(MTT_VDD_DEFAULT_RESOLUTION) {
            continue;
        }
        if first_is_default && idx == 0 {
            continue;
        }
        let raw_range = (offset + node.range().start)..(offset + node.range().end);
        removals.push((
            full_line_removal_range(xml.as_bytes(), raw_range),
            String::new(),
        ));
    }
    let cleaned = if removals.is_empty() {
        xml.to_owned()
    } else {
        apply_text_edits(xml, removals)
    };
    if first_is_default {
        return Ok(cleaned);
    }

    // 首位不是默认：在清理后的文本中把默认块插入到 <resolutions> 开头。
    let (clean_input, clean_offset) = split_bom(&cleaned);
    let clean_doc = Document::parse(clean_input).map_err(|err| invalid_xml(err.to_string()))?;
    let clean_root = clean_doc.root_element();
    let clean_resolutions = unique_resolutions_node(clean_root)?
        .ok_or_else(|| invalid_xml("清理后丢失 <resolutions> 节点"))?;
    let clean_res_range = clean_resolutions.range();
    let clean_res_text = &clean_input[clean_res_range.clone()];
    let clean_open_end = clean_res_text
        .find('>')
        .map(|idx| idx + 1)
        .ok_or_else(|| invalid_xml("<resolutions> 开始标签不完整"))?;
    let clean_open_abs_end = clean_offset + clean_res_range.start + clean_open_end;
    let clean_nodes: Vec<Node<'_, '_>> = clean_resolutions
        .children()
        .filter(|node| element_named(*node, "resolution"))
        .collect();
    let indent = clean_nodes
        .first()
        .and_then(|node| line_indent_at(&cleaned, clean_offset + node.range().start))
        .unwrap_or_else(|| "    ".to_owned());
    let block = resolution_block(&indent, nl, MTT_VDD_DEFAULT_RESOLUTION);
    let rest = &cleaned[clean_open_abs_end..];
    let (insert_at, insert_text) = if rest.starts_with("\r\n") {
        (clean_open_abs_end + 2, format!("{block}{nl}"))
    } else if rest.starts_with('\n') {
        (clean_open_abs_end + 1, format!("{block}{nl}"))
    } else {
        (clean_open_abs_end, format!("{nl}{block}{nl}"))
    };
    Ok(apply_text_edits(
        &cleaned,
        vec![(insert_at..insert_at, insert_text)],
    ))
}

/// 确保 `<resolutions>` 首项是 `1920x1080@60Hz`，同时保留模板其余内容与格式。
pub fn ensure_mtt_vdd_default_resolution_head(xml: &str) -> Result<String, InfraError> {
    ensure_xml_within_limit(xml)?;
    let result = ensure_default_resolution_head_transform(xml)?;
    ensure_xml_within_limit(&result)?;
    Ok(result)
}

/// 纯转换：若请求的自定义模式不在 `<resolutions>` 中，则在默认首项后按模板缩进/换行最小化插入。
pub(super) fn merge_requested_resolution_transform(
    xml: &str,
    requested_mode: Option<(u32, u32, u16)>,
) -> Result<String, InfraError> {
    let Some(mode) = requested_mode else {
        return Ok(xml.to_owned());
    };
    if mode == MTT_VDD_DEFAULT_RESOLUTION {
        return Ok(xml.to_owned());
    }
    let (parse_input, offset) = split_bom(xml);
    let doc = Document::parse(parse_input).map_err(|err| invalid_xml(err.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "vdd_settings" {
        return Err(invalid_xml("根节点必须是 <vdd_settings>"));
    }
    let Some(resolutions) = unique_resolutions_node(root)? else {
        return Err(invalid_xml("合并自定义分辨率前缺少 <resolutions> 节点"));
    };
    let resolution_nodes: Vec<Node<'_, '_>> = resolutions
        .children()
        .filter(|node| element_named(*node, "resolution"))
        .collect();
    if resolution_nodes
        .iter()
        .any(|node| parse_resolution_node(*node) == Some(mode))
    {
        return Ok(xml.to_owned());
    }
    let nl = if xml.contains("\r\n") { "\r\n" } else { "\n" };
    let indent = resolution_nodes
        .first()
        .and_then(|node| line_indent_at(xml, offset + node.range().start))
        .unwrap_or_else(|| "    ".to_owned());
    let block = resolution_block(&indent, nl, mode);
    let (insert_at, insert_text) = if let Some(first) = resolution_nodes.first() {
        let first_end = offset + first.range().end;
        let after_first = &xml[first_end..];
        if let Some(rel) = after_first.find('\n')
            && after_first[..rel].trim().is_empty()
        {
            (first_end + rel + 1, format!("{block}{nl}"))
        } else {
            let res_range = resolutions.range();
            let res_text = &parse_input[res_range.clone()];
            let close_rel = res_text
                .rfind("</resolutions>")
                .ok_or_else(|| invalid_xml("无法定位 </resolutions> 结束标签"))?;
            let close_abs = offset + res_range.start + close_rel;
            let outer_indent =
                line_indent_at(xml, offset + res_range.start).unwrap_or_else(|| "  ".to_owned());
            (close_abs, format!("{nl}{block}{nl}{outer_indent}"))
        }
    } else {
        let res_range = resolutions.range();
        let res_text = &parse_input[res_range.clone()];
        let open_rel_end = res_text
            .find('>')
            .map(|idx| idx + 1)
            .ok_or_else(|| invalid_xml("<resolutions> 开始标签不完整"))?;
        (
            offset + res_range.start + open_rel_end,
            format!("{nl}{block}{nl}"),
        )
    };
    Ok(apply_text_edits(
        xml,
        vec![(insert_at..insert_at, insert_text)],
    ))
}

/// 纯转换：对 `<resolutions>` 内的 `<resolution>` 条目执行全量去重，并在超出 `max_resolutions` 时
/// 从尾部裁剪旧条目，始终保护首位默认项（`1920x1080@60Hz`）、本次请求的 `requested_mode` 与
/// `protected_modes` 中的其他活跃槽位模式。
///
/// 设计原因：多槽位 MttVDD 共用同一 `vdd_settings.xml`，附加新槽位时必须保护其他已激活槽位
/// 的当前模式以免被尾部裁剪误淘汰；若仅受保护条目本身已超过 `max_resolutions`，全部保留是有意取舍，
/// 优先防止活跃显示器掉线。未超限且无重复项时返回原文本零修改。
pub(super) fn dedup_and_cap_resolutions_transform(
    xml: &str,
    max_resolutions: usize,
    requested_mode: Option<(u32, u32, u16)>,
    protected_modes: &[(u32, u32, u16)],
) -> Result<String, InfraError> {
    let (parse_input, offset) = split_bom(xml);
    let doc = Document::parse(parse_input).map_err(|err| invalid_xml(err.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "vdd_settings" {
        return Err(invalid_xml("根节点必须是 <vdd_settings>"));
    }
    let Some(resolutions) = unique_resolutions_node(root)? else {
        return Ok(xml.to_owned());
    };
    let resolution_nodes: Vec<Node<'_, '_>> = resolutions
        .children()
        .filter(|node| element_named(*node, "resolution"))
        .collect();
    if resolution_nodes.is_empty() {
        return Ok(xml.to_owned());
    }

    let mut seen: HashSet<(u32, u32, u16)> = HashSet::with_capacity(resolution_nodes.len());
    let mut keep = vec![true; resolution_nodes.len()];
    let mut kept_count = 0usize;

    // 第一遍：按首次出现去重，保留合法条目顺序。
    for (idx, node) in resolution_nodes.iter().enumerate() {
        if let Some(mode) = parse_resolution_node(*node)
            && !seen.insert(mode)
        {
            keep[idx] = false;
            continue;
        }
        kept_count += 1;
    }

    // 第二遍：若去重后仍超出上限，从尾部淘汰非保护条目（保护首项默认分辨率、本次请求模式与活跃兄弟槽位模式）。
    if kept_count > max_resolutions {
        let mut protected: HashSet<(u32, u32, u16)> =
            HashSet::with_capacity(protected_modes.len().saturating_add(2));
        protected.insert(MTT_VDD_DEFAULT_RESOLUTION);
        if let Some(mode) = requested_mode {
            protected.insert(mode);
        }
        protected.extend(protected_modes.iter().copied());

        for idx in (0..resolution_nodes.len()).rev() {
            if kept_count <= max_resolutions {
                break;
            }
            if !keep[idx] {
                continue;
            }
            let mode = parse_resolution_node(resolution_nodes[idx]);
            let is_protected = idx == 0 || mode.is_some_and(|item| protected.contains(&item));
            if is_protected {
                continue;
            }
            keep[idx] = false;
            kept_count -= 1;
        }
    }

    let mut removals = Vec::new();
    for (idx, node) in resolution_nodes.iter().enumerate() {
        if keep[idx] {
            continue;
        }
        let raw_range = (offset + node.range().start)..(offset + node.range().end);
        removals.push((
            full_line_removal_range(xml.as_bytes(), raw_range),
            String::new(),
        ));
    }
    if removals.is_empty() {
        return Ok(xml.to_owned());
    }
    Ok(apply_text_edits(xml, removals))
}
