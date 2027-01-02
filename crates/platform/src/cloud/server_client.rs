//! 自建 `nndesk-server` HTTP/JSON 客户端（严格对齐 `nndesk-server/docs/api.md` v1 契约）：
//! 完整封装全部 `/api/v1/*` 端点、受控主机（`host`）与纯主控端（`controller`）角色声明、
//! 强类型 `ServerApiError` 分类、预配置 `webpki-roots` TLS 构造与超时控制。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use super::server_errors::{ServerApiError, parse_server_error};
use nndesk_proto::RegistrationError;
use reqwest::{
    Client, Method,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize};

pub use super::server_device_models::*;
pub use super::server_errors::ServerApiError as ClientError;
pub use super::server_health::*;

const DEFAULT_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(6);

/// 幂等安装进程级 `rustls` `ring` 加密提供者，避免多处构造 TLS 客户端时重复竞态。
pub fn ensure_rustls_ring_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// 基于 `webpki-roots` 与可选附加 DER 证书构建跨平台无系统证书库依赖的 `rustls::ClientConfig`。
///
/// 设计原因：移动端（Android/iOS）与 `cloud-client` 独立特性构建下不引入原生系统证书探测库，
/// 统一使用 `webpki-roots` 公共根并支持自签证书固定（Pinning）。
pub fn build_rustls_client_config(
    extra_der_certs: &[Vec<u8>],
) -> Result<rustls::ClientConfig, ServerApiError> {
    ensure_rustls_ring_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for der in extra_der_certs {
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|err| ServerApiError::Transport(format!("添加附加 TLS 证书失败：{err}")))?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| ServerApiError::Transport(format!("初始化 TLS 协议版本失败：{err}")))
        .map(|builder| builder.with_root_certificates(roots).with_no_client_auth())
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
    #[serde(default)]
    pub device_count: u64,
    #[serde(default)]
    pub controller_count: u64,
}

#[derive(Serialize)]
struct AuthRequest<'a> {
    username: &'a str,
    password: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    invite_code: Option<&'a str>,
}

/// 面向自建 `nndesk-server` 的异步 HTTP 客户端（复用内部连接池与 TLS 配置）。
#[derive(Clone)]
pub struct ServerApiClient {
    http: Client,
    default_base_url: Option<String>,
}

impl ServerApiClient {
    /// 创建带快速建连与请求超时的 HTTP 客户端（确保进程已安装 `ring` rustls 加密提供者）。
    pub fn new() -> Result<Self, ServerApiError> {
        ensure_rustls_ring_provider();
        let http = Client::builder()
            .connect_timeout(DEFAULT_HTTP_CONNECT_TIMEOUT)
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .build()
            .map_err(|err| ServerApiError::Transport(format!("初始化 HTTP 客户端失败：{err}")))?;
        Ok(Self {
            http,
            default_base_url: None,
        })
    }

    /// 使用预配置 `rustls::ClientConfig` 与基础地址构造共享 HTTP 客户端。
    pub fn new_with_tls_config(
        base_url: &str,
        tls_config: rustls::ClientConfig,
    ) -> Result<Self, ServerApiError> {
        let normalized = Self::normalize_base_url(base_url).map_err(ServerApiError::InvalidUrl)?;
        ensure_rustls_ring_provider();
        let http = Client::builder()
            .connect_timeout(DEFAULT_HTTP_CONNECT_TIMEOUT)
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .tls_backend_preconfigured(tls_config)
            .build()
            .map_err(|err| {
                ServerApiError::Transport(format!("初始化预配置 TLS HTTP 客户端失败：{err}"))
            })?;
        Ok(Self {
            http,
            default_base_url: Some(normalized),
        })
    }

    /// 基于 `webpki-roots` 与可选附加 DER 证书构建绑定基础地址的跨平台客户端。
    pub fn new_with_extra_certs(
        base_url: &str,
        extra_der_certs: &[Vec<u8>],
    ) -> Result<Self, ServerApiError> {
        let _ = Self::normalize_base_url(base_url).map_err(ServerApiError::InvalidUrl)?;
        let tls_config = build_rustls_client_config(extra_der_certs)?;
        Self::new_with_tls_config(base_url, tls_config)
    }

