//! 自建服务器强类型错误模型与结构化错误信封解析。
//!
//! 设计原因与约束：
//! - 使用显式 `ServerApiError` 枚举承载 HTTP 状态码、结构化 `code`、重试时间与传输超时类别，
//!   彻底取代上游调用方依赖 `.contains("unauthorized")` / `.contains("not_found")` 的脆弱字符串匹配；
//! - `Display` 保留 `[device_unbound]` 与 `（code）` 兼容格式，保证既有日志与用户文案无破坏；
//! - 严格只依据结构化错误码识别 `RegistrationErrorKind`，不再从自然语言中文子串反推 403 分类。
//!
//! @author kongweiguang

use std::fmt;

use nndesk_proto::{RegistrationError, RegistrationErrorKind};
use reqwest::StatusCode;
use serde::Deserialize;

#[derive(Deserialize)]
struct ApiErrorEnvelope {
    error: ApiErrorDetail,
}

#[derive(Deserialize)]
struct ApiErrorDetail {
    code: String,
    message: String,
    retry_after_secs: Option<u64>,
}

/// 自建服务器 HTTP/TLS/协议客户端强类型错误。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServerApiError {
    /// 服务器基础地址格式无效（构建客户端或发起请求前即拒绝）。
    InvalidUrl(String),
    /// 建连或读写请求超时。
    Timeout(String),
    /// 底层 TLS/DNS/套接字连接或响应体读取失败。
    Transport(String),
    /// 序列化请求体或解析非空 JSON 响应失败（服务端返回畸形载荷）。
    Protocol(String),
    /// 服务端返回非 2xx HTTP 状态，携带尽量解析出的结构化错误码与语义分类。
    Http {
        status: u16,
        code: Option<String>,
        message: String,
        retry_after_secs: Option<u64>,
        registration_kind: Option<RegistrationErrorKind>,
    },
}

impl ServerApiError {
    /// 是否为 `401 Unauthorized` 或结构化 `unauthorized` 鉴权失效（含纯文本代理 401 响应）。
    pub fn is_unauthorized(&self) -> bool {
        match self {
            Self::Http { status, code, .. } => {
                *status == StatusCode::UNAUTHORIZED.as_u16()
                    || code
                        .as_deref()
                        .is_some_and(|c| c.eq_ignore_ascii_case("unauthorized"))
            }
            _ => false,
        }
    }

    /// 是否为 `404 Not Found` 或结构化 `not_found` 资源不存在（含纯文本代理 404 响应）。
    pub fn is_not_found(&self) -> bool {
        match self {
            Self::Http { status, code, .. } => {
                *status == StatusCode::NOT_FOUND.as_u16()
                    || code
                        .as_deref()
                        .is_some_and(|c| c.eq_ignore_ascii_case("not_found"))
            }
            _ => false,
        }
    }

    /// 是否为结构化 `device_unbound` 设备解绑错误。
    pub fn is_device_unbound(&self) -> bool {
        match self {
            Self::Http { code, .. } => code
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("device_unbound")),
            _ => false,
        }
    }

    /// 是否为 `409 Conflict` 或结构化 `conflict` 冲突。
    pub fn is_conflict(&self) -> bool {
        match self {
            Self::Http { status, code, .. } => {
                *status == StatusCode::CONFLICT.as_u16()
                    || code
                        .as_deref()
                        .is_some_and(|c| c.eq_ignore_ascii_case("conflict"))
            }
            _ => false,
        }
    }

    /// 是否为 `400 Bad Request` 或结构化 `invalid_argument`/`invalid_input` 参数错误。
    pub fn is_invalid_argument(&self) -> bool {
        match self {
            Self::Http { status, code, .. } => {
                *status == StatusCode::BAD_REQUEST.as_u16()
                    || code.as_deref().is_some_and(|c| {
                        c.eq_ignore_ascii_case("invalid_argument")
                            || c.eq_ignore_ascii_case("invalid_input")
                    })
            }
            _ => false,
        }
    }

    /// 是否为请求超时（客户端超时或 HTTP `408`/`504`）。
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Timeout(_) => true,
            Self::Http { status, .. } => {
                *status == StatusCode::REQUEST_TIMEOUT.as_u16()
                    || *status == StatusCode::GATEWAY_TIMEOUT.as_u16()
            }
            _ => false,
        }
    }

    /// 转换为账号注册接口专用的 `RegistrationError`，保留稳定分类与重试秒数。
    pub fn registration_error(&self) -> RegistrationError {
        match self {
            Self::Http {
                registration_kind,
                retry_after_secs,
                ..
            } => RegistrationError::new(
                registration_kind.unwrap_or_default(),
                self.to_string(),
                *retry_after_secs,
            ),
            other => RegistrationError::other(other.to_string()),
        }
    }
}

impl fmt::Display for ServerApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg)
            | Self::Timeout(msg)
            | Self::Transport(msg)
            | Self::Protocol(msg) => f.write_str(msg),
            Self::Http {
                code,
                message,
                retry_after_secs,
                registration_kind,
                ..
            } => match code.as_deref() {
                Some(raw_code) if raw_code.eq_ignore_ascii_case("device_unbound") => {
                    if message.contains("[device_unbound]") {
                        f.write_str(message)
                    } else {
                        write!(f, "{message} [device_unbound]")
                    }
                }
                Some(_) if registration_kind.is_some() => f.write_str(message),
                Some(raw_code) => {
                    if let Some(retry) = retry_after_secs {
                        write!(f, "{message}（错误码：{raw_code}，请 {retry} 秒后重试）")
                    } else {
                        write!(f, "{message}（{raw_code}）")
                    }
                }
                None => f.write_str(message),
            },
        }
    }
}

impl std::error::Error for ServerApiError {}

impl From<ServerApiError> for String {
    fn from(err: ServerApiError) -> Self {
        err.to_string()
    }
}

/// 解析非 2xx HTTP 响应为 `ServerApiError`；仅依据结构化 `code` 识别注册错误类别。
pub(super) fn parse_server_error(status: StatusCode, body: &[u8]) -> ServerApiError {
    if let Ok(env) = serde_json::from_slice::<ApiErrorEnvelope>(body) {
        let code = env.error.code;
        let kind = classify_registration_error_code(&code);
        return ServerApiError::Http {
            status: status.as_u16(),
            code: Some(code),
            message: env.error.message,
            retry_after_secs: env.error.retry_after_secs,
            registration_kind: kind,
        };
    }
    let message = format!("自建服务器返回异常状态 HTTP {}", status.as_u16());
    ServerApiError::Http {
        status: status.as_u16(),
        code: None,
        message,
        retry_after_secs: None,
        registration_kind: None,
    }
}

/// 判断字符串错误是否携带稳定的设备未绑定错误码标记（兼容旧字符串入口）。
pub fn is_device_unbound_error(err: &str) -> bool {
    err.contains("[device_unbound]")
}

/// 仅依据服务端结构化错误码分类注册错误，杜绝自然语言中文子串误判。
fn classify_registration_error_code(code: &str) -> Option<RegistrationErrorKind> {
    match code.trim().to_ascii_lowercase().as_str() {
        "invite_code_invalid" => Some(RegistrationErrorKind::InviteCodeInvalid),
        "registration_closed" => Some(RegistrationErrorKind::RegistrationClosed),
        _ => None,
    }
}
