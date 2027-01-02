//! UI 扩展工具与宿主能力桥接子契约（`UiAppBridgeTools`）。
//!
//! 作为 `UiAppBridge` 的 supertrait 拆离自 `bridge/mod.rs` 以保持单文件 `<= 500` 行，
//! 聚合端口映射、快速启动应用、文件浏览器、自更新、外设驱动、链路诊断与后台服务端口；
//! 既有 `&dyn UiAppBridge` / `Arc<dyn UiAppBridge>` 调用点零改动。
//!
//! @author kongweiguang

use std::collections::HashMap;

use nndesk_proto::{Device, DeviceId, QuickAppLaunchMode, QuickLaunchApp};
use nndesk_session_core::{
    InstalledAppDescriptor, LinkDiagReport, PeerNetEnvSnapshot,
    ports::system::{PermissionStatus, PlatformPermissionState, RemoteAppCatalogEntry},
};
use uuid::Uuid;

use super::{
    ConsoleLinkDiagOutcome, FsDirectoryListing, HostServiceStatusSnapshot, LocalNetProbeSnapshot,
    PeripheralDriverSnapshot, PortForwardRuleView, TransferProgressItem, UpdateStatusSnapshot,
    types,
};

/// 主控制台扩展工具与宿主机能力桥接子接口，由 `UiAppBridge` 继承以维持统一动态分发入口。
pub trait UiAppBridgeTools: Send + Sync {
    /// 未实现专用目录时明确拒绝，避免把不可独立附着的应用展示为可选项。
    fn list_remote_standalone_apps(
        &self,
        _device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        Err(crate::i18n::t("common.bridge.err_remote_app_catalog_unsupported").to_owned())
    }
    /// 旧桥也能提供稳定标识，不能凭空补全窗口或运行状态。
    fn list_remote_apps_v2(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        self.list_remote_installed_apps(device_id)
            .map(|apps| apps.into_iter().map(Into::into).collect())
    }
    /// 缺少图标能力时保留语义图标，不将可选能力当作目录错误。
    fn fetch_remote_app_icons(
        &self,
        _device_id: DeviceId,
        _paths: Vec<String>,
    ) -> Result<HashMap<String, Vec<u8>>, String> {
        Ok(HashMap::new())
    }
    /// 批量保存必须整体提交，旧桥不可循环单写制造部分成功。
    fn batch_add_quick_apps(
        &self,
        _device_id: DeviceId,
        _mode: QuickAppLaunchMode,
        _apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, String> {
        Err(crate::i18n::t("common.bridge.err_batch_add_apps_unsupported").into())
    }
    /// 仅传当前模式的行主键，避免覆盖另一模式的并发修改。
    fn reorder_quick_apps(
        &self,
        _device_id: DeviceId,
        _mode: QuickAppLaunchMode,
        _ordered_ids: Vec<Uuid>,
    ) -> Result<Device, String> {
        Err(crate::i18n::t("common.bridge.err_reorder_apps_unsupported").into())
    }
    /// 设备偏好独立于应用列表，空列表也需记忆。
    fn set_device_last_app_tab(
        &self,
        _device_id: DeviceId,
        _mode: QuickAppLaunchMode,
    ) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_save_app_tab_unsupported").into())
    }
    /// 单独窗口不可隐式降级成整桌面会话。
    fn launch_standalone_app(
        &self,
        _device_id: DeviceId,
        _app: QuickLaunchApp,
    ) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_standalone_app_unavailable").into())
    }
    /// 读取当前全部端口映射规则及其本地监听运行态快照。
    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        Vec::new()
    }
    /// 读取指定设备专属的端口映射规则列表（默认回退全局列表以保向后兼容）。
    fn port_forward_rules_for(&self, _device_id: DeviceId) -> Vec<PortForwardRuleView> {
        self.port_forward_rules()
    }
    /// 检查本地 `127.0.0.1:<local_port>` 当前是否可绑定。
    fn is_local_port_available(&self, local_port: u16) -> bool {
        local_port >= 1024
            && !self
                .port_forward_rules()
                .iter()
                .any(|item| item.rule.bind_port == local_port)
    }
    /// 从偏好端口出发推荐一个当前未冲突的非特权本地监听端口。
    fn recommend_available_local_port(&self, preferred: u16) -> u16 {
        types::recommend_nonprivileged_port(preferred, |port| self.is_local_port_available(port))
    }
    /// 新增并立即激活一条本地到远端的 TCP 端口映射规则。
    fn add_port_forward_rule(
        &self,
        _device_id: DeviceId,
        _local_port: u16,
        _remote_host: String,
        _remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        Err(crate::i18n::t("common.bridge.err_port_forward_unavailable").to_owned())
    }
    /// 新增并立即激活一条可选自定义规则名称的本地到远端 TCP 端口映射规则（默认回退 `add_port_forward_rule`）。
    fn add_port_forward_rule_named(
        &self,
        device_id: DeviceId,
        _name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.add_port_forward_rule(device_id, local_port, remote_host, remote_port)
    }
    /// 启停指定端口映射规则的本地监听隧道并返回最新状态快照。
    fn toggle_port_forward_rule(
        &self,
        _device_id: DeviceId,
        _rule_id: Uuid,
        _enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        Err(crate::i18n::t("common.bridge.err_port_forward_unavailable").to_owned())
    }
    /// 停止并删除指定端口映射规则。
    fn remove_port_forward_rule(&self, _rule_id: Uuid) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_port_forward_unavailable").to_owned())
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
        Err(crate::i18n::t("common.bridge.err_permission_settings_unavailable").to_owned())
    }
    /// 新增或更新指定设备的快速启动远端应用。
    fn upsert_quick_app(
        &self,
        _device_id: DeviceId,
        _app: QuickLaunchApp,
    ) -> Result<Device, String> {
        Err(crate::i18n::t("common.bridge.err_quick_app_save_unavailable").to_owned())
    }
    /// 从设备簿移除指定设备的快速启动远端应用。
    fn remove_quick_app(&self, _device_id: DeviceId, _app_id: Uuid) -> Result<Device, String> {
        Err(crate::i18n::t("common.bridge.err_quick_app_remove_unavailable").to_owned())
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
        Err(crate::i18n::t("common.bridge.err_quick_app_launch_unavailable").to_owned())
    }
    /// 打开指定设备的独立双栏文件传输窗口。
    fn open_file_transfer_window(&self, _device_id: DeviceId) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_file_transfer_window_unavailable").to_owned())
    }
    /// 返回本机主机名。
    fn local_hostname(&self) -> String {
        crate::i18n::t("common.local_machine").to_owned()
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
        Err(crate::i18n::t("common.bridge.err_local_mkdir_unavailable").to_owned())
    }
    /// 列出远端设备“此电脑”盘符与常用快捷目录。
    fn list_remote_roots(&self, _device_id: DeviceId) -> Result<FsDirectoryListing, String> {
        Err(crate::i18n::t("common.bridge.err_remote_fs_browse_unavailable").to_owned())
    }
    /// 列出远端设备指定目录下的直接子条目。
    fn list_remote_dir(
        &self,
        _device_id: DeviceId,
        _path: &str,
    ) -> Result<FsDirectoryListing, String> {
        Err(crate::i18n::t("common.bridge.err_remote_fs_browse_unavailable").to_owned())
    }
    /// 读取应用内签名自更新状态快照。
    fn update_status(&self) -> UpdateStatusSnapshot {
        UpdateStatusSnapshot::default()
    }
    /// 触发一次异步签名更新清单检查。
    fn check_for_updates(&self) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_update_service_unavailable").to_owned())
    }
    /// 开始下载并校验最近一次检查命中的更新归档包。
    fn download_update(&self) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_no_update_to_download").to_owned())
    }
    /// 取消进行中的更新包下载。
    fn cancel_update_download(&self) -> Result<(), String> {
        Ok(())
    }
    /// 应用已完成验签与解压的更新载荷并重启应用。
    fn install_update_and_restart(&self) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_no_update_ready_to_install").to_owned())
    }
    /// 在系统默认浏览器中打开官方 GitHub Releases 发布页。
    fn open_releases_page(&self) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_open_browser_unsupported").to_owned())
    }
    /// 读取本机虚拟显示器与虚拟麦克风驱动的只读健康状态快照。
    fn peripheral_driver_snapshot(&self) -> PeripheralDriverSnapshot {
        PeripheralDriverSnapshot::default()
    }
    /// 主动重新探测本机虚拟外设驱动状态并返回最新快照。
    fn refresh_peripheral_drivers(&self) -> Result<PeripheralDriverSnapshot, String> {
        Ok(self.peripheral_driver_snapshot())
    }
    /// 安装或修复随包附带的签名虚拟显示器驱动，返回可读中文结果摘要。
    fn install_virtual_display_driver(&self) -> Result<String, String> {
        Err(crate::i18n::t("common.bridge.err_install_vdd_unsupported").to_owned())
    }
    /// 启用本机已安装的 Steam 官方 WHQL 虚拟音频驱动，返回可读中文结果摘要。
    fn enable_steam_virtual_audio(&self) -> Result<String, String> {
        Err(crate::i18n::t("common.bridge.err_enable_steam_audio_unsupported").to_owned())
    }
    /// 在系统默认浏览器中安全打开受控的外部驱动获取链接（如 VB-Cable 官方页）。
    fn open_external_driver_url(&self, _url: &str) -> Result<(), String> {
        Err(crate::i18n::t("common.bridge.err_open_driver_url_unsupported").to_owned())
    }
    /// 在远端设备指定父目录下新建子文件夹。
    fn create_remote_dir(
        &self,
        _device_id: DeviceId,
        _parent_path: &str,
        _name: &str,
    ) -> Result<String, String> {
        Err(crate::i18n::t("common.bridge.err_remote_mkdir_unavailable").to_owned())
    }
    /// 将选中的远端文件或文件夹下载到本机指定目录。
    fn start_file_download_to_dir(
        &self,
        _device_id: DeviceId,
        _remote_paths: Vec<String>,
        _local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        Err(crate::i18n::t("common.bridge.err_remote_download_unavailable").to_owned())
    }
    /// 批量暂停/恢复/取消/清理传输任务。
    fn pause_all_transfers(&self) -> Result<(), String> {
        Ok(())
    }
    fn resume_all_transfers(&self) -> Result<(), String> {
        Ok(())
    }
    fn cancel_all_transfers(&self) -> Result<(), String> {
        Ok(())
    }
    fn clear_finished_transfers(&self) -> Result<(), String> {
        Ok(())
    }
    /// 读取本机网络环境快速快照（零网络开销，仅读取本机静态网卡 IPv6/TUN 与已缓存状态）。
    fn local_net_env_snapshot(&self) -> PeerNetEnvSnapshot {
        PeerNetEnvSnapshot::default()
    }
    /// 读取主控台本机单端预检完整快照（含是否已执行过公网 STUN 探测、耗时与反射地址）。
    fn local_net_probe_snapshot(&self) -> LocalNetProbeSnapshot {
        LocalNetProbeSnapshot {
            env: self.local_net_env_snapshot(),
            probed: false,
            probe_elapsed_ms: None,
            reflexive_addr: None,
            checked_at_label: None,
        }
    }
    /// 执行一次无感链路诊断（兼容旧签名）。
    fn run_link_diagnostics(&self) -> Result<(LinkDiagReport, bool), String> {
        Ok((
            LinkDiagReport {
                local_env: self.local_net_env_snapshot(),
                ..LinkDiagReport::default()
            },
            false,
        ))
    }
    /// 执行主控台无感链路诊断：有活跃远控会话时返回双端 `ActiveSession`，否则返回零伪造的本机 `LocalOnly`。
    fn run_console_link_diagnostics(&self) -> Result<ConsoleLinkDiagOutcome, String> {
        let (report, has_remote) = self.run_link_diagnostics()?;
        if has_remote {
            Ok(ConsoleLinkDiagOutcome::ActiveSession(report))
        } else {
            Ok(ConsoleLinkDiagOutcome::LocalOnly(LocalNetProbeSnapshot {
                env: report.local_env,
                probed: true,
                probe_elapsed_ms: None,
                reflexive_addr: None,
                checked_at_label: None,
            }))
        }
    }
    /// 读取本机 Windows 后台系统服务运行态快照（0ms 纯内存读取；非 Windows 返回 `supported = false`）。
    fn host_service_status(&self) -> HostServiceStatusSnapshot {
        HostServiceStatusSnapshot::default()
    }
    /// 触发受控 UAC 提权安装并启动 Windows 后台系统服务（完成后自动切换为服务委派模式）。
    fn enable_host_service(&self) -> Result<String, String> {
        Err(crate::i18n::t("common.bridge.err_host_service_unsupported").to_owned())
    }
    /// 触发受控 UAC 提权停用并卸载 Windows 后台系统服务（完成后自动切回普通单进程模式）。
    fn disable_host_service(&self) -> Result<String, String> {
        Err(crate::i18n::t("common.bridge.err_host_service_unsupported").to_owned())
    }
    /// 委派已启用但 IPC 断开时立即触发一次可等待重连与快照刷新（默认直接返回当前状态）。
    fn retry_host_service_connection(&self) -> Result<HostServiceStatusSnapshot, String> {
        Ok(self.host_service_status())
    }
}
