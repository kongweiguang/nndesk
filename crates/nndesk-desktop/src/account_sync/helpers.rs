//! 账号会话解码、范围提取与本机网络地址归一化辅助（`account_sync` 子模块）。
//!
//! @author kongweiguang

use nndesk_proto::AccountScope;
use nndesk_session_core::ports::transport::PeerAddress;

use super::StoredAccountSession;

/// 判断 Vault 原始字节是否为显式注销墓碑标记；仅接受固定 state 字符串，避免误判正常会话 JSON。
fn is_logged_out_session_marker(raw: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| {
            value
                .get("state")
                .and_then(|state| state.as_str())
                .map(str::to_owned)
        })
        .is_some_and(|state| state == "logged_out")
}

/// 从已安装的账号会话提取稳定账号范围；缺少用户 ID 时返回 `None`，不猜测账号归属。
pub(super) fn account_scope_from_session(session: &StoredAccountSession) -> Option<AccountScope> {
    let user_id = session.user_id.as_deref()?.trim();
    (!user_id.is_empty()).then(|| AccountScope::new(&session.server_url, user_id))
}

/// 统一解码 Vault 中的账号会话文本，供启动恢复与服务配置移交共用。
/// 空白内容及显式注销墓碑返回 `Ok(None)`；非法 UTF-8 返回错误，调用方不得把它降级成清除或非法 `Set`。
pub(crate) fn decode_stored_account_session_json(raw: &[u8]) -> Result<Option<String>, String> {
    if raw.is_empty() || is_logged_out_session_marker(raw) {
        return Ok(None);
    }
    let text = std::str::from_utf8(raw)
        .map_err(|err| {
            nndesk_ui::i18n::tf(
                "desktop.account.vault_invalid_utf8",
                &[("error", &err.to_string())],
            )
        })?
        .to_owned();
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(text))
}

/// 按运行模式解析本机主机条目应展示的 `(relay_url, direct_addrs)`。
///
/// 设计原因：委派模式下被控身份属于系统服务 `H` 而非桌面主控进程 `V`。
/// - `service_online == Some(true)`：使用 `H` 的归一化网络地址；
/// - `service_online == Some(false)`：返回空地址，防止服务离线时泄漏 `V` 的活跃地址或残留陈旧值；
/// - `service_online == None`（独立模式）：使用桌面进程自身的归一化网络地址。
pub fn resolve_local_self_network_info(
    service_online: Option<bool>,
    service_addr: Option<&PeerAddress>,
    local_addr: Option<&PeerAddress>,
) -> (Option<String>, Vec<String>) {
    match service_online {
        Some(true) => normalize_peer_address_network_info(service_addr),
        Some(false) => (None, Vec::new()),
        None => normalize_peer_address_network_info(local_addr),
    }
}

/// 归一化 `PeerAddress` 中的中继与直连地址：裁剪空白、空串转 `None`、直连地址保序去重。
fn normalize_peer_address_network_info(
    addr: Option<&PeerAddress>,
) -> (Option<String>, Vec<String>) {
    let Some(addr) = addr else {
        return (None, Vec::new());
    };
    let relay_url = addr
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    let mut seen = std::collections::BTreeSet::new();
    let mut direct_addrs = Vec::with_capacity(addr.direct_addrs.len());
    for raw in &addr.direct_addrs {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed) {
            direct_addrs.push(trimmed.to_owned());
        }
    }
    (relay_url, direct_addrs)
}
