//! 桌面端组合根基础访问器、窗口命令通道、驱动/主题/语言通知与轻量通道窗口计数（`runtime::types` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use crossbeam_channel::{Receiver, Sender};
use nndesk_application::ports::{
    storage::{LanguagePreference, ThemePreference},
    transport::TransportEndpoint,
};
use nndesk_domain::{DeviceId, EndpointIdentity};
use nndesk_ui::UiAppBridge;

use super::super::DesktopRuntime;
use super::WindowCommand;
use crate::ui_bridge::DesktopUiBridge;

impl DesktopRuntime {
    /// 取出原生窗口命令接收端。
    pub fn take_window_command_receiver(&self) -> Option<Receiver<WindowCommand>> {
        self.window_cmd_rx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 克隆原生窗口命令发送端。
    pub fn window_command_sender(&self) -> Sender<WindowCommand> {
        self.window_cmd_tx.clone()
    }

    /// 判断当前桌面端是否处于 Windows 后台系统服务委派模式。
    pub fn is_service_delegated(&self) -> bool {
        self.service_host.is_some()
    }

    /// 返回本机对外作为被控端使用的有效 `EndpointIdentity`（委派模式返回系统服务 `H`，单进程模式返回本进程 `V`）。
    pub fn effective_host_endpoint_id(&self) -> EndpointIdentity {
        self.service_host
            .as_ref()
            .map(|svc| svc.endpoint_id())
            .unwrap_or_else(|| self.endpoint.local_endpoint_id())
    }

    /// 判断指定 `EndpointIdentity` 是否归属本机自身（涵盖桌面主控端 `V` 与委派系统服务被控端 `H`）。
    pub fn is_local_self_endpoint(&self, ep: &EndpointIdentity) -> bool {
        *ep == self.endpoint.local_endpoint_id()
            || self
                .service_host
                .as_ref()
                .is_some_and(|svc| svc.endpoint_id() == *ep)
    }

    /// 0ms 读取当前全部正在远控/观看本机的活跃入站主控会话（委派模式读取系统服务快照，否则读取内置宿主）。
    pub fn incoming_controller_snapshots(&self) -> Vec<nndesk_ui::IncomingControllerSession> {
        if let Some(ref svc) = self.service_host {
            return svc.incoming_controllers();
        }
        self.host_service.incoming_controller_snapshots()
    }

    /// 构造注入 `MainConsoleView` 的真实 `UiAppBridge` 句柄。
    pub fn ui_bridge(self: &Arc<Self>) -> Arc<dyn UiAppBridge> {
        DesktopUiBridge::new(Arc::clone(self))
    }

    /// 动态更新被控端远程协助文件传输开关。
    pub fn set_allow_file_transfer(&self, allow: bool) {
        self.allow_file_transfer.store(allow, Ordering::Relaxed);
    }

    /// 热更新首选驱动并独立异步同步服务，供既有单字段调用方使用。
    pub fn apply_preferred_drivers(
        &self,
        preferred_display: Option<String>,
        preferred_audio: Option<String>,
    ) {
        self.apply_preferred_drivers_with_service_sync(preferred_display, preferred_audio, true);
    }

    /// 热更新宿主机默认首选驱动；完整偏好保存可禁用内部推送以合并为单次配置提交。
    pub(crate) fn apply_preferred_drivers_with_service_sync(
        &self,
        preferred_display: Option<String>,
        preferred_audio: Option<String>,
        push_to_service: bool,
    ) {
        self.virtual_display
            .set_preferred_driver(preferred_display.clone());
        self.host_service
            .set_preferred_virtual_mic(preferred_audio.clone());
        if push_to_service && let Some(ref svc) = self.service_host {
            svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                preferred_virtual_display: nndesk_infrastructure::PatchValue::from_clearable(
                    preferred_display.clone(),
                ),
                preferred_virtual_audio: nndesk_infrastructure::PatchValue::from_clearable(
                    preferred_audio.clone(),
                ),
                ..nndesk_infrastructure::HostServiceConfigPatch::default()
            });
        }
        if let Some(report) = self
            .cached_driver_report
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            let projected = crate::ui_bridge::map_driver_health_to_snapshot_with_prefs(
                &report,
                preferred_display.as_deref(),
                preferred_audio.as_deref(),
            );
            *self
                .cached_peripheral_drivers
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = projected;
        }
    }

    /// 通知全部已打开的 GPUI 窗口立即同步最新浅/深/跟随系统主题。
    pub fn notify_theme_changed(&self, preference: ThemePreference, reduce_motion: bool) {
        let _ = self.window_cmd_tx.send(WindowCommand::RefreshAllThemes {
            preference,
            reduce_motion,
        });
    }

    /// 界面语言切换后重建依赖当前语言投影的内存快照缓存（当前覆盖外设驱动状态与标签）。
    pub fn refresh_localized_caches(&self) {
        let ui_prefs = self.prefs.ui_preferences();
        if let Some(report) = self
            .cached_driver_report
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            let projected = crate::ui_bridge::map_driver_health_to_snapshot_with_prefs(
                &report,
                ui_prefs.preferred_virtual_display_driver.as_deref(),
                ui_prefs.preferred_virtual_audio_driver.as_deref(),
            );
            *self
                .cached_peripheral_drivers
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = projected;
        }
    }

    /// 通知全部已打开的 GPUI 窗口立即切换界面语言偏好并刷新文案。
    pub fn notify_language_changed(&self, language: LanguagePreference) {
        let _ = self
            .window_cmd_tx
            .send(WindowCommand::RefreshLanguage { language });
    }

    /// 标记指定设备的独立持久化远程终端窗口已打开（引用计数持有轻量 Plane 0+3 连接）。
    pub fn mark_terminal_window_open(&self, device_id: DeviceId) {
        self.active_terminal_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(device_id);
    }

    /// 标记指定设备的独立持久化远程终端窗口已关闭，并在无其余消费者时立即回收空闲轻量连接。
    pub fn mark_terminal_window_closed(&self, device_id: DeviceId) {
        self.active_terminal_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&device_id);
        self.reclaim_idle_file_transport(device_id);
    }

    /// 标记指定设备的独立双栏文件传输窗口已打开（引用计数持有轻量 Plane 0+3 连接）。
    pub fn mark_transfer_window_open(&self, device_id: DeviceId) {
        self.active_transfer_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(device_id);
    }

    /// 标记指定设备的独立双栏文件传输窗口已关闭，并在无其余消费者时立即回收空闲轻量连接。
    pub fn mark_transfer_window_closed(&self, device_id: DeviceId) {
        self.active_transfer_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&device_id);
        self.reclaim_idle_file_transport(device_id);
    }

    /// 返回当前缓存的独立轻量 Plane 0+3 连接数量。
    pub fn cached_file_transport_count(&self) -> usize {
        self.file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
}
