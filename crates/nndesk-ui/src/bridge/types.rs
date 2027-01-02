//! UI 桥接共享值对象定义（拆离自 `bridge.rs` 以保持单文件 `<500` 行高内聚）。
//!
//! 涵盖远程桌面启动请求、本机节点状态胶囊、入站被控会话快照、文件目录与传输进度、端口映射规则视图、
//! 自建服务器账号与探针状态、远程协助鉴权模式、系统控制回执与扩展界面偏好。
//!
//! @author kongweiguang

use nndesk_proto::{
    AccessMode, AccountScope, DeviceId, DeviceOs, EndpointIdentity, PortMappingRule, SessionId,
    StreamProfile, TransferTask, TransportPathKind,
};
use nndesk_session_core::{RemoteFsEntry, SystemControlKind};

/// 发起远程桌面连接时的目标描述（支持已保存设备、mDNS 局域网节点或协助票据/EndpointId）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLaunchRequest {
    pub device_id: Option<DeviceId>,
    pub target_input: String,
    pub credential: Option<String>,
    pub access_mode: AccessMode,
    pub profile: StreamProfile,
    pub preferred_display_id: Option<u16>,
}

/// 顶栏本机 P2P 节点可达态摘要，严格如实反映底层节点状态，禁止伪造就绪态。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalNodeStatus {
    pub ready: bool,
    pub path_summary: String,
    pub detail_tooltip: String,
    pub endpoint_id: EndpointIdentity,
}

impl LocalNodeStatus {
    /// 构造默认 P2P 就绪摘要，便于组合根按实际 Iroh 节点状态填充或覆盖。
    pub fn ready_direct(endpoint_id: EndpointIdentity) -> Self {
        Self {
            ready: true,
            path_summary: crate::i18n::t("common.node.ready_direct").to_owned(),
            detail_tooltip: crate::i18n::tf(
                "common.node.ready_direct_tooltip",
                &[("id", endpoint_id.as_str())],
            ),
            endpoint_id,
        }
    }
}

/// 当前正在远程控制或观看本机的入站会话只读快照（用于「本机被控中」展开详情页、侧栏折叠卡与系统托盘状态提示）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncomingControllerSession {
    pub session_id: SessionId,
    pub peer_endpoint: EndpointIdentity,
    pub client_name: String,
    pub client_os: DeviceOs,
    pub access_mode: AccessMode,
    /// `true` 表示同账号信任设备接入（归入「本账号设备」），`false` 表示经 PIN/固定密码接入（归入「远程协助设备」）。
    pub same_account: bool,
    /// 当前会话已持续秒数（供界面格式化为 `HH:MM:SS`）。
    pub connected_secs: u64,
}

/// 文件浏览器目录快照（同时服务于本机窗格与远端窗格，保持双栏行为一致）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FsDirectoryListing {
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<RemoteFsEntry>,
}

/// 文件传输展示快照，附带实时吞吐率与传输路径标签，避免 UI 伪造速率。
#[derive(Clone, Debug, PartialEq)]
pub struct TransferProgressItem {
    pub task: TransferTask,
    pub throughput_bytes_per_sec: u64,
    pub path_kind: TransportPathKind,
}

/// 端口映射规则及当前本地监听状态快照，用于居中端口映射弹框如实展示活跃隧道地址。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortForwardRuleView {
    pub rule: PortMappingRule,
    pub active_local_addr: Option<String>,
}

/// 设备操作弹窗打开时捕获的只读身份上下文，提交时原样回传以拒绝跨会话误操作。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeviceActionContext {
    pub session_generation: u64,
    pub account_scope: Option<AccountScope>,
    pub signed_in: bool,
}

/// 自建服务器账号登录态与设备同步快照（供组合根接入 `nndesk-server` HTTP 客户端）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccountSessionSnapshot {
    pub signed_in: bool,
    pub username: Option<String>,
    pub server_url: String,
    pub sync_summary: String,
    pub last_synced_at: Option<String>,
    pub advertised_relay_url: Option<String>,
    pub relay_quic_port: Option<u16>,
    /// 当前本机主机是否已被账号解绑，供 UI 直接展示「重新绑定本机」入口。
    pub local_host_unbound: bool,
    /// 会话代次与账号范围仅供设备操作上下文比对，不参与账号页文案渲染。
    pub session_generation: u64,
    pub account_scope: Option<AccountScope>,
}

impl Default for AccountSessionSnapshot {
    /// 构造默认未登录快照，保证纯局域网/P2P 离线使用无需依赖外部账号服务。
    fn default() -> Self {
        Self {
            signed_in: false,
            username: None,
            server_url: String::new(),
            sync_summary: crate::i18n::t("common.account.signed_out_summary").to_owned(),
            last_synced_at: None,
            advertised_relay_url: None,
            relay_quic_port: None,
            local_host_unbound: false,
            session_generation: 0,
            account_scope: None,
        }
    }
}

