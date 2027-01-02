//! Linux 宿主机电源控制、PulseAudio/PipeWire 静音控制与**解耦双层防休眠**适配。
//!
//! 治本设计要点：
//! - **解耦双层防休眠**：System bus `org.freedesktop.login1.Manager.Inhibit("idle:sleep")` 与
//!   Session bus `org.freedesktop.ScreenSaver` / `org.gnome.SessionManager` /
//!   `org.freedesktop.PowerManagement.Inhibit` 彼此独立运行、互不拖累——单层失败绝不阻断另一层生效，
//!   释放时也独立清理、互不遮蔽；
//! - **长连接保持 Session Cookie**：D-Bus Session bus 的 `ScreenSaver`/`gnome.SessionManager` 抑制
//!   cookie 绑定于调用方的 D-Bus 唯一连接名，因此通过独立后台线程持活 `zbus::Connection::session()`，
//!   避免连接过早断开导致防息屏立即失效，并在 `set_inhibited(false)` 或 `Drop` 时调用 `UnInhibit` 后优雅断开；
//! - **真实能力上报**：`capabilities()` 诚实上报 `supports_privacy_screen = false`、
//!   `supports_lock_input = false`、`supports_ctrl_alt_del = false` 等，杜绝假开关。
//!
//! @author kongweiguang

mod audio;
#[cfg(target_os = "linux")]
mod dbus_inhibit;
#[cfg(target_os = "linux")]
mod dbus_power;
mod sleep;

use std::{collections::HashSet, fs, path::PathBuf};

use nndesk_session_core::{
    AppError,
    ports::system::{
        HostPlatformCapabilities, HostPowerControlPort, InstalledAppDescriptor,
        PlatformPermissionPort, RemotePowerAction,
    },
};

pub use audio::{
    AlsaMuteBaseline, LinuxAudioBackend, LinuxAudioBaseline, parse_amixer_mute_baseline,
    parse_pactl_muted_output, parse_wpctl_inspect_id, parse_wpctl_muted_output,
};
pub use sleep::{
    DualLayerInhibitStatus, LinuxSleepInhibitBackend, LinuxSleepInhibitor, SessionInhibitProvider,
    sanitize_linux_inhibit_reason,
};

use crate::{
    error::InfraError,
    platform::{
        linux_service::LinuxPermissionChecker,
        win_apps::{MAX_DISCOVERED_APPS, infer_app_icon_key, validate_launch_path},
    },
};

/// 构造 Linux 宿主机真实平台能力声明（诚实上报当前支持项与缺失权限）。
pub fn linux_host_capabilities(missing_permissions: Vec<String>) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: false,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions,
    }
}

/// Linux 宿主机电源与外放静音控制适配器（`login1` D-Bus + PipeWire/PulseAudio）。
#[derive(Default)]
pub struct LinuxPowerControl {
    permission_checker: LinuxPermissionChecker,
    audio_controller: audio::AudioMuteController,
}

impl LinuxPowerControl {
    /// 构造默认 Linux 电源与音频控制适配器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl HostPowerControlPort for LinuxPowerControl {
    /// 诚实上报 Linux 宿主机支持能力与实时缺失的 Portal/会话权限列表。
    fn capabilities(&self) -> HostPlatformCapabilities {
        let perms = self.permission_checker.check_permissions();
        linux_host_capabilities(perms.missing_permissions)
    }

