//! UI 层与应用层解耦桥接契约：定义主控制台窗口所需的纯同步/无运行时业务端口与共享值对象。
//!
//! 本模块严禁引入 `tokio`、`iroh`、`rusqlite` 或平台系统依赖；桌面端组合根（`nndesk-desktop`）
//! 通过实现 `UiAppBridge`、`SessionCommandBridge` 与 `TerminalSessionBridge` 注入真实服务。
//!
//! @author kongweiguang

use nndesk_proto::{Device, DeviceId, QuickLaunchPreset, SessionId, TransferId, WakeOnLanConfig};
pub use nndesk_proto::{RegistrationError, RegistrationErrorKind};
pub use nndesk_session_core::ports::system::RemoteAppCatalogEntry;
pub use nndesk_session_core::{
    CursorShapeUpdate, DisplayModeDescriptor, HostPlatformCapabilities, InstalledAppDescriptor,
    MacKeyMapping, MacModifierTarget, RemoteFsEntry, RemoteFsEntryKind, SystemControlKind,
    UpdatePhase, UpdateStatusSnapshot,
};
use nndesk_session_core::{
    RemotePowerAction,
    ports::{storage::AppSettings, transport::DiscoveredLanPeer},
};
mod session;
mod session_types;
mod tools_trait;
mod types;
mod types_ext;
pub use session::{
    AudioDeviceItem, SessionCommandBridge, SessionPointerLockMode, ViewerCursorSnapshot,
};
pub use tools_trait::UiAppBridgeTools;
pub use types::{
    AccountSessionSnapshot, AssistAuthMode, ConsoleLinkDiagOutcome, DeviceActionContext,
    DriverChoiceOption, DriverReadiness, FsDirectoryListing, HardwareCodecMode,
    HardwareCodecSettingError, HardwareCodecSource, HardwareCodecStatusSnapshot,
    HostServiceStatusSnapshot, IncomingControllerSession, LocalNetProbeSnapshot, LocalNodeStatus,
    OfferedRemoteFilesSummary, PeripheralDriverSnapshot, PortForwardRuleView, RegistrationMode,
    ServerProbeResult, SessionLaunchRequest, SystemControlAck, TransferProgressItem,
    UiExtraPreferences, VirtualAudioDriverSummary, VirtualDisplayDriverSummary,
};
/// 主控制台窗口业务动作桥接接口，由组合根注入真实 `application` 服务实现。
pub trait UiAppBridge: UiAppBridgeTools {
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
    /// 读取设备簿全部已配对远端设备快照（不包含本机）。
    fn devices(&self) -> Vec<Device>;
    /// 返回侧栏「更多」只读设备信息列表（本机与未折叠的移动端/网页端等主控节点）。
    fn more_devices(&self) -> Vec<nndesk_proto::DeviceInfoItem> {
        Vec::new()
    }
    /// 当本机主机曾被从当前账号解绑时，由用户显式触发重新绑定（rebind: true）。
    fn rebind_local_host(&self) -> Result<(), String> {
        Ok(())
    }
    /// 读取局域网 mDNS 自动发现的同网段节点列表。
    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer>;
    /// 读取当前正在远程控制或观看本机的全部入站会话快照。
    fn incoming_controllers(&self) -> Vec<IncomingControllerSession> {
        Vec::new()
    }
    /// 主动断开单个正在远控本机的入站会话。
    fn disconnect_incoming_controller(&self, _session_id: SessionId) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_no_matching_incoming_session").to_owned())
    }
    /// 主动断开全部正在远控本机的入站会话。
    fn disconnect_all_incoming_controllers(&self) -> Result<(), String> {
        Ok(())
    }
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
    /// 修改本机对外显示的设备名称（同步更新设置、被控编排器、云端注册与 mDNS）。
    fn rename_local_device(&self, new_name: String) -> Result<AppSettings, String> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(crate::i18n::t("common.bridge.err_local_name_empty").to_owned());
        }
        let mut draft = self.settings();
        let rev = draft.revision;
        draft.device_name = trimmed.chars().take(64).collect();
        self.save_settings(draft, rev)
    }
    /// 启动独立远程桌面会话窗口。
    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String>;
    /// 启动独立远程桌面会话窗口并可选在握手 `AuthResult { accepted: true }` 后记住无人值守密码。
    fn open_session_with_options(
        &self,
        request: SessionLaunchRequest,
        _remember_password: bool,
    ) -> Result<(), String> {
        self.open_session(request)
    }
    /// 判断指定设备是否为本地显式保存的跨网/外部设备（不属当前云端账号同步范围）。
    fn is_explicit_local_device(&self, _device_id: &DeviceId) -> bool {
        false
    }
    /// 判断指定设备在加密保险库缓存中是否存有记忆的无人值守访问密码（不含任何明文）。
    fn has_saved_peer_password(&self, _device_id: &DeviceId) -> bool {
        false
    }
    /// 清除指定设备在加密保险库中保存的无人值守访问密码。
    fn clear_saved_peer_password(&self, _device_id: DeviceId) -> Result<(), String> {
        Ok(())
    }
    /// 向离线设备发送 Wake-on-LAN 局域网唤醒魔术包。
    fn wake_device(&self, device_id: DeviceId) -> Result<(), String>;
    /// 在弹窗打开时捕获的身份上下文约束下重命名指定设备并返回更新后的聚合。
    fn rename_device(
        &self,
        device_id: DeviceId,
        new_name: String,
        context: DeviceActionContext,
    ) -> Result<Device, String>;
    /// 切换设备收藏状态并返回更新后的设备聚合。
    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String>;
    /// 将「最近连接」中的票据或 `EndpointId` 加入或取消收藏设备簿。
    fn toggle_recent_target_favorite(&self, _target_input: &str) -> Result<Option<Device>, String> {
        Ok(None)
    }
    /// 在原始身份上下文约束下从设备簿移除指定设备，禁止会话变化后回退本地同名主键。
    fn remove_device(
        &self,
        device_id: DeviceId,
        context: DeviceActionContext,
    ) -> Result<(), String>;
    /// 在原始身份上下文约束下配置或清除 WoL，由桌面组合根严格复核目标作用域。
    fn configure_device_wol(
        &self,
        _device_id: DeviceId,
        _wol: Option<WakeOnLanConfig>,
        _context: DeviceActionContext,
    ) -> Result<Device, String> {
        Err(crate::i18n::t("common.bridge.err_wol_config_unsupported").to_string())
    }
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
    /// 打开指定设备的端口映射管理弹框。
    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String>;
    /// 触发向目标设备上传本地文件。
    fn start_file_upload(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String>;
    /// 取消进行中的文件传输任务。
    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String>;
    /// 暂停/恢复进行中的文件传输任务。
    fn pause_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_transfer_pause_unsupported").to_owned())
    }
    fn resume_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_transfer_resume_unsupported").to_owned())
    }
    /// 重试已失败或已取消的文件传输任务。
    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String>;
    /// 返回指定设备当前活跃远控会话窗口数量。
    fn active_session_count(&self, _device_id: &DeviceId) -> usize {
        0
    }
    /// 聚焦并前置展示指定设备已打开的远控会话窗口。
    fn focus_device_session(&self, _device_id: &DeviceId) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_no_active_device_window").to_owned())
    }
    /// 断开指定设备的全部活跃远控会话并清理窗口与传输资源。
    fn disconnect_device_sessions(&self, _device_id: &DeviceId) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_no_active_session_to_disconnect").to_owned())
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
        Err(crate::i18n::t("common.bridge.err_server_client_unconfigured_login").to_owned())
    }
    /// 在自建 `nndesk-server` 注册新账号并登录；邀请注册时携带可选邀请码。
    fn register_account(
        &self,
        _server_url: &str,
        _username: &str,
        _password: &str,
        _invite_code: Option<&str>,
    ) -> Result<AccountSessionSnapshot, RegistrationError> {
        Err(RegistrationError::other(crate::i18n::t(
            "common.bridge.err_server_client_unconfigured_register",
        )))
    }
    /// 退出当前自建服务器账号并清理本地会话令牌。
    fn logout_account(&self) -> Result<(), String> {
        Ok(())
    }
    /// 立即向自建服务器同步账号下已绑定设备列表，返回同步到的设备数量。
    fn sync_account_devices(&self) -> Result<usize, String> {
        Err(crate::i18n::t("common.bridge.err_sign_in_before_sync").to_owned())
    }
    /// 探测自建 `nndesk-server` HTTP 连通性、往返延迟与中继节点状态。
    fn test_server_connection(&self, _server_url: &str) -> Result<ServerProbeResult, String> {
        Err(crate::i18n::t("common.bridge.err_server_probe_unavailable").to_owned())
    }
    /// 只读探测自建 `nndesk-server` 注册策略（`registration_mode`）与内置中继通告；
    /// 严禁修改本地中继偏好、持久化会话或接管证书提示。
    fn probe_server_registration_policy(
        &self,
        _server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        Err(crate::i18n::t("common.bridge.err_registration_policy_probe_unavailable").to_owned())
    }
    /// 读取扩展界面偏好配置。
    fn ui_preferences(&self) -> UiExtraPreferences {
        UiExtraPreferences::default()
    }
    /// 保存扩展界面偏好配置。
    fn save_ui_preferences(&self, _prefs: UiExtraPreferences) -> Result<(), String> {
        Ok(())
    }
    /// 读取当前本机硬件编解码加速运行态及显卡驱动异常保护降级快照。
    fn hardware_codec_status(&self) -> HardwareCodecStatusSnapshot {
        HardwareCodecStatusSnapshot::default()
    }
    /// 在隔离探针中强制重新检测本机硬件编解码能力，并同步更新桌面端与系统服务能力声明。
    fn reprobe_hardware_codecs(&self) -> Result<HardwareCodecStatusSnapshot, String> {
        Ok(self.hardware_codec_status())
    }
    /// 协调持久化用户「硬件编解码加速」开关偏好并同步本机/后台系统服务；默认测试桩仅落盘偏好。
    fn set_hardware_codec_enabled(
        &self,
        enabled: bool,
    ) -> Result<HardwareCodecStatusSnapshot, HardwareCodecSettingError> {
        let mut prefs = self.ui_preferences();
        prefs.hardware_codec_enabled = enabled;
        self.save_ui_preferences(prefs)
            .map_err(HardwareCodecSettingError::local)?;
        Ok(self.hardware_codec_status())
    }
    /// 查询本机是否已配置固定无人值守密码（0ms 内存/快照查询；不返回密码明文）。
    fn unattended_password_configured(&self) -> bool {
        false
    }
    /// 安全写入固定无人值守访问密码。
    fn set_unattended_password(&self, _password: &str) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_vault_unattended_unavailable").to_owned())
    }
    /// 带操作 ID 提交无人值守密码；返回 `true` 表示已同步完成，`false` 表示等待异步回执。
    /// 默认桥接沿用同步旧接口，桌面端再覆盖为 GUI 异步、测试线程同步的实现。
    fn set_unattended_password_with_operation(
        &self,
        _operation_id: u64,
        password: &str,
    ) -> Result<bool, String> {
        self.set_unattended_password(password).map(|_| true)
    }
    /// 清除无人值守密码，并在需要时于同一后端事务中将外部验证方式回退为仅临时验证码。
    fn clear_unattended_password_with_operation(
        &self,
        operation_id: u64,
        _fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        self.set_unattended_password_with_operation(operation_id, "")
    }
    /// 一键切换并持久化应用自建私有中继地址。
    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        let trimmed = relay_url.trim();
        if trimmed.is_empty() {
            return Err(crate::i18n::t("common.bridge.err_custom_relay_empty").to_owned());
        }
        let mut next = self.settings();
        let expected_revision = next.revision;
        next.relay_policy =
            nndesk_session_core::ports::transport::RelayPolicy::Custom(vec![trimmed.to_owned()]);
        self.save_settings(next, expected_revision)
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
}
