//! 自建 `nndesk-server` HTTP/JSON 客户端（严格对齐 `nndesk-server/docs/api.md` v1 契约）：
//! 完整封装全部 10 个 `/api/v1/*` 端点、统一中文错误解包与超时控制，严禁伪造响应或泄露明文凭据。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_domain::DeviceOs;
use reqwest::{
    Client, Method, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde::{Deserialize, Serialize};

const DEFAULT_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(6);

/// `GET /api/v1/health` 响应体。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerHealthResponse {
    pub status: String,
    pub version: String,
    pub relay_url: Option<String>,
    pub embedded_relay_enabled: bool,
    pub registration_mode: String,
    #[serde(default)]
    pub relay_quic_port: Option<u16>,
    #[serde(default)]
    pub relay_quic_cert_pem: Option<String>,
}

/// 将服务端通告的 PEM 证书链解析为 X.509 DER 字节列表，供 `CustomRelayHint` 做 QAD 证书固定（跳过畸形块、绝不 panic）。
pub fn parse_pem_certs_to_der(pem: Option<&str>) -> Vec<Vec<u8>> {
    let Some(raw) = pem.map(str::trim).filter(|text| !text.is_empty()) else {
        return Vec::new();
    };
    CertificateDer::pem_slice_iter(raw.as_bytes())
        .filter_map(Result::ok)
        .map(|cert| cert.as_ref().to_vec())
        .collect()
}

/// 账号登录/注册返回的精简用户概要。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerUserView {
    pub id: String,
    pub username: String,
}

/// `POST /api/v1/auth/{register,login}` 成功响应体。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerAuthResponse {
    pub token: String,
    pub expires_at: String,
    pub user: ServerUserView,
}

/// `GET /api/v1/auth/me` 响应体。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerMeResponse {
    pub id: String,
    pub username: String,
    pub device_count: u64,
}

/// 服务端单条设备视图（`POST /devices/register`、`heartbeat`、`GET /devices`、`PATCH` 共用）。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerDeviceView {
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    pub favorite: bool,
    pub wol_mac: Option<String>,
    pub wol_broadcast: Option<String>,
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    pub last_seen_at: String,
    pub online: bool,
}

/// `POST /api/v1/devices/register` 请求体（`favorite` 为 `None` 时省略字段，防止覆盖云端已保存的收藏状态）。
#[derive(Clone, Debug, Serialize)]
pub struct RegisterDeviceRequest {
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_broadcast: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
}

/// `POST /api/v1/devices/heartbeat` 请求体。
#[derive(Clone, Debug, Serialize)]
pub struct HeartbeatDeviceRequest {
    pub endpoint_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
}

/// `PATCH /api/v1/devices/{endpoint_id}` 请求体（仅序列化需更新的字段）。
#[derive(Clone, Debug, Default, Serialize)]
pub struct PatchDeviceRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
}

#[derive(Serialize)]
struct AuthRequest<'a> {
    username: &'a str,
    password: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    invite_code: Option<&'a str>,
}

#[derive(Deserialize)]
struct DevicesListEnvelope {
    devices: Vec<ServerDeviceView>,
}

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

/// 面向自建 `nndesk-server` 的异步 HTTP 客户端（复用内部连接池与 TLS 配置）。
#[derive(Clone)]
pub struct ServerApiClient {
    http: Client,
}

