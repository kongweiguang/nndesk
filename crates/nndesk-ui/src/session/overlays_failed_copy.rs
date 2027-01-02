//! 失败/接管冲突卡片诊断文案拼接（自 `overlays_failed.rs` 拆离）。
//!
//! @author kongweiguang

use nndesk_application::{SessionTakeoverConflict, strip_redundant_media_error_prefix};
use super::overlays::failed::build_takeover_conflict_presentation;

/// 构造用于一键复制的结构化连接失败诊断信息（方便用户直接粘贴反馈或排障）。
pub fn build_failed_card_copy_text(title: &str, device_name: &str, raw_reason: &str) -> String {
    let clean = strip_redundant_media_error_prefix(raw_reason);
    let detail = if clean.is_empty() {
        raw_reason.trim()
    } else {
        clean
    };
    crate::i18n::tf(
        "session.overlays.failed_copy_template",
        &[
            ("title", title),
            ("device", device_name),
            ("detail", detail),
        ],
    )
}

/// 剥离应用层封装冲突/权限错误时附加的统一前缀，避免复制详情把同一句原因带前缀再重复拼一遍。
fn strip_conflict_wrapper_prefix(raw: &str) -> &str {
    let mut current = strip_redundant_media_error_prefix(raw).trim();
    const PREFIXES: &[&str] = &["资源冲突：", "资源冲突:", "权限受限：", "权限受限:"];
    while let Some(rest) = PREFIXES.iter().find_map(|p| current.strip_prefix(p)) {
        current = rest.trim();
    }
    current
}

/// 构造接管冲突卡片的一键复制诊断文本：复用 `failed_copy_template` 输出可读冲突主文（含占用设备与策略结论，
/// 不裸露协议内部 `SessionConflict` 变体），当 `raw_reason` 剥离封装前缀后仍携带不重复的可读诊断时附在末行。
pub fn build_takeover_conflict_copy_text(
    title: &str,
    device_name: &str,
    conflict: &SessionTakeoverConflict,
    raw_reason: &str,
) -> String {
    let summary = build_takeover_conflict_presentation(conflict).summary;
    let clean_raw = strip_conflict_wrapper_prefix(raw_reason);
    let detail = if !clean_raw.is_empty()
        && !clean_raw.contains("SessionConflict")
        && !summary.contains(clean_raw)
    {
        format!("{summary}\n{clean_raw}")
    } else {
        summary
    };
    crate::i18n::tf(
        "session.overlays.failed_copy_template",
        &[
            ("title", title),
            ("device", device_name),
            ("detail", &detail),
        ],
    )
}

