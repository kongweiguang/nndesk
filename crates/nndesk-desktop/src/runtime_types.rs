//! 桌面端组合根窗口命令枚举、基础状态访问器与鉴权/主屏辅助推导（`runtime` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use nndesk_application::{
    AssistAuthMode as AppAssistAuthMode, AuthMethod,
    ports::{
        media::{DisplayInfo, VirtualDisplaySpec},
        storage::{AppSettings, ThemePreference},
        transport::TransportEndpoint,
    },
};
use nndesk_domain::{Device, DeviceId, SessionId};
use nndesk_ui::{AssistAuthMode as UiAssistAuthMode, UiAppBridge};

use super::DesktopRuntime;
use crate::{
    shared_peer::current_device_os, ui_bridge::DesktopUiBridge, viewer_session::LiveViewerSession,
};

/// 桌面端组合根发往 GPUI 前台窗口线程的原生窗口动作指令。
pub enum WindowCommand {
    OpenSessionWindow {
        session: Arc<LiveViewerSession>,
    },
    OpenSecondaryDisplayWindow {
        session: Arc<LiveViewerSession>,
        display_id: u16,
    },
    CloseSecondaryDisplayWindow {
        session_id: SessionId,
        display_id: u16,
    },
    FocusSessionWindow {
        session_id: SessionId,
    },
    CloseSessionWindow {
        session_id: SessionId,
    },
    FocusConsoleWindow,
    OpenConsoleShortcutSettings,
    RefreshConsoleSnapshots,
    RefreshTransferSnapshots,
    OpenFileTransferWindow {
        device_id: DeviceId,
    },
    OpenTerminalWindow {
        device_id: DeviceId,
    },
    OpenConsoleFileDrawer {
        device_id: Option<DeviceId>,
    },
    OpenConsolePortForwardDrawer {
        device_id: Option<DeviceId>,
    },
    RefreshAllThemes {
        preference: ThemePreference,
        reduce_motion: bool,
    },
    /// 在 GPUI 主线程同步操作系统光标显隐状态，防止后台线程 Drop 会话桥接时 Windows `ShowCursor` 跨线程失效。
    SyncSystemCursorVisibility,
    QuitApplication,
}

/// 将 UI 层远程协助鉴权模式枚举映射为应用层 `HostSessionOrchestrator` 使用的 `AssistAuthMode`。
pub fn map_ui_assist_auth_mode(mode: UiAssistAuthMode) -> AppAssistAuthMode {
    match mode {
        UiAssistAuthMode::PinOnly => AppAssistAuthMode::TempPinOnly,
        UiAssistAuthMode::UnattendedOnly => AppAssistAuthMode::UnattendedOnly,
        UiAssistAuthMode::Both => AppAssistAuthMode::Both,
    }
}

/// 针对启动连接凭据推导首选与备选鉴权方式（6 位数字首选临时 PIN 并配置无人值守密码回退）。
pub fn resolve_launch_auth_strategy(
    credential: Option<&str>,
) -> (AuthMethod, Option<AuthMethod>, Vec<u8>) {
    match credential.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) if secret.len() == 6 && secret.bytes().all(|b| b.is_ascii_digit()) => (
            AuthMethod::TemporaryPin,
            Some(AuthMethod::UnattendedPassword),
            secret.as_bytes().to_vec(),
        ),
        Some(password) => (
            AuthMethod::UnattendedPassword,
            None,
            password.as_bytes().to_vec(),
        ),
        None => (AuthMethod::TrustedPeerKey, None, b"trusted-peer".to_vec()),
    }
}

/// 依据服务端 `AuthChallenge.methods` 清单与用户输入凭据智能选择匹配鉴权方式。
pub fn select_auth_method_for_challenge(
    credential: Option<&str>,
    allowed_methods: &[AuthMethod],
) -> Option<AuthMethod> {
    match credential.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) if secret.len() == 6 && secret.bytes().all(|b| b.is_ascii_digit()) => {
            if allowed_methods.contains(&AuthMethod::TemporaryPin) {
                Some(AuthMethod::TemporaryPin)
            } else if allowed_methods.contains(&AuthMethod::UnattendedPassword) {
                Some(AuthMethod::UnattendedPassword)
            } else {
                None
            }
        }
        Some(_) => allowed_methods
            .contains(&AuthMethod::UnattendedPassword)
            .then_some(AuthMethod::UnattendedPassword),
        None => allowed_methods
            .contains(&AuthMethod::TrustedPeerKey)
            .then_some(AuthMethod::TrustedPeerKey),
    }
}

