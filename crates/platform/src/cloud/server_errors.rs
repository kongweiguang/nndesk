//! 自建服务器统一错误信封解析与注册稳定分类。
//!
//! @author kongweiguang

use nndesk_proto::RegistrationErrorKind;
use reqwest::StatusCode;
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct ApiErrorEnvelope {
    error: ApiErrorDetail,
}

#[derive(Deserialize)]
pub(super) struct ApiErrorDetail {
    code: String,
    message: String,
    pub(super) retry_after_secs: Option<u64>,
}

/// HTTP 层错误在注册接口边界转换为领域错误；其他接口继续只消费 `message`。
#[derive(Clone, Debug)]
pub(super) struct ServerRequestError {
    pub(super) message: String,
    pub(super) registration_kind: Option<RegistrationErrorKind>,
    pub(super) retry_after_secs: Option<u64>,
    pub code: Option<String>,
}

impl ServerRequestError {
    /// 构造尚未收到 HTTP 响应的本地错误。
    pub(super) fn local(message: String) -> Self {
        Self {
            message,
            registration_kind: None,
            retry_after_secs: None,
            code: None,
        }
    }

    /// 将结构化设备解绑码稳定追加到仍返回字符串的旧 API 错误出口。
    pub(super) fn formatted_message(&self) -> String {
        if self
            .code
            .as_deref()
            .is_some_and(|code| code.eq_ignore_ascii_case("device_unbound"))
            && !self.message.contains("[device_unbound]")
        {
            format!("{} [device_unbound]", self.message)
        } else {
            self.message.clone()
        }
    }
}

/// 解析统一错误信封，保留注册稳定分类与重试时间；旧版非 JSON 403 仅在边界做一次兼容识别。
pub(super) fn parse_server_error(status: StatusCode, body: &[u8]) -> ServerRequestError {
    if let Ok(env) = serde_json::from_slice::<ApiErrorEnvelope>(body) {
        let code = env.error.code;
        let kind = classify_registration_error(&code, &env.error.message, status);
        let message = if code.eq_ignore_ascii_case("device_unbound") {
            format!("{} [device_unbound]", env.error.message)
        } else if kind.is_some() {
            env.error.message
        } else if let Some(retry) = env.error.retry_after_secs {
            format!(
                "{}（错误码：{}，请 {} 秒后重试）",
                env.error.message, code, retry
            )
        } else {
            format!("{}（{}）", env.error.message, code)
        };
        return ServerRequestError {
            message,
            registration_kind: kind,
            retry_after_secs: env.error.retry_after_secs,
            code: Some(code),
        };
    }
    let raw = String::from_utf8_lossy(body);
    let kind = (status == StatusCode::FORBIDDEN)
        .then(|| classify_registration_error("", &raw, status))
        .flatten();
    ServerRequestError {
        message: if kind.is_some() {
            raw.into_owned()
        } else {
            format!("自建服务器返回异常状态 HTTP {}", status.as_u16())
        },
        registration_kind: kind,
        retry_after_secs: None,
        code: None,
    }
}

/// 判断字符串错误是否携带稳定的设备未绑定错误码标记。
pub fn is_device_unbound_error(err: &str) -> bool {
    err.contains("[device_unbound]")
}

/// 识别结构化注册错误码；自然语言中文仅用于无错误码的旧版 403 兼容，不向 UI 层泄漏字符串匹配。
fn classify_registration_error(
    code: &str,
    message: &str,
    status: StatusCode,
) -> Option<RegistrationErrorKind> {
    match code.trim().to_ascii_lowercase().as_str() {
        "invite_code_invalid" => return Some(RegistrationErrorKind::InviteCodeInvalid),
        "registration_closed" => return Some(RegistrationErrorKind::RegistrationClosed),
        _ => {}
    }
    if status != StatusCode::FORBIDDEN || !code.trim().is_empty() {
        return None;
    }
    if message.contains("邀请码无效") || message.contains("邀请码缺失") {
        Some(RegistrationErrorKind::InviteCodeInvalid)
    } else if message.contains("注册已关闭") || message.contains("已关闭新账号注册") {
        Some(RegistrationErrorKind::RegistrationClosed)
    } else {
        None
    }
}
