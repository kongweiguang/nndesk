//! 桌面端组合根窗口命令枚举、鉴权策略与主屏规格推导（`runtime::types` 子模块入口）。
//!
//! @author kongweiguang

mod devices_cache;
mod runtime_accessors;
mod settings_sync;

pub(crate) use settings_sync::{
    ensure_confirmed_settings_baseline_for_cache, last_confirmed_settings_for_cache,
};

use std::sync::Arc;

use nndesk_proto::{AccountScope, Device, DeviceId, SessionId};
use nndesk_session_core::{
    AppError, AssistAuthMode as AppAssistAuthMode, AuthMethod,
    ports::{
        media::{DisplayInfo, VirtualDisplaySpec},
        storage::{AppSettings, LanguagePreference, ThemePreference},
        system::AutoStartMode,
        transport::LanDiscovery,
    },
};
use nndesk_ui::AssistAuthMode as UiAssistAuthMode;

use crate::{shared_peer::current_device_os, viewer_session::LiveViewerSession};

/// 带账号范围与代次戳记的设备缓存快照，避免旧账号异步查询结果在切换/登出后覆盖新会话缓存。
#[derive(Clone, Debug, Default)]
pub(crate) struct AccountDeviceCacheSnapshot {
    pub(crate) scope: Option<AccountScope>,
    pub(crate) generation: u64,
    pub(crate) devices: Vec<Device>,
}

/// 待按提交顺序串行落盘的核心设置任务；在 GUI 主线程同步入队以保证严格 FIFO 顺序。
pub(crate) struct PendingSettingsSave {
    pub(crate) draft: AppSettings,
    pub(crate) expected_revision: u64,
    pub(crate) prev_auto_start_mode: AutoStartMode,
}

/// 判断本机是否应对外广播 mDNS：发现开关除了用于发现功能，还直接门控对外广播；关闭时只停止广播，
/// 已附着的被动发现会话继续保留。外部接入关闭或服务委派时也必须停止广播（隔离测试显式禁用整个网络发现的路径例外）。
pub const fn should_advertise_lan(
    enable_lan_discovery: bool,
    allow_incoming: bool,
    service_delegated: bool,
) -> bool {
    enable_lan_discovery && allow_incoming && !service_delegated
}

/// 冷启动时在 `attach_to_transport` 已建立的 `advertise = false` 被动会话上按需开启广播。
/// 禁止广播时直接返回，避免再次调用 `stop_advertising` 销毁并重建 mDNS 会话；热更新仍使用下方同步函数。
pub async fn initialize_lan_advertising(
    discovery: &dyn LanDiscovery,
    settings: &AppSettings,
    service_delegated: bool,
) -> Result<(), AppError> {
    if !should_advertise_lan(
        settings.enable_lan_discovery,
        settings.access_policy.allow_incoming,
        service_delegated,
    ) {
        return Ok(());
    }
    discovery
        .start_advertising(&settings.device_name, current_device_os())
        .await
}

/// 按统一策略启动或停止广播，并把底层失败返回给调用方记录，避免静默留下与设置相反的广播状态。
pub async fn sync_lan_advertising(
    discovery: &dyn LanDiscovery,
    device_name: &str,
    enable_lan_discovery: bool,
    allow_incoming: bool,
    service_delegated: bool,
) -> Result<(), AppError> {
    if should_advertise_lan(enable_lan_discovery, allow_incoming, service_delegated) {
        discovery
            .start_advertising(device_name, current_device_os())
            .await
    } else {
        discovery.stop_advertising().await
    }
}

pub enum WindowCommand {
    Standalone(Box<crate::windowing::StandaloneCommand>),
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
    /// 后台配置同步的最终结果，携带本次 desired revision 供 UI 精确恢复错误。
    ConfigSyncResult {
        revision: u64,
        result: Result<(), String>,
    },
    /// 无人值守密码后台操作的最终结果；操作 ID 防止旧回执覆盖新输入。
    UnattendedPasswordResult {
        operation_id: u64,
        cleared: bool,
        result: Result<(), String>,
    },
    AppEditFailed(String),
    /// 后台异步保存核心设置落盘失败后，向主控制台报告回滚与真实失败原因。
    SettingsSaveFailed(String),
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
    /// 切换界面语言后通知全部已打开窗口立即重绘文案。
    RefreshLanguage {
        language: LanguagePreference,
    },
    /// 在 GPUI 主线程同步操作系统光标显隐状态，防止后台线程 Drop 会话桥接时 Windows `ShowCursor` 跨线程失效。
    SyncSystemCursorVisibility,
    /// 入站远控会话变化时同步主控制台被控视图与系统托盘状态。
    SyncIncomingHostState,
    /// 断开全部入站远控连接的异步完成结果。
    IncomingDisconnectFinished {
        result: Result<(), String>,
    },
    /// 从系统托盘或快捷键唤醒主控制台并展开「本机被控中」视图。
    OpenBeingControlledConsole,
    /// Windows 低级键盘钩子捕获本地保留快捷键后，在 GPUI 主线程派发给对应会话窗口执行。
    SessionLocalShortcut {
        session_id: SessionId,
        secondary_display_id: Option<u16>,
        action: nndesk_ui::LocalShortcutAction,
    },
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
