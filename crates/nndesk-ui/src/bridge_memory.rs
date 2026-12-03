//! 内存态 `UiAppBridge` 实现：用于集成测试与无网络环境下的真实领域状态闭环验证。
//!
//! 所有校验、状态机转移与 revision 乐观锁均真实执行，不伪造成功态。
//!
//! @author kongweiguang

use std::{collections::HashMap, sync::Mutex};

use chrono::Utc;
use nndesk_application::{
    RemotePowerAction,
    ports::{
        storage::AppSettings,
        system::{PermissionStatus, PlatformPermissionState},
        transport::{DiscoveredLanPeer, RelayPolicy},
    },
};
use nndesk_domain::{
    DEFAULT_TRANSFER_CHUNK_SIZE, Device, DeviceId, EndpointIdentity, QuickLaunchApp,
    QuickLaunchPreset, TransferDirection, TransferId, TransferState, TransferTask,
    TransferTaskSpec, TransportPathKind,
};

use super::{
    AccountSessionSnapshot, FsDirectoryListing, InstalledAppDescriptor, LocalNodeStatus,
    PortForwardRuleView, RemoteFsEntry, RemoteFsEntryKind, ServerProbeResult, SessionLaunchRequest,
    TransferProgressItem, UiAppBridge, UiExtraPreferences,
};
use uuid::Uuid;

#[path = "bridge_memory_ext.rs"]
mod ext;

/// 内存态主控制台桥接实现，支持断言剪贴板、会话发起及设置乐观锁错误路径。
pub struct InMemoryUiBridge {
    state: Mutex<InMemoryBridgeState>,
}

pub(super) struct InMemoryBridgeState {
    pub(super) node_status: LocalNodeStatus,
    pub(super) share_ticket: String,
    pub(super) temporary_pin: String,
    pub(super) pin_counter: u32,
    pub(super) devices: Vec<Device>,
    pub(super) lan_peers: Vec<DiscoveredLanPeer>,
    pub(super) transfers: Vec<TransferProgressItem>,
    pub(super) port_forward_rules: Vec<PortForwardRuleView>,
    pub(super) settings: AppSettings,
    pub(super) last_copied: Option<String>,
    pub(super) launched_sessions: Vec<SessionLaunchRequest>,
    pub(super) active_sessions: HashMap<DeviceId, usize>,
    pub(super) recent_assist_targets: Vec<String>,
    pub(super) account: AccountSessionSnapshot,
    pub(super) ui_prefs: UiExtraPreferences,
    pub(super) unattended_password_configured: bool,
    pub(super) fail_next_settings_save: Option<String>,
    pub(super) permission_state: PlatformPermissionState,
    pub(super) opened_permission_settings: Vec<String>,
    pub(super) remote_installed_apps: Vec<InstalledAppDescriptor>,
    pub(super) launched_quick_apps: Vec<(DeviceId, QuickLaunchApp)>,
    pub(super) local_hostname: String,
    pub(super) local_fs: HashMap<String, Vec<RemoteFsEntry>>,
    pub(super) remote_fs: HashMap<String, Vec<RemoteFsEntry>>,
}

impl InMemoryUiBridge {
    /// 按给定本机节点标识、设备列表、局域网发现列表与设置创建内存桥接实例。
    pub fn new(
        local_endpoint: EndpointIdentity,
        devices: Vec<Device>,
        lan_peers: Vec<DiscoveredLanPeer>,
        settings: AppSettings,
    ) -> Self {
        let share_ticket = format!("nnd1:{}", local_endpoint.as_str());
        Self {
            state: Mutex::new(InMemoryBridgeState {
                node_status: LocalNodeStatus::ready_direct(local_endpoint),
                share_ticket,
                temporary_pin: "847291".to_owned(),
                pin_counter: 1,
                devices,
                lan_peers,
                transfers: Vec::new(),
                port_forward_rules: Vec::new(),
                settings,
                last_copied: None,
                launched_sessions: Vec::new(),
                active_sessions: HashMap::new(),
                recent_assist_targets: Vec::new(),
                account: AccountSessionSnapshot::default(),
                ui_prefs: UiExtraPreferences::default(),
                unattended_password_configured: false,
                fail_next_settings_save: None,
                permission_state: PlatformPermissionState {
                    screen_capture: PermissionStatus::Granted,
                    input_injection: PermissionStatus::Granted,
                    audio_capture: PermissionStatus::Granted,
                    missing_permissions: Vec::new(),
                    guidance: None,
                },
                opened_permission_settings: Vec::new(),
                remote_installed_apps: ext::default_remote_installed_apps(),
                launched_quick_apps: Vec::new(),
                local_hostname: "NNDesk-Local-PC".to_owned(),
                local_fs: ext::default_local_fs(),
                remote_fs: ext::default_remote_fs(),
            }),
        }
    }