    /// 通过 `org.freedesktop.login1` 执行锁屏、注销、重启与关机；`SendCtrlAltDel` 诚实返回不支持。
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        if matches!(action, RemotePowerAction::SendCtrlAltDel) {
            return Err(AppError::from(InfraError::Unsupported {
                feature: "send_ctrl_alt_del",
                reason: "Linux 不支持 Windows Ctrl+Alt+Del 安全注意序列".to_owned(),
            }));
        }
        #[cfg(target_os = "linux")]
        {
            match action {
                RemotePowerAction::LockScreen => dbus_power::lock_session(),
                RemotePowerAction::SignOut => dbus_power::terminate_session(),
                RemotePowerAction::Restart => dbus_power::reboot_system(),
                RemotePowerAction::Shutdown => dbus_power::power_off_system(),
                RemotePowerAction::SendCtrlAltDel => unreachable!(),
            }
            .map_err(AppError::from)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "linux_power_action",
                reason: format!("当前非 Linux 平台，无法执行 Linux 电源动作 {action:?}"),
            }))
        }
    }

    /// Linux 桌面环境无统一安全的被控隐私黑屏接口，诚实拒绝。
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "Linux 暂不支持被控端隐私黑屏保护".to_owned(),
        }))
    }

    /// Linux 无跨 X11/Wayland 通用的系统级物理输入锁定接口，诚实拒绝。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "lock_remote_input",
            reason: "Linux 暂不支持系统级物理键鼠输入锁定".to_owned(),
        }))
    }

    /// 通过 PipeWire/PulseAudio/ALSA 切换默认输出静音。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.audio_controller.set_muted(muted)
    }

    /// 断开会话时按保存的后端与 sink 标识恢复精确原静音态。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.audio_controller.restore()
    }

    /// 显式放弃已保存的 Linux 音频基线，防止 Drop 反向恢复用户刻意保留的静音。
    fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        self.audio_controller.discard()
    }

    /// 枚举 `/usr/share/applications` 与 `~/.local/share/applications` 中的 `.desktop` 常用桌面应用。
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        let mut roots = vec![PathBuf::from("/usr/share/applications")];
        if let Some(home) = dirs::home_dir() {
            roots.push(home.join(".local").join("share").join("applications"));
        }
        let mut seen = HashSet::new();
        let mut apps = Vec::new();
        for root in roots {
            let Ok(entries) = fs::read_dir(root) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let is_desktop = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("desktop"));
                if !is_desktop {
                    continue;
                }
                let Ok(content) = fs::read_to_string(&path) else {
                    continue;
                };
                if let Some((name, exec_path)) = parse_linux_desktop_entry(&content)
                    && seen.insert(name.to_ascii_lowercase())
                {
                    let icon_key = infer_app_icon_key(&name, &exec_path);
                    apps.push(InstalledAppDescriptor {
                        name,
                        executable_path: exec_path,
                        icon_key,
                    });
                }
            }
        }
        apps.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
        apps.truncate(MAX_DISCOVERED_APPS);
        Ok(apps)
    }

    /// 在 Linux 桌面会话中非阻塞拉起指定可执行文件。
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        let trimmed = validate_launch_path(executable_path).map_err(AppError::from)?;
        #[cfg(target_os = "linux")]
        {
            std::process::Command::new(trimmed)
                .args(args)
                .spawn()
                .map(|_| ())
                .map_err(|err| {
                    AppError::from(InfraError::SystemControl {
                        action: "launch_remote_app",
                        reason: format!("Linux 启动应用 {name}（{trimmed}）失败：{err}"),
                    })
                })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (name, trimmed, args);
            Err(AppError::from(InfraError::Unsupported {
                feature: "quick_launch",
                reason: "当前非 Linux 平台，无法执行 Linux 桌面应用启动".to_owned(),
            }))
        }
    }
}

/// 从 XDG `.desktop` 文件的 `[Desktop Entry]` 段提取可读名称与首个可执行命令路径，自动跳过隐藏项。
fn parse_linux_desktop_entry(content: &str) -> Option<(String, String)> {
    let mut in_main_section = false;
    let mut name: Option<String> = None;
    let mut exec_raw: Option<String> = None;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_main_section = line == "[Desktop Entry]";
            continue;
        }
        if !in_main_section {
            continue;
        }
        if let Some(val) = line.strip_prefix("NoDisplay=")
            && val.trim().eq_ignore_ascii_case("true")
        {
            return None;
        }
        if let Some(val) = line.strip_prefix("Hidden=")
            && val.trim().eq_ignore_ascii_case("true")
        {
            return None;
        }
        if name.is_none()
            && let Some(val) = line.strip_prefix("Name=")
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                name = Some(trimmed.to_owned());
            }
        }
        if exec_raw.is_none()
            && let Some(val) = line.strip_prefix("Exec=")
        {
            let cleaned = val
                .split_whitespace()
                .find(|token| !token.starts_with('%'))
                .map(|token| token.trim_matches('"'));
            if let Some(cmd) = cleaned
                && !cmd.is_empty()
            {
                exec_raw = Some(cmd.to_owned());
            }
        }
    }
    Some((name?, exec_raw?))
}
