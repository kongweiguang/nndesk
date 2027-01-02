//! 端口映射冲突检测与反馈文案纯规则（自 `port_forward_submit.rs` 拆离）。
//!
//! @author kongweiguang

use crate::bridge::{SessionCommandBridge, UiAppBridge};
use crate::{
    bridge::PortForwardRuleView,
    console::NoticeKind,
};

/// 本地监听端口可用性评估结果：若存在特权端口受限或已占用冲突，返回可读原因与推荐空闲端口。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalPortConflictAdvice {
    pub reason: String,
    pub recommended_port: u16,
}

/// 评估本地监听端口冲突与特权限制的通用纯函数（供主控台与远控会话窗弹框共享单一逻辑源）。
pub fn evaluate_port_conflict_with(
    raw_local_port: &str,
    mut is_available: impl FnMut(u16) -> bool,
    mut recommend: impl FnMut(u16) -> u16,
) -> Option<LocalPortConflictAdvice> {
    let trimmed = raw_local_port.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(port) = trimmed.parse::<u16>() else {
        return None;
    };
    if port == 0 {
        return Some(LocalPortConflictAdvice {
            reason: crate::i18n::t("console.port_forward.err_port_zero_entry").to_owned(),
            recommended_port: recommend(18080),
        });
    }
    if port < 1024 {
        let rec = recommend(port.saturating_add(10_000));
        return Some(LocalPortConflictAdvice {
            reason: crate::i18n::tf(
                "console.port_forward.err_port_privileged",
                &[("port", &port.to_string())],
            ),
            recommended_port: rec,
        });
    }
    if !is_available(port) {
        let rec = recommend(port.saturating_add(1));
        return Some(LocalPortConflictAdvice {
            reason: crate::i18n::tf(
                "console.port_forward.err_port_occupied",
                &[("port", &port.to_string())],
            ),
            recommended_port: rec,
        });
    }
    None
}

/// 评估主控台桥接下本地监听端口字符串是否存在特权受限或占用冲突，并给出智能推荐端口。
pub fn evaluate_local_port_conflict(
    raw_local_port: &str,
    bridge: &dyn UiAppBridge,
) -> Option<LocalPortConflictAdvice> {
    evaluate_port_conflict_with(
        raw_local_port,
        |p| bridge.is_local_port_available(p),
        |p| bridge.recommend_available_local_port(p),
    )
}

/// 评估远控会话桥接下本地监听端口字符串是否存在特权受限或占用冲突，并给出智能推荐端口。
pub fn evaluate_session_port_conflict(
    raw_local_port: &str,
    bridge: &dyn SessionCommandBridge,
) -> Option<LocalPortConflictAdvice> {
    evaluate_port_conflict_with(
        raw_local_port,
        |p| bridge.is_local_port_available(p),
        |p| bridge.recommend_available_local_port(p),
    )
}


/// 根据新建端口映射规则是否已实际绑定本地监听地址生成诚实反馈等级与文案：
/// - `active_local_addr.is_some()` 且 `rule.enabled`：`Success` 报告真实监听地址；
/// - 尚未建链保存为停止态：`Info` 明确告知规则已持久化保存、连接后可开启监听，绝不伪造成功监听提示。
pub fn resolve_port_forward_add_feedback(created: &PortForwardRuleView) -> (NoticeKind, String) {
    if created.rule.enabled
        && let Some(addr) = created.active_local_addr.as_deref()
    {
        return (
            NoticeKind::Success,
            crate::i18n::tf(
                "console.port_forward.started_notice",
                &[
                    ("addr", addr),
                    ("host", &created.rule.target_host),
                    ("port", &created.rule.target_port.to_string()),
                ],
            ),
        );
    }
    (
        NoticeKind::Info,
        crate::i18n::t("console.port_forward.saved_unconnected_notice").to_owned(),
    )
}

/// 根据切换端口映射规则开关后的真实运行状态生成诚实反馈等级与文案。
pub fn resolve_port_forward_toggle_feedback(
    updated: &PortForwardRuleView,
    requested_enabled: bool,
) -> (NoticeKind, String) {
    if !requested_enabled {
        return (
            NoticeKind::Info,
            crate::i18n::t("console.port_forward.stopped_notice").to_owned(),
        );
    }
    if updated.rule.enabled
        && let Some(addr) = updated.active_local_addr.as_deref()
    {
        return (
            NoticeKind::Success,
            crate::i18n::tf(
                "console.port_forward.started_notice",
                &[
                    ("addr", addr),
                    ("host", &updated.rule.target_host),
                    ("port", &updated.rule.target_port.to_string()),
                ],
            ),
        );
    }
    (
        NoticeKind::Info,
        crate::i18n::t("console.port_forward.cannot_start_unconnected").to_owned(),
    )
}

