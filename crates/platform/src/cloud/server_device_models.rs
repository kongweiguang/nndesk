//! 自建服务器设备接口 v3 请求、响应与领域快照转换模型。
//!
//! @author kongweiguang

use nndesk_proto::{AccountHostSnapshot, DeviceOs, EndpointIdentity, MacAddress, WakeOnLanConfig};
use serde::{Deserialize, Serialize};

/// 服务端单条设备视图，兼容旧响应并保留 v3 控制端关联字段。
#[derive(Clone, Debug, Deserialize)]
pub struct ServerDeviceView {
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    #[serde(default)]
    pub role: Option<String>,
    pub favorite: bool,
    #[serde(default)]
    pub wol_mac: Option<String>,
    #[serde(default)]
    pub wol_broadcast: Option<String>,
    #[serde(default)]
    pub wol_port: Option<u16>,
    #[serde(default)]
    pub host_endpoint_id: Option<String>,
    #[serde(default)]
    pub client_kind: Option<String>,
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    pub last_seen_at: String,
    pub online: bool,
}

/// `GET /api/v1/devices` 响应；缺少 `devices` 会拒绝整份响应以阻止误剪除。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServerDevicesListResponse {
    pub devices: Vec<ServerDeviceView>,
    #[serde(default)]
    pub controller_endpoint_ids: Vec<String>,
}

/// `POST /api/v1/devices/register` 请求体，省略未指定字段以保留服务器已有状态。
#[derive(Clone, Debug, Default, Serialize)]
pub struct RegisterDeviceRequest {
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_broadcast: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_endpoint_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_kind: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub rebind: bool,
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

/// `PATCH /api/v1/devices/{endpoint_id}` 请求体，内层 `None` 表示显式清除 WoL 字段。
#[derive(Clone, Debug, Default, Serialize)]
pub struct PatchDeviceRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_mac: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_broadcast: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_port: Option<Option<u16>>,
}

/// 序列化可选布尔字段时保留 false 作为默认省略值。
fn is_false(value: &bool) -> bool {
    !value
}

/// 将合法服务端主机视图转换为权威快照，畸形身份或 WoL 配置整条拒绝。
pub fn server_device_to_host_snapshot(view: &ServerDeviceView) -> Option<AccountHostSnapshot> {
    let endpoint_id = EndpointIdentity::parse(&view.endpoint_id).ok()?;
    let wol = match view.wol_mac.as_deref() {
        Some(raw_mac) => {
            let config = WakeOnLanConfig {
                mac_address: MacAddress::parse(raw_mac).ok()?,
                broadcast_addr: view
                    .wol_broadcast
                    .clone()
                    .unwrap_or_else(|| "255.255.255.255".to_owned()),
                port: view.wol_port.unwrap_or(9),
            };
            config.validate().ok()?;
            Some(config)
        }
        None => None,
    };
    let last_seen_at = chrono::DateTime::parse_from_rfc3339(&view.last_seen_at)
        .ok()
        .map(|value| value.with_timezone(&chrono::Utc));
    Some(AccountHostSnapshot {
        endpoint_id,
        name: view.name.clone(),
        os: api_to_device_os(&view.os),
        favorite: view.favorite,
        wol,
        relay_url: view.relay_url.clone(),
        direct_addrs: view.direct_addrs.clone(),
        online: view.online,
        last_seen_at,
    })
}

/// 将领域操作系统转换为 `nndesk-server` API 约定的小写枚举字符串。
pub const fn device_os_to_api(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Windows => "windows",
        DeviceOs::MacOs => "macos",
        DeviceOs::Linux => "linux",
        DeviceOs::Unknown => "unknown",
    }
}

/// 将服务端操作系统字符串解析为领域类型，无法识别的平台归入未知。
pub fn api_to_device_os(raw: &str) -> DeviceOs {
    match raw.trim().to_ascii_lowercase().as_str() {
        "windows" => DeviceOs::Windows,
        "macos" | "darwin" => DeviceOs::MacOs,
        "linux" => DeviceOs::Linux,
        _ => DeviceOs::Unknown,
    }
}

/// 判断服务端设备条目是否属于纯主控端，防止混入受控主机设备簿。
pub fn is_controller_device_view(view: &ServerDeviceView) -> bool {
    if view
        .role
        .as_deref()
        .is_some_and(|role| role.trim().eq_ignore_ascii_case("controller"))
    {
        return true;
    }
    matches!(
        view.os.trim().to_ascii_lowercase().as_str(),
        "android" | "ios"
    )
}

/// 判断指定记录是否为目标端点的 Host；Controller 或移动主控角色不计入，供重绑确认共用。
pub fn is_host_device_view_for_endpoint(
    view: &ServerDeviceView,
    endpoint: &EndpointIdentity,
) -> bool {
    EndpointIdentity::parse(&view.endpoint_id).ok().as_ref() == Some(endpoint)
        && !is_controller_device_view(view)
}