    /// 注入平台权限巡检快照，供测试验证远程协助页权限引导条的显示与授权后自动消失。
    pub fn set_permission_state(&self, state: PlatformPermissionState) {
        if let Ok(mut guard) = self.state.lock() {
            guard.permission_state = state;
        }
    }

    /// 返回测试期间通过 `open_permission_settings` 请求打开的系统权限标识列表。
    pub fn opened_permission_settings(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|guard| guard.opened_permission_settings.clone())
            .unwrap_or_default()
    }

    /// 读取最近一次经桥接复制到剪贴板的文本，供测试断言交互闭环。
    pub fn last_copied(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.last_copied.clone())
    }

    /// 读取已经发起的全部远程会话请求记录。
    pub fn launched_sessions(&self) -> Vec<SessionLaunchRequest> {
        self.state
            .lock()
            .map(|guard| guard.launched_sessions.clone())
            .unwrap_or_default()
    }

    /// 注入下一次保存设置时的错误原因，用于验证设置页异常提示与草稿保留。
    pub fn inject_settings_save_error(&self, message: Option<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.fail_next_settings_save = message;
        }
    }

    /// 覆盖内存桥接返回的远端已安装应用列表，供测试验证快速启动应用挑选与空态提示。
    pub fn set_remote_installed_apps(&self, apps: Vec<InstalledAppDescriptor>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.remote_installed_apps = apps;
        }
    }

    /// 读取测试期间经 `launch_quick_app` 触发的全部快速启动调用记录。
    pub fn launched_quick_apps(&self) -> Vec<(DeviceId, QuickLaunchApp)> {
        self.state
            .lock()
            .map(|guard| guard.launched_quick_apps.clone())
            .unwrap_or_default()
    }

    /// 将指定内存传输任务推进到 `InProgress` 并写入已传字节与吞吐率，供暂停/恢复/批量控制测试使用。
    pub fn advance_transfer_to_in_progress(
        &self,
        transfer_id: TransferId,
        transferred_bytes: u64,
        throughput_bytes_per_sec: u64,
    ) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let item = guard
            .transfers
            .iter_mut()
            .find(|entry| entry.task.id == transfer_id)
            .ok_or_else(|| "未找到目标传输任务".to_owned())?;
        let now = Utc::now();
        if item.task.state == TransferState::Queued {
            item.task
                .transition_to(TransferState::InProgress, now)
                .map_err(|err| err.to_string())?;
        }
        item.task
            .record_progress(transferred_bytes, now)
            .map_err(|err| err.to_string())?;
        item.throughput_bytes_per_sec = throughput_bytes_per_sec;
        Ok(())
    }

    /// 将指定内存传输任务依状态机严格经 `Verifying` 推进至 `Completed` 终态，供清除完结测试使用。
    pub fn complete_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let item = guard
            .transfers
            .iter_mut()
            .find(|entry| entry.task.id == transfer_id)
            .ok_or_else(|| "未找到目标传输任务".to_owned())?;
        let now = Utc::now();
        if item.task.state == TransferState::Queued {
            item.task
                .transition_to(TransferState::InProgress, now)
                .map_err(|err| err.to_string())?;
        }
        let total = item.task.total_bytes;
        item.task
            .record_progress(total, now)
            .map_err(|err| err.to_string())?;
        item.task
            .transition_to(TransferState::Verifying, now)
            .map_err(|err| err.to_string())?;
        item.task
            .finish_verification([7u8; 32], now)
            .map_err(|err| err.to_string())?;
        item.throughput_bytes_per_sec = 0;
        Ok(())
    }
}

impl UiAppBridge for InMemoryUiBridge {
    /// 返回内存态本机 P2P 节点摘要。
    fn local_node_status(&self) -> LocalNodeStatus {
        self.state
            .lock()
            .map(|guard| guard.node_status.clone())
            .unwrap_or_else(|_| {
                let fallback = EndpointIdentity::parse("nnd1local0000")
                    .unwrap_or_else(|_| unreachable!("静态标识满足长度与字符集约束"));
                LocalNodeStatus::ready_direct(fallback)
            })
    }