    /// 返回通过 `new_with_tls_config` / `new_with_extra_certs` 绑定的已规范化服务器基础地址。
    pub fn base_url(&self) -> Option<&str> {
        self.default_base_url.as_deref()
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
    pub async fn health(
        &self,
        server_url: &str,
    ) -> Result<(ServerHealthResponse, u32), ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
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
    ) -> Result<ServerAuthResponse, RegistrationError> {
        let base = Self::normalize_base_url(server_url).map_err(RegistrationError::other)?;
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
        .map_err(|err| err.registration_error())
    }

    /// 调用 `POST /api/v1/auth/login` 登录并获取会话令牌。
    pub async fn login(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<ServerAuthResponse, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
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

    /// 调用 `POST /api/v1/auth/logout` 吊销当前 Bearer 令牌（兼容 `204` / 空 `200` 响应）。
    pub async fn logout(&self, server_url: &str, token: &str) -> Result<(), ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
        self.send_empty_or_json(
            Method::POST,
            &format!("{base}/api/v1/auth/logout"),
            Some(token),
        )
        .await
    }

    /// 调用 `GET /api/v1/auth/me` 校验当前令牌有效性并获取账号概要。
    pub async fn me(
        &self,
        server_url: &str,
        token: &str,
    ) -> Result<ServerMeResponse, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/auth/me"),
            Some(token),
            None,
        )
        .await
    }

    /// 调用 `POST /api/v1/devices/register` 幂等绑定/刷新本机设备，兼容空响应体/`null`/`{}` 返回 `Ok(None)`。
    ///
    /// 设计约束：仅在 HTTP 2xx 且载荷确实为空、`null` 或空 JSON 对象 `{}`（无 `endpoint_id`）时返回 `Ok(None)`；
    /// 超时、读取失败及畸形非空 JSON 仍分别返回 `Timeout`/`Transport`/`Protocol`，严禁吞错。
    pub async fn register_device_optional(
        &self,
        server_url: &str,
        token: &str,
        req: &RegisterDeviceRequest,
    ) -> Result<Option<ServerDeviceView>, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
        let bytes = self
            .send_raw_bytes(
                Method::POST,
                &format!("{base}/api/v1/devices/register"),
                Some(token),
                Some(req),
            )
            .await?;
        let trimmed = bytes.trim_ascii();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let value: serde_json::Value = serde_json::from_slice(trimmed).map_err(|err| {
            ServerApiError::Protocol(format!("解析设备注册响应 JSON 失败：{err}"))
        })?;
        match value {
            serde_json::Value::Null => Ok(None),
            serde_json::Value::Object(ref map)
                if map.is_empty() || !map.contains_key("endpoint_id") =>
            {
                Ok(None)
            }
            other => serde_json::from_value(other).map(Some).map_err(|err| {
                ServerApiError::Protocol(format!("解析设备注册视图字段失败：{err}"))
            }),
        }
    }

    /// 调用 `POST /api/v1/devices/register` 幂等绑定/刷新本机设备（要求服务端返回完整设备视图）。
    pub async fn register_device(
        &self,
        server_url: &str,
        token: &str,
        req: &RegisterDeviceRequest,
    ) -> Result<ServerDeviceView, ServerApiError> {
        self.register_device_optional(server_url, token, req)
            .await?
            .ok_or_else(|| {
                ServerApiError::Protocol("设备注册响应缺少完整设备视图（endpoint_id）".to_owned())
            })
    }

    /// 调用 `POST /api/v1/devices/heartbeat` 续期本机在线态并上报最新可达地址。
    pub async fn heartbeat_device(
        &self,
        server_url: &str,
        token: &str,
        req: &HeartbeatDeviceRequest,
    ) -> Result<ServerDeviceView, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/devices/heartbeat"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// 调用 `GET /api/v1/devices` 拉取当前账号名下受控主机列表（含实时 `online` 标志）与同账号主控白名单。
    pub async fn list_devices(
        &self,
        server_url: &str,
        token: &str,
    ) -> Result<ServerDevicesListResponse, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/devices"),
            Some(token),
            None,
        )
        .await
    }

    /// 调用 `GET /api/v1/devices?include_controllers=true` 拉取完整主机与主控端列表。
    pub async fn list_devices_full(
        &self,
        server_url: &str,
        token: &str,
    ) -> Result<ServerDevicesListResponse, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/devices?include_controllers=true"),
            Some(token),
            None,
        )
        .await
    }

    /// 调用 `PATCH /api/v1/devices/{endpoint_id}` 更新服务端权威设备名称、收藏或 WoL 配置。
    pub async fn patch_device(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
        req: &PatchDeviceRequest,
    ) -> Result<ServerDeviceView, ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
        self.send_json(
            Method::PATCH,
            &format!("{base}/api/v1/devices/{endpoint_id}"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// 调用 `DELETE /api/v1/devices/{endpoint_id}` 从当前账号解绑并删除指定设备（兼容 `204` / 空 `200`）。
    pub async fn delete_device(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
    ) -> Result<(), ServerApiError> {
        let base = Self::normalize_base_url(server_url).map_err(ServerApiError::InvalidUrl)?;
        self.send_empty_or_json(
            Method::DELETE,
            &format!("{base}/api/v1/devices/{endpoint_id}"),
            Some(token),
        )
        .await
    }

    /// 幂等删除设备：将 `404 Not Found` 视为已解绑成功，适用于登出/重试清理路径。
    pub async fn delete_device_idempotent(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
    ) -> Result<(), ServerApiError> {
        match self.delete_device(server_url, token, endpoint_id).await {
            Ok(()) => Ok(()),
            Err(err) if err.is_not_found() => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// 发送允许空响应体（`204 No Content` / 空 `200`）或任意有效 JSON 载荷的请求。
    async fn send_empty_or_json(
        &self,
        method: Method,
        url: &str,
        bearer_token: Option<&str>,
    ) -> Result<(), ServerApiError> {
        let bytes = self
            .send_raw_bytes::<()>(method, url, bearer_token, None)
            .await?;
        let trimmed = bytes.trim_ascii();
        if trimmed.is_empty() {
            return Ok(());
        }
        let _: serde_json::Value = serde_json::from_slice(trimmed)
            .map_err(|err| ServerApiError::Protocol(format!("解析服务器 JSON 响应失败：{err}")))?;
        Ok(())
    }

    /// 发送请求并解析 JSON 响应为强类型 `R`。
    async fn send_json<B, R>(
        &self,
        method: Method,
        url: &str,
        bearer_token: Option<&str>,
        body: Option<&B>,
    ) -> Result<R, ServerApiError>
    where
        B: Serialize + ?Sized,
        R: for<'de> Deserialize<'de>,
    {
        let bytes = self.send_raw_bytes(method, url, bearer_token, body).await?;
        serde_json::from_slice(&bytes)
            .map_err(|err| ServerApiError::Protocol(format!("解析服务器 JSON 响应失败：{err}")))
    }

    /// 执行底层 HTTP 往返并返回原始 2xx 响应字节，统一区分 `Timeout`、`Transport` 与 `Http`。
    async fn send_raw_bytes<B>(
        &self,
        method: Method,
        url: &str,
        bearer_token: Option<&str>,
        body: Option<&B>,
    ) -> Result<Vec<u8>, ServerApiError>
    where
        B: Serialize + ?Sized,
    {
        let mut req = self.http.request(method, url);
        if let Some(token) = bearer_token {
            req = req.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(payload) = body {
            let encoded = serde_json::to_vec(payload)
                .map_err(|err| ServerApiError::Protocol(format!("序列化请求体失败：{err}")))?;
            req = req
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .body(encoded);
        }
        let response = req.send().await.map_err(|err| {
            if err.is_timeout() {
                ServerApiError::Timeout(format!("连接或请求自建服务器超时：{err}"))
            } else {
                ServerApiError::Transport(format!("无法连接自建服务器：{err}"))
            }
        })?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| {
            if err.is_timeout() {
                ServerApiError::Timeout(format!("读取服务器响应超时：{err}"))
            } else {
                ServerApiError::Transport(format!("读取服务器响应失败：{err}"))
            }
        })?;
        if !status.is_success() {
            return Err(parse_server_error(status, &bytes));
        }
        Ok(bytes.to_vec())
    }
}
