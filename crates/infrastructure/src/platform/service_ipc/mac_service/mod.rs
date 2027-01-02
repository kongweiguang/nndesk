//! macOS 开机自启（LaunchAgent `.plist`）与 TCC 系统权限探针（录屏/辅助功能三态防重弹状态机）。
//!
//! 设计取舍：
//! - LaunchAgent 路径计算、XML 转义、plist 渲染与自启适配器拆离至 `autostart.rs`；
//! - TCC 三态防重弹状态机、系统设置深链接与原生探针拆离至 `permissions.rs`，纯逻辑均可在非 macOS 宿主机离线单测。
//!
//! @author kongweiguang

mod autostart;
mod permissions;

pub use autostart::{
    MAC_LAUNCH_AGENT_FILENAME, MAC_LAUNCH_AGENT_LABEL, MacAutoStart, classify_launch_agent_mode,
    escape_plist_xml, launch_agent_plist_path, mac_launch_agent_needs_reconcile,
    parse_launch_agent_program_arguments, render_launch_agent_plist,
};
pub use permissions::{
    MAC_SETTINGS_ACCESSIBILITY_URL, MAC_SETTINGS_AUDIO_CAPTURE_URL, MAC_SETTINGS_AUDIO_URL,
    MAC_SETTINGS_PRIVACY_ROOT_URL, MAC_SETTINGS_SCREEN_CAPTURE_URL, MacPermissionChecker,
    TccPromptState, TccPromptTracker, mac_permission_settings_url,
};
