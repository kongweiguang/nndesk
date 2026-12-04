//! UI 层与应用层解耦桥接契约：定义主控制台窗口所需的纯同步/无运行时业务端口与共享值对象。
//!
//! 本模块严禁引入 `tokio`、`iroh`、`rusqlite` 或平台系统依赖；桌面端组合根（`nndesk-desktop`）
//! 通过实现 `UiAppBridge`、`SessionCommandBridge` 与 `TerminalSessionBridge` 注入真实服务。
//!
//! @author kongweiguang

pub use nndesk_application::{
    CursorShapeUpdate, DisplayModeDescriptor, HostPlatformCapabilities, InstalledAppDescriptor,
    MacKeyMapping, MacModifierTarget, RemoteFsEntry, RemoteFsEntryKind, SystemControlKind,
    UpdatePhase, UpdateStatusSnapshot,
};
use nndesk_application::{
    RemotePowerAction,
    ports::{
        storage::AppSettings,
        system::{PermissionStatus, PlatformPermissionState},
        transport::DiscoveredLanPeer,
    },
};
use nndesk_domain::{
    AccessMode, Device, DeviceId, EndpointIdentity, PortMappingRule, QuickLaunchApp,
    QuickLaunchPreset, StreamProfile, TransferId, TransferTask, TransportPathKind,
};
use uuid::Uuid;

#[path = "bridge_memory.rs"]
mod memory;
#[path = "bridge_session.rs"]
mod session;

pub use memory::InMemoryUiBridge;
pub use session::{AudioDeviceItem, SessionCommandBridge};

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
            path_summary: "P2P 就绪 · 直连优先".to_owned(),
            detail_tooltip: format!(
                "点击复制本机 EndpointId：{}（优先 UDP 直连，失败回退加密中继）",
                endpoint_id.as_str()
            ),
            endpoint_id,
        }
    }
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

/// 端口映射规则及当前本地监听状态快照，用于控制台抽屉如实展示活跃隧道地址。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortForwardRuleView {
    pub rule: PortMappingRule,
    pub active_local_addr: Option<String>,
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
}

impl Default for AccountSessionSnapshot {
    /// 构造默认未登录快照，保证纯局域网/P2P 离线使用无需依赖外部账号服务。
    fn default() -> Self {
        Self {
            signed_in: false,
            username: None,
            server_url: String::new(),
            sync_summary: "未登录（纯局域网 / P2P 模式运行）".to_owned(),
            last_synced_at: None,
            advertised_relay_url: None,
            relay_quic_port: None,
        }
    }
}

/// 自建服务器连通性测试结果，包含实测 HTTP 往返延迟、中继状态与通告的自建中继地址/端口。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServerProbeResult {
    pub latency_ms: u32,
    pub relay_status: String,
    pub relay_url: Option<String>,
    pub relay_quic_port: Option<u16>,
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

/// 扩展界面偏好配置（常规/安全/键盘/网络中暂未纳入 `AppSettings` 的项，经桥接安全持久同步）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiExtraPreferences {
    pub prevent_sleep: bool,
    pub clipboard_assist_auto_detect: bool,
    pub file_receive_dir: String,
    pub allow_same_account_control: bool,
    pub assist_auth_mode: AssistAuthMode,
    pub allow_assist_file_transfer: bool,
    pub mac_key_mapping: MacKeyMapping,
    pub server_url: String,
}

impl Default for UiExtraPreferences {
    /// 返回开箱即用且遵循最小权限原则的默认扩展界面偏好。
    fn default() -> Self {
        Self {
            prevent_sleep: false,
            clipboard_assist_auto_detect: true,
            file_receive_dir: "Downloads/nnDesk".to_owned(),
            allow_same_account_control: true,
            assist_auth_mode: AssistAuthMode::PinOnly,
            allow_assist_file_transfer: true,
            mac_key_mapping: MacKeyMapping::default(),
            server_url: String::new(),
        }
    }
}

/// 主控制台窗口业务动作桥接接口，由组合根注入真实 `application` 服务实现。
pub trait UiAppBridge: Send + Sync {
    /// 返回本机节点状态胶囊数据与 `EndpointIdentity`。
    fn local_node_status(&self) -> LocalNodeStatus;

    /// 返回本机可分享的完整协助票据（`nnd1:...`）。
    fn local_share_ticket(&self) -> String;

    /// 返回当前生效的 6 位临时访问 PIN。
    fn local_temporary_pin(&self) -> String;