/// 从本机已探测显示器列表中提取主屏物理分辨率与刷新率，供超级屏「跟随当前显示屏」使用。
pub fn primary_local_display_spec(displays: &[DisplayInfo]) -> Option<VirtualDisplaySpec> {
    let primary = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())?;
    if primary.width == 0 || primary.height == 0 {
        return None;
    }
    Some(VirtualDisplaySpec::super_screen(
        primary.width,
        primary.height,
        primary.refresh_hz.max(30),
    ))
}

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

    /// 构造注入 `MainConsoleView` 的真实 `UiAppBridge` 句柄。
    pub fn ui_bridge(self: &Arc<Self>) -> Arc<dyn UiAppBridge> {
        DesktopUiBridge::new(Arc::clone(self))
    }

    /// 返回当前已缓存的最新应用设置快照。
    pub fn cached_settings(&self) -> AppSettings {
        self.cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 原子更新内存缓存的应用设置快照。
    pub fn update_cached_settings(&self, settings: AppSettings) {
        *self
            .cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = settings;
    }

    /// 动态更新被控端远程协助文件传输开关。
    pub fn set_allow_file_transfer(&self, allow: bool) {
        self.allow_file_transfer.store(allow, Ordering::Relaxed);
    }

    /// 通知全部已打开的 GPUI 窗口立即同步最新浅/深/跟随系统主题。
    pub fn notify_theme_changed(&self, preference: ThemePreference, reduce_motion: bool) {
        let _ = self.window_cmd_tx.send(WindowCommand::RefreshAllThemes {
            preference,
            reduce_motion,
        });
    }

    /// 读取内存缓存的最新合并设备列表（GPUI 主线程 0ms 无阻塞读取）。
    pub fn cached_devices(&self) -> Vec<Device> {
        self.cached_devices
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 过滤掉与本机 `EndpointIdentity` 相同的历史脏记录或网卡自回环广播，严禁本机伪装成远端设备出现在「我的设备」。
    pub(crate) fn filter_out_self_devices(&self, devices: Vec<Device>) -> Vec<Device> {
        let local_id = self.endpoint.local_endpoint_id();
        devices
            .into_iter()
            .filter(|dev| dev.endpoint_id != local_id)
            .collect()
    }

    /// 用最新合并设备列表原子刷新内存缓存（自动剔除本机自身节点）并更新时间水位。
    pub fn set_cached_devices(&self, devices: Vec<Device>) {
        let filtered = self.filter_out_self_devices(devices);
        *self
            .cached_devices
            .write()
            .unwrap_or_else(|p| p.into_inner()) = filtered;
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
    }

    /// 异步从 SQLite + mDNS 合并刷新设备缓存并在变化时唤醒主控制台。
    pub fn trigger_background_devices_refresh(self: &Arc<Self>) {
        let should_refresh = self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elapsed()
            >= Duration::from_millis(450);
        if !should_refresh {
            return;
        }
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
        let rt = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            if let Ok(raw_fresh) = rt.directory.list_merged_devices().await {
                let fresh = rt.filter_out_self_devices(raw_fresh);
                let changed = {
                    let prev = rt.cached_devices.read().unwrap_or_else(|p| p.into_inner());
                    *prev != fresh
                };
                *rt.cached_devices.write().unwrap_or_else(|p| p.into_inner()) = fresh;
                if changed {
                    let _ = rt
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                }
            }
        });
    }

    /// 查找指定设备主键对应的设备记录（优先读取内存缓存，无阻塞零 `block_on`）。
    pub fn resolve_device_record(&self, device_id: DeviceId) -> Option<Device> {
        if let Some(dev) = self
            .cached_devices()
            .into_iter()
            .find(|dev| dev.id == device_id)
        {
            return Some(dev);
        }
        // 若为一次性远程协助会话（无持久化 Device），合成临时描述以供文件传输/终端窗口正常展示标题与目标端点。
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id) {
            let snap = session.snapshot();
            if let Ok(temp_dev) = Device::new(
                session.device_name.clone(),
                snap.target_endpoint,
                snap.remote_os.unwrap_or_else(current_device_os),
                chrono::Utc::now(),
            ) {
                return Some(Device {
                    id: device_id,
                    ..temp_dev
                });
            }
        }
        None
    }

    /// 按设备主键或一次性远程协助会话解析窗口展示名称。
    pub fn resolve_device_display_name(&self, device_id: DeviceId) -> String {
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id) {
            return session.device_name.clone();
        }
        self.resolve_device_record(device_id)
            .map(|dev| dev.name)
            .unwrap_or_else(|| "远端设备".to_owned())
    }
}
