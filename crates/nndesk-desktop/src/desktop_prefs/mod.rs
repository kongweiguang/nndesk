//! 桌面端扩展偏好、最近协助记录、按设备端口映射规则持久化与跨平台系统集成（开机自启 + 防休眠）：
//! - 扩展偏好（`ui_preferences.json`）、最近连接（`recent_assist.json`）与端口映射规则（`port_forward_rules.json`）
//!   均采用同目录原子临时文件重命名落盘；
//! - 开机自启与防休眠统一委托 `nndesk_infrastructure::{create_auto_start, create_sleep_inhibitor}` 跨平台端口，
//!   并在失败时向 UI 真实回报错误，杜绝静默吞错或非 Windows 假成功；
//! - 隔离测试环境（`isolated = true` 或设置 `NNDESK_CONFIG_ROOT`）绝不改写宿主机真实注册表/LaunchAgent/电源状态。
//!
//! @author kongweiguang

mod device_state;
mod fence;
mod helpers;
mod ui_prefs;

pub use fence::PreferencesFence;
pub use helpers::deduplicate_recent_assist_targets;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64},
    },
};

use nndesk_application::ports::system::{AutoStartPort, SleepInhibitPort};
use nndesk_domain::{DeviceId, PortMappingRule};
use nndesk_infrastructure::{create_auto_start, create_sleep_inhibitor};
use nndesk_ui::UiExtraPreferences;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::session_window_bounds::SessionWindowBoundsStore;

pub(super) const UI_PREFS_FILE: &str = "ui_preferences.json";
pub(super) const RECENT_ASSIST_FILE: &str = "recent_assist.json";
pub(super) const PORT_FORWARD_RULES_FILE: &str = "port_forward_rules.json";
pub(super) const SESSION_WINDOW_BOUNDS_FILE: &str = "session_window_bounds.json";
pub(super) const MAX_RECENT_ASSIST: usize = 6;
pub(super) const SLEEP_INHIBIT_REASON: &str = "nnDesk 远程协助防休眠保护";

/// 按设备 ID 持久化落盘的单条端口映射规则条目（重启后恢复规则清单，监听态按需手动/连接后启用）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersistedPortForwardRule {
    pub device_id: Option<DeviceId>,
    pub rule: PortMappingRule,
}

/// 桌面端扩展偏好、最近协助记录、端口映射规则与跨平台系统集成状态管理器。
pub struct DesktopPrefsManager {
    pub(super) root_dir: PathBuf,
    pub(super) skip_os_side_effects: bool,
    pub(super) auto_start: Mutex<Arc<dyn AutoStartPort>>,
    pub(super) allow_auto_start_in_test: AtomicBool,
    pub(super) sleep_inhibitor: Arc<dyn SleepInhibitPort>,
    pub(super) has_explicit_ui_prefs: AtomicBool,
    pub(super) has_explicit_assist_auth_mode: AtomicBool,
    /// 串行化全部界面偏好读改写（普通偏好保存与硬件编解码开关并发时互不覆盖）。
    pub(super) prefs_mutation: Mutex<()>,
    /// 单调递增的偏好持久化修订号，供事务栅栏判断提交后是否已有新写入。
    pub(super) prefs_revision: AtomicU64,
    pub(super) prefs: Mutex<UiExtraPreferences>,
    pub(super) recent_targets: Mutex<Vec<String>>,
    pub(super) port_forward_rules: Mutex<Vec<PersistedPortForwardRule>>,
    pub(super) session_window_bounds: Mutex<SessionWindowBoundsStore>,
    pub(super) session_device_prefs: Mutex<crate::session_device_prefs::SessionDevicePrefsStore>,
    pub(super) sleep_prevented: Mutex<bool>,
}

impl DesktopPrefsManager {
    /// 从数据根目录加载持久化扩展偏好、最近协助记录与端口映射规则，并按偏好应用防休眠状态。
    pub fn load(root_dir: &Path) -> Self {
        Self::load_with_isolation(root_dir, false)
    }

    /// 按指定隔离标记加载偏好管理器：`isolated = true` 或设置 `NNDESK_CONFIG_ROOT` 时跳过真实系统自启与电源 API 写入。
    pub fn load_with_isolation(root_dir: &Path, isolated: bool) -> Self {
        Self::load_with_ports(
            root_dir,
            isolated,
            create_auto_start(),
            create_sleep_inhibitor(),
        )
    }

    /// 允许测试注入观测型 `AutoStartPort` 与 `SleepInhibitPort`，以确定性验证错误透传与生命周期释放。
    pub fn load_with_ports(
        root_dir: &Path,
        isolated: bool,
        auto_start: Arc<dyn AutoStartPort>,
        sleep_inhibitor: Arc<dyn SleepInhibitPort>,
    ) -> Self {
        let loaded_ui_prefs = helpers::read_json::<nndesk_client_runtime::prefs::ClientUiPrefs>(
            &root_dir.join(UI_PREFS_FILE),
        );
        let has_explicit_ui_prefs = loaded_ui_prefs.is_some();
        let has_explicit_assist_auth_mode = loaded_ui_prefs
            .as_ref()
            .and_then(|raw| raw.assist_auth_mode)
            .is_some();
        let prefs = loaded_ui_prefs
            .map(ui_prefs::ui_prefs_from_client)
            .unwrap_or_default();
        let recent = deduplicate_recent_assist_targets(
            helpers::read_json::<Vec<String>>(&root_dir.join(RECENT_ASSIST_FILE))
                .unwrap_or_default(),
        );
        let persisted_rules = helpers::read_json::<Vec<PersistedPortForwardRule>>(
            &root_dir.join(PORT_FORWARD_RULES_FILE),
        )
        .unwrap_or_default();
        let mut session_window_bounds = helpers::read_json::<SessionWindowBoundsStore>(
            &root_dir.join(SESSION_WINDOW_BOUNDS_FILE),
        )
        .unwrap_or_default();
        session_window_bounds.sanitize();
        let session_device_prefs =
            crate::session_device_prefs::SessionDevicePrefsStore::load(root_dir);
        let mgr = Self {
            root_dir: root_dir.to_path_buf(),
            skip_os_side_effects: isolated || helpers::is_isolated_config_root(),
            auto_start: Mutex::new(auto_start),
            allow_auto_start_in_test: AtomicBool::new(false),
            sleep_inhibitor,
            has_explicit_ui_prefs: AtomicBool::new(has_explicit_ui_prefs),
            has_explicit_assist_auth_mode: AtomicBool::new(has_explicit_assist_auth_mode),
            prefs_mutation: Mutex::new(()),
            prefs_revision: AtomicU64::new(0),
            prefs: Mutex::new(prefs.clone()),
            recent_targets: Mutex::new(recent),
            port_forward_rules: Mutex::new(persisted_rules),
            session_window_bounds: Mutex::new(session_window_bounds),
            session_device_prefs: Mutex::new(session_device_prefs),
            sleep_prevented: Mutex::new(false),
        };
        if prefs.prevent_sleep
            && let Err(err) = mgr.apply_prevent_sleep(true)
        {
            warn!("启动时应用防休眠状态失败：{err}");
        }
        mgr
    }
}

impl Drop for DesktopPrefsManager {
    fn drop(&mut self) {
        self.reset_sleep_state();
    }
}