    /// 手动刷新 6 位临时访问 PIN 并返回最新值。
    fn refresh_temporary_pin(&self) -> Result<String, String>;

    /// 将指定文本复制到系统剪贴板（由基础设施层适配器执行）。
    fn copy_to_clipboard(&self, text: &str) -> Result<(), String>;

    /// 读取设备簿全部已配对设备快照。
    fn devices(&self) -> Vec<Device>;

    /// 读取局域网 mDNS 自动发现的同网段节点列表。
    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer>;

    /// 读取当前文件传输任务列表及其实时吞吐快照。
    fn transfers(&self) -> Vec<TransferProgressItem>;

    /// 读取当前持久化设置模型。
    fn settings(&self) -> AppSettings;

    /// 按乐观 `expected_revision` 门禁保存设置；冲突或 I/O 失败必须返回可读中文原因。
    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String>;

    /// 启动独立远程桌面会话窗口。
    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String>;

    /// 向离线设备发送 Wake-on-LAN 局域网唤醒魔术包。
    fn wake_device(&self, device_id: DeviceId) -> Result<(), String>;

    /// 重命名指定设备并返回更新后的设备聚合。
    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String>;

    /// 切换设备收藏状态并返回更新后的设备聚合。
    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String>;

    /// 从设备簿移除指定设备。
    fn remove_device(&self, device_id: DeviceId) -> Result<(), String>;

    /// 新增或更新指定设备的快速启动预设。
    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String>;

    /// 向远端设备下发电源或锁屏指令。
    fn send_power_action(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String>;

    /// 打开指定设备的独立原生远程终端窗口（尚未建立会话时按需建轻量通道）。
    fn open_terminal(&self, device_id: DeviceId) -> Result<(), String>;

    /// 打开指定设备的端口映射管理面板或激活规则。
    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String>;

    /// 触发向目标设备上传本地文件。
    fn start_file_upload(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String>;

    /// 取消进行中的文件传输任务。
    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String>;

    /// 暂停进行中的文件传输任务。
    fn pause_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Err("当前传输通道暂不支持中途暂停，可先取消后重试".to_owned())
    }

    /// 恢复已暂停的文件传输任务。
    fn resume_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Err("当前传输通道暂不支持恢复暂停任务".to_owned())
    }

    /// 重试已失败或已取消的文件传输任务。
    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String>;

    /// 返回指定设备当前活跃远控会话窗口数量。
    fn active_session_count(&self, _device_id: &DeviceId) -> usize {
        0
    }

    /// 聚焦并前置展示指定设备已打开的远控会话窗口。
    fn focus_device_session(&self, _device_id: &DeviceId) -> Result<(), String> {
        Err("当前未找到该设备的活跃远控窗口".to_owned())
    }

    /// 断开指定设备的全部活跃远控会话并清理窗口与传输资源。
    fn disconnect_device_sessions(&self, _device_id: &DeviceId) -> Result<(), String> {
        Err("当前无活跃远控会话可断开".to_owned())
    }

    /// 读取持久化的最近远程协助目标列表。
    fn recent_assist_targets(&self) -> Vec<String> {
        Vec::new()
    }

    /// 持久化保存最近远程协助目标列表。
    fn save_recent_assist_targets(&self, _targets: Vec<String>) -> Result<(), String> {
        Ok(())
    }

    /// 读取当前自建服务器账号登录态与设备同步摘要。
    fn account_snapshot(&self) -> AccountSessionSnapshot {
        AccountSessionSnapshot::default()
    }

    /// 登录自建 `nndesk-server` 账号并返回最新账号会话快照。
    fn login_account(
        &self,
        _server_url: &str,
        _username: &str,
        _password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        Err("当前尚未接入自建服务器客户端，可先在设置→网络配置服务器或使用 P2P 直连".to_owned())
    }

    /// 在自建 `nndesk-server` 注册新账号并登录。
    fn register_account(
        &self,
        _server_url: &str,
        _username: &str,
        _password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        Err("当前尚未接入自建服务器客户端，暂无法在线注册账号".to_owned())
    }

    /// 退出当前自建服务器账号并清理本地会话令牌。
    fn logout_account(&self) -> Result<(), String> {
        Ok(())
    }

    /// 立即向自建服务器同步账号下已绑定设备列表，返回同步到的设备数量。
    fn sync_account_devices(&self) -> Result<usize, String> {
        Err("请先登录自建服务器账号后再同步设备".to_owned())
    }