impl ServerApiClient {
    /// 创建带快速建连与请求超时的 HTTP 客户端（确保进程已安装 `ring` rustls 加密提供者）。
    pub fn new() -> Result<Self, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = Client::builder()
            .connect_timeout(DEFAULT_HTTP_CONNECT_TIMEOUT)
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .build()
            .map_err(|err| format!("初始化 HTTP 客户端失败：{err}"))?;
        Ok(Self { http })
    }

    /// 规范化并校验服务器基础 URL（仅允许 `http://` 或 `https://`，自动剥离尾部斜杠）。
    pub fn normalize_base_url(raw: &str) -> Result<String, String> {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err("请先填写自建服务器地址（例如 https://desk.example.com）".to_owned());
        }
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return Err("服务器地址必须以 http:// 或 https:// 开头".to_owned());
        }
        Ok(trimmed.to_owned())
    }

    /// 探测 `GET /api/v1/health`，返回健康信息与实测往返毫秒耗时。
    pub async fn health(&self, server_url: &str) -> Result<(ServerHealthResponse, u32), String> {
        let base = Self::normalize_base_url(server_url)?;
        let started = Instant::now();
        let resp: ServerHealthResponse = self
            .send_json::<(), _>(Method::GET, &format!("{base}/api/v1/health"), None, None)
            .await?;
        let latency_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        Ok((resp, latency_ms))
    }

    /// 调用 `POST /api/v1/auth/register` 注册新账号并返回会话令牌。
    pub async fn register(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
        invite_code: Option<&str>,
    ) -> Result<ServerAuthResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        let body = AuthRequest {
            username: username.trim(),
            password,
            invite_code: invite_code.map(str::trim).filter(|s| !s.is_empty()),
        };
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/auth/register"),
            None,
            Some(&body),
        )
        .await
    }

    /// 调用 `POST /api/v1/auth/login` 登录并获取会话令牌。
    pub async fn login(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<ServerAuthResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        let body = AuthRequest {
            username: username.trim(),
            password,
            invite_code: None,
        };
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/auth/login"),
            None,
            Some(&body),
        )
        .await
    }

    /// 调用 `POST /api/v1/auth/logout` 吊销当前 Bearer 令牌。
    pub async fn logout(&self, server_url: &str, token: &str) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let _: serde_json::Value = self
            .send_json::<(), _>(
                Method::POST,
                &format!("{base}/api/v1/auth/logout"),
                Some(token),
                None,
            )
            .await?;
        Ok(())
    }

    /// 调用 `GET /api/v1/auth/me` 校验当前令牌有效性并获取账号概要。
    pub async fn me(&self, server_url: &str, token: &str) -> Result<ServerMeResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/auth/me"),
            Some(token),
            None,
        )
        .await
    }

    /// 调用 `POST /api/v1/devices/register` 幂等绑定/刷新本机设备。
    pub async fn register_device(
        &self,
        server_url: &str,
        token: &str,
        req: &RegisterDeviceRequest,
    ) -> Result<ServerDeviceView, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/devices/register"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// 调用 `POST /api/v1/devices/heartbeat` 续期本机在线态并上报最新可达地址。
    pub async fn heartbeat_device(
        &self,
        server_url: &str,
        token: &str,
        req: &HeartbeatDeviceRequest,
    ) -> Result<ServerDeviceView, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/devices/heartbeat"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// 调用 `GET /api/v1/devices` 拉取当前账号名下全部设备（含实时 `online` 标志）。
    pub async fn list_devices(
        &self,
        server_url: &str,
        token: &str,
    ) -> Result<Vec<ServerDeviceView>, String> {
        let base = Self::normalize_base_url(server_url)?;
        let env: DevicesListEnvelope = self
            .send_json::<(), _>(
                Method::GET,
                &format!("{base}/api/v1/devices"),
                Some(token),
                None,
            )
            .await?;
        Ok(env.devices)
    }

    /// 调用 `PATCH /api/v1/devices/{endpoint_id}` 同步设备名称或收藏状态。
    pub async fn patch_device(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
        req: &PatchDeviceRequest,
    ) -> Result<ServerDeviceView, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json(
            Method::PATCH,
            &format!("{base}/api/v1/devices/{endpoint_id}"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// 调用 `DELETE /api/v1/devices/{endpoint_id}` 从当前账号解绑并删除指定设备。
    pub async fn delete_device(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
    ) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let _: serde_json::Value = self
            .send_json::<(), _>(
                Method::DELETE,
                &format!("{base}/api/v1/devices/{endpoint_id}"),
                Some(token),
                None,
            )
            .await?;
        Ok(())
    }

    /// 统一发送 JSON 请求并按 `docs/api.md` 错误协议解析可读中文错误。
    async fn send_json<B, R>(
        &self,
        method: Method,
        url: &str,
        bearer_token: Option<&str>,
        body: Option<&B>,
    ) -> Result<R, String>
    where
        B: Serialize + ?Sized,
        R: for<'de> Deserialize<'de>,
    {
        let mut req = self.http.request(method, url);
        if let Some(token) = bearer_token {
            req = req.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(payload) = body {
            let encoded =
                serde_json::to_vec(payload).map_err(|err| format!("序列化请求体失败：{err}"))?;
            req = req
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .body(encoded);
        }

        let response = req
            .send()
            .await
            .map_err(|err| format!("无法连接自建服务器：{err}"))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|err| format!("读取服务器响应失败：{err}"))?;

        if !status.is_success() {
            return Err(format_server_error(status, &bytes));
        }

        serde_json::from_slice(&bytes).map_err(|err| {
            format!(
                "解析服务器 JSON 响应失败（HTTP {}）：{err}",
                status.as_u16()
            )
        })
    }
}

/// 将领域 `DeviceOs` 转换为 `nndesk-server` API 约定的小写枚举字符串。
pub const fn device_os_to_api(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Windows => "windows",
        DeviceOs::MacOs => "macos",
        DeviceOs::Linux => "linux",
        DeviceOs::Unknown => "unknown",
    }
}

/// 将 `nndesk-server` 返回的 `os` 字符串解析为领域 `DeviceOs`。
pub fn api_to_device_os(raw: &str) -> DeviceOs {
    match raw.trim().to_ascii_lowercase().as_str() {
        "windows" => DeviceOs::Windows,
        "macos" | "darwin" => DeviceOs::MacOs,
        "linux" => DeviceOs::Linux,
        _ => DeviceOs::Unknown,
    }
}

/// 解析 `nndesk-server` 统一错误结构，保留防爆破 `retry_after_secs` 与可读中文说明。
fn format_server_error(status: StatusCode, body: &[u8]) -> String {
    if let Ok(env) = serde_json::from_slice::<ApiErrorEnvelope>(body) {
        if let Some(retry) = env.error.retry_after_secs {
            return format!(
                "{}（错误码：{}，请 {} 秒后重试）",
                env.error.message, env.error.code, retry
            );
        }
        return format!("{}（{}）", env.error.message, env.error.code);
    }
    format!("自建服务器返回异常状态 HTTP {}", status.as_u16())
}
