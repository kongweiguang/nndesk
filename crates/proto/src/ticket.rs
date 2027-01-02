//! 分享票据（`nnd1:`）与统一连接 URI（`nndesk://`）编解码契约。
//!
//! 设计原因：桌面端、移动端、Web 端与服务端需要以完全一致的格式解析去中心化协助票据与深链接，
//! 此前编解码逻辑散落在 `application::directory::device_service` 与 `transport::ticket_addr` 中。
//! 本模块收口为纯内存、零 I/O、兼容既有 `nnd1:<base64url-json>` 线缆格式的实现，并强制长度上限防 OOM。
//!
//! @author kongweiguang

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::domain::{DeviceOs, EndpointIdentity};

/// NNDesk 去中心化协助分享票据文本前缀（与现网 100% 兼容）。
pub const SHARE_TICKET_PREFIX: &str = "nnd1:";
/// NNDesk 跨平台深链接 URI Scheme。
pub const NNDESK_URI_SCHEME: &str = "nndesk://";
/// 票据/URI 原始输入安全长度上限（8 KiB），防止畸形粘贴文本触发大内存分配。
pub const MAX_TICKET_ENCODED_BYTES: usize = 8 * 1024;
/// 单个票据内允许携带的最大直连候选地址数。
pub const MAX_TICKET_DIRECT_ADDRS: usize = 32;

/// 票据与 URI 编解码错误。
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum TicketError {
    /// 文本长度超出安全上限。
    #[error("分享票据/URI 超出上限 {max} 字节，实际 {actual} 字节")]
    TooLong { max: usize, actual: usize },
    /// 缺少合法前缀。
    #[error("不支持的票据或 URI 前缀：{reason}")]
    InvalidPrefix { reason: String },
    /// Base64URL 解码失败。
    #[error("分享票据 Base64 格式错误：{0}")]
    InvalidBase64(String),
    /// JSON 结构解析失败。
    #[error("分享票据内容无效：{0}")]
    InvalidJson(String),
    /// 内嵌节点标识或直连地址列表不满足领域约束。
    #[error("分享票据字段不合法：{0}")]
    InvalidField(String),
}

/// 与 `application::ports::transport::PeerAddress` JSON 布局完全一致的纯协议地址结构。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TicketPeerAddress {
    pub endpoint_id: EndpointIdentity,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    #[serde(default)]
    pub relay_url: Option<String>,
}

/// 可复制粘贴的去中心化远程协助票据（JSON 字段名与顺序与现网 `nnd1:` 严格一致）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShareTicket {
    pub address: TicketPeerAddress,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub os: Option<DeviceOs>,
}

impl ShareTicket {
    /// 校验内嵌 `EndpointIdentity` 与直连候选数量上限。
    pub fn validate(&self) -> Result<(), TicketError> {
        EndpointIdentity::parse(self.address.endpoint_id.as_str())
            .map_err(|err| TicketError::InvalidField(err.to_string()))?;
        if self.address.direct_addrs.len() > MAX_TICKET_DIRECT_ADDRS {
            return Err(TicketError::InvalidField(format!(
                "直连候选地址过多：上限 {MAX_TICKET_DIRECT_ADDRS}，实际 {}",
                self.address.direct_addrs.len()
            )));
        }
        Ok(())
    }

    /// 编码为紧凑 URL-safe `nnd1:<base64url>` 字符串（与现网完全兼容）。
    pub fn encode(&self) -> Result<String, TicketError> {
        self.validate()?;
        let json =
            serde_json::to_vec(self).map_err(|err| TicketError::InvalidJson(err.to_string()))?;
        let encoded = format!("{SHARE_TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(json));
        if encoded.len() > MAX_TICKET_ENCODED_BYTES {
            return Err(TicketError::TooLong {
                max: MAX_TICKET_ENCODED_BYTES,
                actual: encoded.len(),
            });
        }
        Ok(encoded)
    }

    /// 解析 `nnd1:<base64url>` 分享票据并重新执行领域校验。
    pub fn decode(raw: &str) -> Result<Self, TicketError> {
        let trimmed = raw.trim();
        if trimmed.len() > MAX_TICKET_ENCODED_BYTES {
            return Err(TicketError::TooLong {
                max: MAX_TICKET_ENCODED_BYTES,
                actual: trimmed.len(),
            });
        }
        let Some(encoded) = trimmed.strip_prefix(SHARE_TICKET_PREFIX) else {
            return Err(TicketError::InvalidPrefix {
                reason: "分享票据必须以 nnd1: 开头".to_owned(),
            });
        };
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|err| TicketError::InvalidBase64(err.to_string()))?;
        let ticket: Self = serde_json::from_slice(&bytes)
            .map_err(|err| TicketError::InvalidJson(err.to_string()))?;
        ticket.validate()?;
        Ok(ticket)
    }
}