    /// 返回当前本机协助票据。
    fn local_share_ticket(&self) -> String {
        self.state
            .lock()
            .map(|guard| guard.share_ticket.clone())
            .unwrap_or_default()
    }

    /// 返回当前临时 6 位 PIN。
    fn local_temporary_pin(&self) -> String {
        self.state
            .lock()
            .map(|guard| guard.temporary_pin.clone())
            .unwrap_or_default()
    }

    /// 确定性轮换临时 6 位 PIN，便于测试与演示稳定验证。
    fn refresh_temporary_pin(&self) -> Result<String, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        guard.pin_counter = guard.pin_counter.wrapping_add(1);
        let value = (100_000u32 + (guard.pin_counter.wrapping_mul(173_205) % 900_000)) % 1_000_000;
        let pin = format!("{value:06}");
        guard.temporary_pin = pin.clone();
        Ok(pin)
    }

    /// 记录复制内容以模拟系统剪贴板写入。
    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        guard.last_copied = Some(text.to_owned());
        Ok(())
    }

    /// 返回内存设备列表快照。
    fn devices(&self) -> Vec<Device> {
        self.state
            .lock()
            .map(|guard| guard.devices.clone())
            .unwrap_or_default()
    }

    /// 返回内存 mDNS 节点列表快照。
    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        self.state
            .lock()
            .map(|guard| guard.lan_peers.clone())
            .unwrap_or_default()
    }

    /// 返回当前传输任务进度快照。
    fn transfers(&self) -> Vec<TransferProgressItem> {
        self.state
            .lock()
            .map(|guard| guard.transfers.clone())
            .unwrap_or_default()
    }

    /// 返回当前设置快照。
    fn settings(&self) -> AppSettings {
        self.state
            .lock()
            .map(|guard| guard.settings.clone())
            .unwrap_or_default()
    }

    /// 执行带 revision 校验的设置更新，并在发生版本冲突或注入故障时保留磁盘原值。
    fn save_settings(
        &self,
        mut draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        if let Some(err) = guard.fail_next_settings_save.take() {
            return Err(err);
        }
        if guard.settings.revision != expected_revision {
            return Err(format!(
                "配置版本冲突（期望 {}，当前 {}），请重试",
                expected_revision, guard.settings.revision
            ));
        }
        if matches!(&draft.relay_policy, RelayPolicy::Custom(urls) if urls.is_empty()) {
            return Err("自定义私有中继列表不能为空".to_owned());
        }
        draft.revision = expected_revision.saturating_add(1);
        guard.settings = draft.clone();
        Ok(draft)
    }

    /// 记录会话发起请求并累计设备活跃会话计数，确保 UI 发起与连接态具备可断言闭环。
    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String> {
        if request.target_input.trim().is_empty() && request.device_id.is_none() {
            return Err("请输入对端 EndpointId 或协助票据".to_owned());
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        if let Some(device_id) = request.device_id {
            *guard.active_sessions.entry(device_id).or_insert(0) += 1;
        }
        guard.launched_sessions.push(request);
        Ok(())
    }

    /// 校验目标设备是否配置了 WoL MAC 地址，缺失时返回可读中文提示。
    fn wake_device(&self, device_id: DeviceId) -> Result<(), String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let device = guard
            .devices
            .iter()
            .find(|item| item.id == device_id)
            .ok_or_else(|| "未找到目标设备".to_owned())?;
        if device.wol.is_none() {
            return Err("该设备尚未配置 Wake-on-LAN MAC 地址".to_owned());
        }
        Ok(())
    }

    /// 调用领域聚合 `rename` 校验并更新设备名称。
    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let device = guard
            .devices
            .iter_mut()
            .find(|item| item.id == device_id)
            .ok_or_else(|| "未找到目标设备".to_owned())?;
        device
            .rename(new_name, Utc::now())
            .map_err(|err| err.to_string())?;
        Ok(device.clone())
    }

    /// 切换指定设备的收藏标记。
    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let device = guard
            .devices
            .iter_mut()
            .find(|item| item.id == device_id)
            .ok_or_else(|| "未找到目标设备".to_owned())?;
        device.favorite = !device.favorite;
        device.updated_at = Utc::now();
        Ok(device.clone())
    }

    /// 移除指定设备。
    fn remove_device(&self, device_id: DeviceId) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let before = guard.devices.len();
        guard.devices.retain(|item| item.id != device_id);
        if guard.devices.len() == before {
            return Err("未找到目标设备".to_owned());
        }
        Ok(())
    }

    /// 新增或覆盖指定设备的快速启动预设。
    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let device = guard
            .devices
            .iter_mut()
            .find(|item| item.id == device_id)
            .ok_or_else(|| "未找到目标设备".to_owned())?;
        device
            .upsert_preset(preset, Utc::now())
            .map_err(|err| err.to_string())?;
        Ok(device.clone())
    }

    /// 校验设备存在后返回电源动作受理状态。
    fn send_power_action(
        &self,
        device_id: DeviceId,
        _action: RemotePowerAction,
    ) -> Result<(), String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        if !guard.devices.iter().any(|item| item.id == device_id) {
            return Err("未找到目标设备".to_owned());
        }
        Ok(())
    }

    /// 校验设备存在后受理远端终端通道请求。
    fn open_terminal(&self, device_id: DeviceId) -> Result<(), String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        if !guard.devices.iter().any(|item| item.id == device_id) {
            return Err("未找到目标设备".to_owned());
        }
        Ok(())
    }

    /// 校验设备存在后受理端口映射管理请求。
    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        if !guard.devices.iter().any(|item| item.id == device_id) {
            return Err("未找到目标设备".to_owned());
        }
        Ok(())
    }

    /// 将传入路径构造为排队中的 `TransferTask`，空列表返回提示让组合根打开选择器。
    fn start_file_upload(
        &self,
        _device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String> {
        if local_paths.is_empty() {
            return Err("请在桌面端选择至少一个待发送文件".to_owned());
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let now = Utc::now();
        let mut created = Vec::new();
        for path in local_paths {
            let file_name = path
                .rsplit(['/', '\\'])
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or("file.bin")
                .to_owned();
            let task = TransferTask::new(
                TransferTaskSpec {
                    direction: TransferDirection::Upload,
                    file_name: file_name.clone(),
                    local_path: path,
                    remote_path: format!("Downloads/{file_name}"),
                    total_bytes: 1_048_576,
                    chunk_size: DEFAULT_TRANSFER_CHUNK_SIZE,
                    expected_blake3: None,
                },
                now,
            )
            .map_err(|err| err.to_string())?;
            let item = TransferProgressItem {
                task,
                throughput_bytes_per_sec: 0,
                path_kind: TransportPathKind::DirectLan,
            };
            guard.transfers.push(item.clone());
            created.push(item);
        }
        Ok(created)
    }

    /// 将指定传输任务推进到 `Cancelled` 终态。
    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let item = guard
            .transfers
            .iter_mut()
            .find(|entry| entry.task.id == transfer_id)
            .ok_or_else(|| "未找到目标传输任务".to_owned())?;
        item.task
            .transition_to(TransferState::Cancelled, Utc::now())
            .map_err(|err| err.to_string())
    }

    /// 将进行中的传输任务推进到 `Paused` 态。
    fn pause_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let item = guard
            .transfers
            .iter_mut()
            .find(|entry| entry.task.id == transfer_id)
            .ok_or_else(|| "未找到目标传输任务".to_owned())?;
        item.task
            .transition_to(TransferState::Paused, Utc::now())
            .map_err(|err| err.to_string())
    }

    /// 将已暂停的传输任务恢复为 `InProgress` 态。
    fn resume_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let item = guard
            .transfers
            .iter_mut()
            .find(|entry| entry.task.id == transfer_id)
            .ok_or_else(|| "未找到目标传输任务".to_owned())?;
        item.task
            .transition_to(TransferState::InProgress, Utc::now())
            .map_err(|err| err.to_string())
    }

    /// 为失败或取消的传输任务创建一条新的排队重传任务。
    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        let previous = guard
            .transfers
            .iter()
            .find(|entry| entry.task.id == transfer_id)
            .cloned()
            .ok_or_else(|| "未找到目标传输任务".to_owned())?;
        let retried = TransferTask::new(
            TransferTaskSpec {
                direction: previous.task.direction,
                file_name: previous.task.file_name,
                local_path: previous.task.local_path,
                remote_path: previous.task.remote_path,
                total_bytes: previous.task.total_bytes,
                chunk_size: previous.task.chunk_size,
                expected_blake3: previous.task.expected_blake3,
            },
            Utc::now(),
        )
        .map_err(|err| err.to_string())?;
        let item = TransferProgressItem {
            task: retried,
            throughput_bytes_per_sec: 0,
            path_kind: previous.path_kind,
        };
        guard.transfers.push(item.clone());
        Ok(item)
    }

    /// 返回指定设备在内存桥接中的活跃会话数。
    fn active_session_count(&self, device_id: &DeviceId) -> usize {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.active_sessions.get(device_id).copied())
            .unwrap_or(0)
    }

    /// 模拟前置聚焦已有远控窗口，存在活跃会话时返回成功。
    fn focus_device_session(&self, device_id: &DeviceId) -> Result<(), String> {
        let count = self.active_session_count(device_id);
        if count == 0 {
            return Err("当前未找到该设备的活跃远控窗口".to_owned());
        }
        Ok(())
    }

    /// 断开并清零指定设备的内存活跃会话计数。
    fn disconnect_device_sessions(&self, device_id: &DeviceId) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        if guard.active_sessions.remove(device_id).unwrap_or(0) == 0 {
            return Err("当前无活跃远控会话可断开".to_owned());
        }
        Ok(())
    }

    /// 读取内存保存的最近远程协助目标列表。
    fn recent_assist_targets(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|guard| guard.recent_assist_targets.clone())
            .unwrap_or_default()
    }

    /// 写入内存最近远程协助目标列表，便于断言持久化调用链。
    fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        guard.recent_assist_targets = targets;
        Ok(())
    }

    /// 返回内存态账号登录与同步快照。
    fn account_snapshot(&self) -> AccountSessionSnapshot {
        self.state
            .lock()
            .map(|guard| guard.account.clone())
            .unwrap_or_default()
    }

    /// 校验服务器地址、用户名与密码并建立内存态账号会话。
    fn login_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::login_account(&mut guard, server_url, username, password)
    }

    /// 校验字段并在内存态完成新账号注册登录。
    fn register_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        if password.len() < 6 {
            return Err("密码长度至少为 6 位".to_owned());
        }
        self.login_account(server_url, username, password)
    }

    /// 退出内存态账号会话并恢复未登录状态。
    fn logout_account(&self) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::logout_account(&mut guard);
        Ok(())
    }

    /// 模拟立即同步账号下设备并返回已同步设备数。
    fn sync_account_devices(&self) -> Result<usize, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::sync_account_devices(&mut guard)
    }

    /// 校验自建服务器地址格式并返回模拟探测延迟。
    fn test_server_connection(&self, server_url: &str) -> Result<ServerProbeResult, String> {
        ext::test_server_connection(server_url)
    }

    /// 读取内存态扩展界面偏好。
    fn ui_preferences(&self) -> UiExtraPreferences {
        self.state
            .lock()
            .map(|guard| guard.ui_prefs.clone())
            .unwrap_or_default()
    }

    /// 保存内存态扩展界面偏好，并同步未登录快照中的服务器地址。
    fn save_ui_preferences(&self, prefs: UiExtraPreferences) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::save_ui_preferences(&mut guard, prefs);
        Ok(())
    }

    /// 校验并记录无人值守固定密码已配置状态（绝不保留明文）。
    fn set_unattended_password(&self, password: &str) -> Result<(), String> {
        if password.len() < 6 {
            return Err("无人值守密码长度至少为 6 位".to_owned());
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        guard.unattended_password_configured = true;
        Ok(())
    }

    /// 返回内存态端口映射规则列表快照。
    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        self.state
            .lock()
            .map(|guard| guard.port_forward_rules.clone())
            .unwrap_or_default()
    }

    /// 校验并在内存态新增一条本地到远端 TCP 端口映射规则。
    fn add_port_forward_rule(
        &self,
        device_id: DeviceId,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::add_port_forward_rule(&mut guard, device_id, local_port, remote_host, remote_port)
    }

    /// 启停内存态端口映射规则并同步活跃监听地址。
    fn toggle_port_forward_rule(
        &self,
        device_id: DeviceId,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::toggle_port_forward_rule(&mut guard, device_id, rule_id, enabled)
    }

    /// 从内存态移除指定端口映射规则。
    fn remove_port_forward_rule(&self, rule_id: Uuid) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::remove_port_forward_rule(&mut guard, rule_id)
    }

    /// 一键切换内存态中继策略为指定自建私有中继并递增配置修订号。
    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::apply_custom_relay(&mut guard, relay_url)
    }

    /// 返回内存态系统权限巡检状态。
    fn platform_permission_state(&self) -> PlatformPermissionState {
        self.state
            .lock()
            .map(|guard| guard.permission_state.clone())
            .unwrap_or_default()
    }

    /// 记录测试请求打开的权限面板名称，便于断言权限引导按钮闭环。
    fn open_permission_settings(&self, permission: &str) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        guard.opened_permission_settings.push(permission.to_owned());
        Ok(())
    }

    /// 新增或更新指定设备的快速启动远端应用。
    fn upsert_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<Device, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::upsert_quick_app(&mut guard, device_id, app)
    }

    /// 从设备簿移除指定设备的快速启动远端应用。
    fn remove_quick_app(&self, device_id: DeviceId, app_id: Uuid) -> Result<Device, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::remove_quick_app(&mut guard, device_id, app_id)
    }

    /// 查询内存态模拟的远端已安装桌面应用列表。
    fn list_remote_installed_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::list_remote_installed_apps(&guard, device_id)
    }

    /// 校验设备与应用合法性并在内存态记录一次快速启动拉起事件。
    fn launch_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::launch_quick_app(&mut guard, device_id, app)
    }

    /// 返回内存态模拟的本机主机名。
    fn local_hostname(&self) -> String {
        self.state
            .lock()
            .map(|guard| guard.local_hostname.clone())
            .unwrap_or_else(|_| "本机".to_owned())
    }

    /// 列出内存态模拟的本机「此电脑」盘符与快捷目录。
    fn list_local_roots(&self) -> Result<FsDirectoryListing, String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::list_fs_dir(&guard.local_fs, "")
    }

    /// 列出内存态模拟的本机指定目录子条目。
    fn list_local_dir(&self, path: &str) -> Result<FsDirectoryListing, String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::list_fs_dir(&guard.local_fs, path)
    }

    /// 在内存态模拟的本机指定父目录下新建子文件夹。
    fn create_local_dir(&self, parent_path: &str, name: &str) -> Result<String, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::create_fs_dir(&mut guard.local_fs, parent_path, name)
    }

    /// 列出内存态模拟的远端设备「此电脑」盘符与快捷目录。
    fn list_remote_roots(&self, device_id: DeviceId) -> Result<FsDirectoryListing, String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        if !guard.devices.iter().any(|item| item.id == device_id) {
            return Err("未找到目标设备".to_owned());
        }
        ext::list_fs_dir(&guard.remote_fs, "")
    }

    /// 列出内存态模拟的远端设备指定目录子条目。
    fn list_remote_dir(
        &self,
        device_id: DeviceId,
        path: &str,
    ) -> Result<FsDirectoryListing, String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        if !guard.devices.iter().any(|item| item.id == device_id) {
            return Err("未找到目标设备".to_owned());
        }
        ext::list_fs_dir(&guard.remote_fs, path)
    }

    /// 在内存态模拟的远端设备指定父目录下新建子文件夹。
    fn create_remote_dir(
        &self,
        device_id: DeviceId,
        parent_path: &str,
        name: &str,
    ) -> Result<String, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        if !guard.devices.iter().any(|item| item.id == device_id) {
            return Err("未找到目标设备".to_owned());
        }
        ext::create_fs_dir(&mut guard.remote_fs, parent_path, name)
    }

    /// 将选中的本机文件排队上传至远端指定目录。
    fn start_file_upload_to_dir(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
        remote_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::enqueue_dir_transfers(
            &mut guard,
            device_id,
            TransferDirection::Upload,
            local_paths,
            remote_dir,
        )
    }

    /// 将选中的远端文件排队下载至本机指定目录。
    fn start_file_download_to_dir(
        &self,
        device_id: DeviceId,
        remote_paths: Vec<String>,
        local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::enqueue_dir_transfers(
            &mut guard,
            device_id,
            TransferDirection::Download,
            remote_paths,
            local_dir,
        )
    }

    /// 批量暂停内存态全部进行中的传输任务。
    fn pause_all_transfers(&self) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::pause_all_transfers(&mut guard);
        Ok(())
    }

    /// 批量恢复内存态全部已暂停的传输任务。
    fn resume_all_transfers(&self) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::resume_all_transfers(&mut guard);
        Ok(())
    }

    /// 批量取消内存态全部未完结的传输任务。
    fn cancel_all_transfers(&self) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::cancel_all_transfers(&mut guard);
        Ok(())
    }

    /// 清除内存态全部已完结（完成/取消/失败）传输记录。
    fn clear_finished_transfers(&self) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "内部状态锁不可用".to_owned())?;
        ext::clear_finished_transfers(&mut guard);
        Ok(())
    }
}