    /// 探测自建 `nndesk-server` HTTP 连通性、往返延迟与中继节点状态。
    fn test_server_connection(&self, _server_url: &str) -> Result<ServerProbeResult, String> {
        Err("当前未接入服务器连通性探测服务".to_owned())
    }

    /// 读取扩展界面偏好配置。
    fn ui_preferences(&self) -> UiExtraPreferences {
        UiExtraPreferences::default()
    }

    /// 保存扩展界面偏好配置。
    fn save_ui_preferences(&self, _prefs: UiExtraPreferences) -> Result<(), String> {
        Ok(())
    }

    /// 安全写入固定无人值守访问密码。
    fn set_unattended_password(&self, _password: &str) -> Result<(), String> {
        Err("当前尚未接入加密 Vault 无人值守密码保存服务".to_owned())
    }

    /// 读取当前全部端口映射规则及其本地监听运行态快照。
    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        Vec::new()
    }

    /// 读取指定设备专属的端口映射规则列表（默认回退全局列表以保向后兼容）。
    fn port_forward_rules_for(&self, _device_id: DeviceId) -> Vec<PortForwardRuleView> {
        self.port_forward_rules()
    }

    /// 检查本地 `127.0.0.1:<local_port>` 当前是否可绑定（由基础设施/组合根探测，避免 UI 直接调 Socket）。
    fn is_local_port_available(&self, local_port: u16) -> bool {
        if local_port < 1024 {
            return false;
        }
        !self
            .port_forward_rules()
            .iter()
            .any(|item| item.rule.bind_port == local_port)
    }

    /// 从偏好端口出发推荐一个当前未冲突的非特权本地监听端口。
    fn recommend_available_local_port(&self, preferred: u16) -> u16 {
        let base = if preferred < 1024 {
            preferred.saturating_add(10_000)
        } else {
            preferred
        };
        for offset in 0..=200u16 {
            let candidate = base.saturating_add(offset);
            if candidate >= 1024 && self.is_local_port_available(candidate) {
                return candidate;
            }
        }
        18080
    }

    /// 新增并立即激活一条本地到远端的 TCP 端口映射规则。
    fn add_port_forward_rule(
        &self,
        _device_id: DeviceId,
        _local_port: u16,
        _remote_host: String,
        _remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        Err("当前尚未接入端口映射隧道服务".to_owned())
    }

    /// 启停指定端口映射规则的本地监听隧道并返回最新状态快照。
    fn toggle_port_forward_rule(
        &self,
        _device_id: DeviceId,
        _rule_id: Uuid,
        _enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        Err("当前尚未接入端口映射隧道服务".to_owned())
    }

    /// 停止并删除指定端口映射规则。
    fn remove_port_forward_rule(&self, _rule_id: Uuid) -> Result<(), String> {
        Err("当前尚未接入端口映射隧道服务".to_owned())
    }

    /// 一键切换并持久化应用自建私有中继地址。
    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        let trimmed = relay_url.trim();
        if trimmed.is_empty() {
            return Err("自建中继地址不能为空".to_owned());
        }
        let mut next = self.settings();
        let expected_revision = next.revision;
        next.relay_policy =
            nndesk_application::ports::transport::RelayPolicy::Custom(vec![trimmed.to_owned()]);
        self.save_settings(next, expected_revision)
    }

    /// 读取本机操作系统的录屏/输入注入/系统音频权限巡检状态。
    fn platform_permission_state(&self) -> PlatformPermissionState {
        PlatformPermissionState {
            screen_capture: PermissionStatus::Granted,
            input_injection: PermissionStatus::Granted,
            audio_capture: PermissionStatus::Granted,
            missing_permissions: Vec::new(),
            guidance: None,
        }
    }

    /// 打开对应权限的操作系统设置面板。
    fn open_permission_settings(&self, _permission: &str) -> Result<(), String> {
        Err("当前平台尚未接入系统权限设置跳转，请手动在系统设置中授予权限".to_owned())
    }

    /// 新增或更新指定设备的快速启动远端应用。
    fn upsert_quick_app(
        &self,
        _device_id: DeviceId,
        _app: QuickLaunchApp,
    ) -> Result<Device, String> {
        Err("当前尚未接入快速启动应用保存服务".to_owned())
    }

    /// 从设备簿移除指定设备的快速启动远端应用。
    fn remove_quick_app(&self, _device_id: DeviceId, _app_id: Uuid) -> Result<Device, String> {
        Err("当前尚未接入快速启动应用删除服务".to_owned())
    }

    /// 查询目标设备已安装的桌面应用列表。
    fn list_remote_installed_apps(
        &self,
        _device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        Ok(Vec::new())
    }

    /// 一键连接并在目标设备上启动指定的快速启动应用。
    fn launch_quick_app(&self, _device_id: DeviceId, _app: QuickLaunchApp) -> Result<(), String> {
        Err("当前尚未接入远程快速启动应用服务".to_owned())
    }

    /// 打开指定设备的独立双栏文件传输窗口。
    fn open_file_transfer_window(&self, _device_id: DeviceId) -> Result<(), String> {
        Err("当前尚未接入独立文件传输窗口".to_owned())
    }

    /// 返回本机主机名。
    fn local_hostname(&self) -> String {
        "本机".to_owned()
    }

    /// 列出本机“此电脑”盘符与常用快捷目录。
    fn list_local_roots(&self) -> Result<FsDirectoryListing, String> {
        Ok(FsDirectoryListing::default())
    }

    /// 列出本机指定目录下的直接子条目。
    fn list_local_dir(&self, _path: &str) -> Result<FsDirectoryListing, String> {
        Ok(FsDirectoryListing::default())
    }

    /// 在本机指定父目录下新建子文件夹。
    fn create_local_dir(&self, _parent_path: &str, _name: &str) -> Result<String, String> {
        Err("当前尚未接入本机目录创建服务".to_owned())
    }

    /// 列出远端设备“此电脑”盘符与常用快捷目录。
    fn list_remote_roots(&self, _device_id: DeviceId) -> Result<FsDirectoryListing, String> {
        Err("当前尚未接入远端文件浏览服务".to_owned())
    }

    /// 列出远端设备指定目录下的直接子条目。
    fn list_remote_dir(
        &self,
        _device_id: DeviceId,
        _path: &str,
    ) -> Result<FsDirectoryListing, String> {
        Err("当前尚未接入远端文件浏览服务".to_owned())
    }

    /// 读取应用内签名自更新状态快照。
    fn update_status(&self) -> UpdateStatusSnapshot {
        UpdateStatusSnapshot::default()
    }

    /// 触发一次异步签名更新清单检查。
    fn check_for_updates(&self) -> Result<(), String> {
        Err("当前构建尚未接入应用内更新服务".to_owned())
    }

    /// 开始下载并校验最近一次检查命中的更新归档包。
    fn download_update(&self) -> Result<(), String> {
        Err("当前无待下载的更新版本".to_owned())
    }

    /// 取消进行中的更新包下载。
    fn cancel_update_download(&self) -> Result<(), String> {
        Ok(())
    }

    /// 应用已完成验签与解压的更新载荷并重启应用。
    fn install_update_and_restart(&self) -> Result<(), String> {
        Err("当前无已就绪的更新包可供安装".to_owned())
    }

    /// 在系统默认浏览器中打开官方 GitHub Releases 发布页。
    fn open_releases_page(&self) -> Result<(), String> {
        Err("当前构建暂不支持直接打开系统浏览器".to_owned())
    }

    /// 在远端设备指定父目录下新建子文件夹。
    fn create_remote_dir(
        &self,
        _device_id: DeviceId,
        _parent_path: &str,
        _name: &str,
    ) -> Result<String, String> {
        Err("当前尚未接入远端目录创建服务".to_owned())
    }

    /// 将选中的本机文件或文件夹上传到远端指定目录。
    fn start_file_upload_to_dir(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
        _remote_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.start_file_upload(device_id, local_paths)
    }

    /// 将选中的远端文件或文件夹下载到本机指定目录。
    fn start_file_download_to_dir(
        &self,
        _device_id: DeviceId,
        _remote_paths: Vec<String>,
        _local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        Err("当前尚未接入远端文件下载服务".to_owned())
    }

    /// 批量暂停全部进行中的传输任务。
    fn pause_all_transfers(&self) -> Result<(), String> {
        Ok(())
    }

    /// 批量恢复全部已暂停的传输任务。
    fn resume_all_transfers(&self) -> Result<(), String> {
        Ok(())
    }

    /// 批量取消全部未完结传输任务。
    fn cancel_all_transfers(&self) -> Result<(), String> {
        Ok(())
    }

    /// 清除已完成/已取消/已失败的历史传输记录。
    fn clear_finished_transfers(&self) -> Result<(), String> {
        Ok(())
    }
}