/// 解析后的连接目标（支持 `nnd1:` 票据、`nndesk://connect/...` 深链接或裸 `EndpointIdentity`）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConnectTarget {
    /// 完整分享票据（含直连候选与可选中继 URL）。
    Ticket(ShareTicket),
    /// 仅携带对端节点标识的直连目标。
    Endpoint(EndpointIdentity),
}

/// 解析用户粘贴的票据、深链接或裸节点 ID。
///
/// 支持形式：
/// - `nnd1:<base64url>`
/// - `nndesk://connect/<nnd1-ticket-or-endpoint-id>`
/// - 裸 `EndpointIdentity`（64 位小写十六进制公钥）
pub fn parse_connect_uri(raw: &str) -> Result<ConnectTarget, TicketError> {
    let trimmed = raw.trim();
    if trimmed.len() > MAX_TICKET_ENCODED_BYTES {
        return Err(TicketError::TooLong {
            max: MAX_TICKET_ENCODED_BYTES,
            actual: trimmed.len(),
        });
    }
    if trimmed.starts_with(SHARE_TICKET_PREFIX) {
        return Ok(ConnectTarget::Ticket(ShareTicket::decode(trimmed)?));
    }
    if let Some(rest) = trimmed.strip_prefix(NNDESK_URI_SCHEME) {
        let Some(target) = rest.strip_prefix("connect/") else {
            return Err(TicketError::InvalidPrefix {
                reason: "仅支持 nndesk://connect/ 深链接".to_owned(),
            });
        };
        let target = target.split('?').next().unwrap_or(target).trim();
        if target.starts_with(SHARE_TICKET_PREFIX) {
            return Ok(ConnectTarget::Ticket(ShareTicket::decode(target)?));
        }
        let id = EndpointIdentity::parse(target)
            .map_err(|err| TicketError::InvalidField(err.to_string()))?;
        return Ok(ConnectTarget::Endpoint(id));
    }
    let id = EndpointIdentity::parse(trimmed)
        .map_err(|err| TicketError::InvalidField(err.to_string()))?;
    Ok(ConnectTarget::Endpoint(id))
}

/// 将连接目标格式化为标准 `nndesk://connect/...` 深链接 URI。
pub fn format_connect_uri(target: &ConnectTarget) -> Result<String, TicketError> {
    let body = match target {
        ConnectTarget::Ticket(ticket) => ticket.encode()?,
        ConnectTarget::Endpoint(id) => id.as_str().to_owned(),
    };
    let uri = format!("{NNDESK_URI_SCHEME}connect/{body}");
    if uri.len() > MAX_TICKET_ENCODED_BYTES {
        return Err(TicketError::TooLong {
            max: MAX_TICKET_ENCODED_BYTES,
            actual: uri.len(),
        });
    }
    Ok(uri)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_id() -> EndpointIdentity {
        EndpointIdentity::parse("a".repeat(64)).unwrap_or_else(|_| unreachable!())
    }

    #[test]
    fn share_ticket_roundtrips_json_wire_format() {
        let ticket = ShareTicket {
            address: TicketPeerAddress {
                endpoint_id: sample_id(),
                direct_addrs: vec!["192.168.1.10:4433".to_owned()],
                relay_url: Some("https://relay.example.com/".to_owned()),
            },
            device_name: Some("Office-PC".to_owned()),
            os: Some(DeviceOs::Windows),
        };
        let encoded = ticket.encode().unwrap_or_else(|_| unreachable!());
        assert!(encoded.starts_with(SHARE_TICKET_PREFIX));
        let decoded = ShareTicket::decode(&encoded).unwrap_or_else(|_| unreachable!());
        assert_eq!(decoded, ticket);

        let uri = format_connect_uri(&ConnectTarget::Ticket(ticket.clone()))
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(
            parse_connect_uri(&uri).unwrap_or_else(|_| unreachable!()),
            ConnectTarget::Ticket(ticket)
        );
    }

    #[test]
    fn rejects_invalid_prefixes_and_oversized_inputs() {
        assert!(matches!(
            ShareTicket::decode("http://bad"),
            Err(TicketError::InvalidPrefix { .. })
        ));
        let huge = format!(
            "{SHARE_TICKET_PREFIX}{}",
            "A".repeat(MAX_TICKET_ENCODED_BYTES)
        );
        assert!(matches!(
            ShareTicket::decode(&huge),
            Err(TicketError::TooLong { .. })
        ));
    }
}