impl AccountSessionSnapshot {
    /// 派生设备操作上下文，避免弹窗自行拼接可能撕裂的登录态、Scope 与代次。
    pub fn device_action_context(&self) -> DeviceActionContext {
        DeviceActionContext {
            session_generation: self.session_generation,
            account_scope: self.account_scope.clone(),
            signed_in: self.signed_in,
        }
    }
}

/// 自建 `nndesk-server` 健康接口通告的注册策略模式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RegistrationMode {
    /// 开放注册，无需邀请码。
    Open,
    /// 邀请制注册，必须提供有效邀请码。
    Invite,
    /// 已关闭新账号注册，仅允许已有账号登录。
    Closed,
    /// 尚未探测、探测失败或旧版服务器未通告注册模式。
    #[default]
    Unknown,
}

impl RegistrationMode {
    /// 从 `/api/v1/health` 的 `registration_mode` 字符串解析注册策略，未知值回退 `Unknown`。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Self::Open,
            "invite" => Self::Invite,
            "closed" => Self::Closed,
            _ => Self::Unknown,
        }
    }

    /// 返回用于诊断日志与协议对齐的规范线缆字符串。
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Invite => "invite",
            Self::Closed => "closed",
            Self::Unknown => "unknown",
        }
    }
}

/// 自建服务器连通性测试结果，包含实测 HTTP 往返延迟、中继状态、注册策略模式与通告的自建中继地址/端口。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServerProbeResult {
    pub latency_ms: u32,
    pub relay_status: String,
    pub relay_url: Option<String>,
    pub relay_quic_port: Option<u16>,
    pub registration_mode: RegistrationMode,
    pub embedded_relay_enabled: bool,
}

/// 远程协助验证方式策略：仅临时验证码、仅固定无人值守密码或两者均可。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AssistAuthMode {
    #[default]
    PinOnly,
    UnattendedOnly,
    Both,
}

/// 远程系统控制操作（隐私黑屏、锁输入、宿主机静音、虚拟屏、电源动作）的被控端真实执行回执。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemControlAck {
    pub action: SystemControlKind,
    pub accepted: bool,
    pub detail: Option<String>,
}

/// 扩展界面偏好配置（常规/安全/键盘/网络/驱动中暂未纳入 `AppSettings` 的项，经桥接安全持久同步）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiExtraPreferences {
    pub prevent_sleep: bool,
    pub clipboard_assist_auto_detect: bool,
    pub allow_same_account_control: bool,
    pub assist_auth_mode: AssistAuthMode,
    pub allow_assist_file_transfer: bool,
    pub mac_key_mapping: nndesk_session_core::MacKeyMapping,
    pub server_url: String,
    /// 用户在「设置 → 驱动」选定的首选虚拟显示器驱动稳定标识（`None` 表示自动选择推荐驱动）。
    pub preferred_virtual_display_driver: Option<String>,
    /// 用户在「设置 → 驱动」选定的首选虚拟麦克风声卡标识（`None` 表示自动选择最佳成对虚拟声卡）。
    pub preferred_virtual_audio_driver: Option<String>,
    /// 是否启用 GPU 硬件编解码加速（默认 `true`；关闭后全局统一使用 OpenH264 软件编解码）。
    pub hardware_codec_enabled: bool,
    /// 断开远控后是否保留已创建的虚拟显示器（默认 `false`；开启后重连自动重新纳管，适合服务器常驻高分桌面）。
    pub keep_virtual_displays_on_disconnect: bool,
    /// 会话窗口是否展示性能监控浮窗（HUD，默认关闭，切换后全局持久化）。
    pub show_telemetry_hud: bool,
    /// 进入全屏远控时是否自动锁定键鼠到当前远控窗口（默认关闭，仅在支持窗口光标围栏的平台生效）。
    pub auto_lock_input_in_fullscreen: bool,
}

impl Default for UiExtraPreferences {
    /// 返回开箱即用且遵循最小权限原则的默认扩展界面偏好。
    fn default() -> Self {
        Self {
            prevent_sleep: false,
            clipboard_assist_auto_detect: true,
            allow_same_account_control: true,
            assist_auth_mode: AssistAuthMode::PinOnly,
            allow_assist_file_transfer: true,
            mac_key_mapping: nndesk_session_core::MacKeyMapping::default(),
            server_url: String::new(),
            preferred_virtual_display_driver: None,
            preferred_virtual_audio_driver: None,
            hardware_codec_enabled: true,
            keep_virtual_displays_on_disconnect: false,
            show_telemetry_hud: false,
            auto_lock_input_in_fullscreen: false,
        }
    }
}

pub use super::types_ext::*;
