//! Linux 图形会话环境变量导入诊断、X11/Wayland Portal 权限评估规则与权限探针适配器。
//!
//! 设计取舍：
//! - 图形环境变量诊断与 X11/Wayland 权限判定规则均保持纯函数，可在 Windows 本地 100% 离线单测。
//!
//! @author kongweiguang

use nndesk_session_core::{
    AppError,
    ports::system::{PermissionStatus, PlatformPermissionPort, PlatformPermissionState},
};

use super::read_non_empty_env;

/// 推荐执行的用户级 systemd 图形环境变量导入命令。
pub const LINUX_SYSTEMD_IMPORT_ENV_COMMAND: &str = "systemctl --user import-environment WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS XDG_CURRENT_DESKTOP XDG_SESSION_TYPE";

/// Linux 图形会话类型分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LinuxDisplaySessionKind {
    Wayland,
    X11,
    Headless,
}

/// Linux 图形与 D-Bus 会话环境变量快照，便于纯函数诊断与确定性单测。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxDisplayEnvSnapshot {
    pub wayland_display: Option<String>,
    pub display: Option<String>,
    pub dbus_session_bus_address: Option<String>,
    pub xdg_session_type: Option<String>,
    pub xdg_runtime_dir: Option<String>,
}

impl LinuxDisplayEnvSnapshot {
    /// 从当前进程环境变量采集快照（自动忽略空字符串或纯空白值）。
    pub fn from_current_env() -> Self {
        Self {
            wayland_display: read_non_empty_env("WAYLAND_DISPLAY"),
            display: read_non_empty_env("DISPLAY"),
            dbus_session_bus_address: read_non_empty_env("DBUS_SESSION_BUS_ADDRESS"),
            xdg_session_type: read_non_empty_env("XDG_SESSION_TYPE"),
            xdg_runtime_dir: read_non_empty_env("XDG_RUNTIME_DIR"),
        }
    }

    /// 根据 `WAYLAND_DISPLAY`、`DISPLAY` 与 `XDG_SESSION_TYPE` 判定当前图形会话类型。
    pub fn session_kind(&self) -> LinuxDisplaySessionKind {
        let xdg_is_wayland = self
            .xdg_session_type
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("wayland"));
        let xdg_is_x11 = self
            .xdg_session_type
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("x11"));

        if self.wayland_display.is_some() || xdg_is_wayland {
            LinuxDisplaySessionKind::Wayland
        } else if self.display.is_some() || xdg_is_x11 {
            LinuxDisplaySessionKind::X11
        } else {
            LinuxDisplaySessionKind::Headless
        }
    }
}

/// `systemd --user` 图形会话环境变量导入诊断结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinuxDisplayEnvDiagnostic {
    pub session_kind: LinuxDisplaySessionKind,
    pub has_graphical_display: bool,
    pub has_dbus_session: bool,
    pub missing_env_vars: Vec<String>,
    pub import_environment_command: String,
    pub summary: String,
}

impl LinuxDisplayEnvDiagnostic {
    /// 判断当前环境是否已满足 `systemd --user` 拉起图形远控服务所需的最小变量集合。
    pub fn is_systemd_user_ready(&self) -> bool {
        self.has_graphical_display && self.has_dbus_session && self.missing_env_vars.is_empty()
    }
}

/// 诊断 `WAYLAND_DISPLAY` / `DISPLAY` / `DBUS_SESSION_BUS_ADDRESS` 是否齐全，并给出可执行的 `systemd --user` 导入指引。
pub fn diagnose_linux_systemd_user_env(
    snapshot: &LinuxDisplayEnvSnapshot,
) -> LinuxDisplayEnvDiagnostic {
    let session_kind = snapshot.session_kind();
    let has_dbus_session = snapshot.dbus_session_bus_address.is_some();
    let mut missing = Vec::new();

    let has_graphical_display = match session_kind {
        LinuxDisplaySessionKind::Wayland => {
            if snapshot.wayland_display.is_none() {
                missing.push("WAYLAND_DISPLAY".to_owned());
                false
            } else {
                true
            }
        }
        LinuxDisplaySessionKind::X11 => {
            if snapshot.display.is_none() {
                missing.push("DISPLAY".to_owned());
                false
            } else {
                true
            }
        }
        LinuxDisplaySessionKind::Headless => {
            missing.push("WAYLAND_DISPLAY/DISPLAY".to_owned());
            false
        }
    };

    if !has_dbus_session {
        missing.push("DBUS_SESSION_BUS_ADDRESS".to_owned());
    }

    let summary = if missing.is_empty() {
        format!("Linux 图形会话环境变量就绪（{session_kind:?}），可直接运行 systemd --user 服务。")
    } else {
        format!(
            "缺少图形/会话环境变量：{}；请在桌面会话中执行 `{LINUX_SYSTEMD_IMPORT_ENV_COMMAND}` 后重启服务。",
            missing.join(", ")
        )
    };

    LinuxDisplayEnvDiagnostic {
        session_kind,
        has_graphical_display,
        has_dbus_session,
        missing_env_vars: missing,
        import_environment_command: LINUX_SYSTEMD_IMPORT_ENV_COMMAND.to_owned(),
        summary,
    }
}

/// Linux X11/Wayland Portal 权限探测快照（纯数据结构，支持跨平台确定性单测）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxPermissionProbeSnapshot {
    pub env: LinuxDisplayEnvSnapshot,
    pub portal_screencast_available: bool,
    pub portal_remote_desktop_available: bool,
    pub uinput_accessible: bool,
    pub pipewire_or_pulse_available: bool,
}

/// 根据 Linux 会话类型与 Portal/uinput 探测快照评估被控端权限状态与可读修复建议。
pub fn evaluate_linux_permissions(
    snapshot: &LinuxPermissionProbeSnapshot,
) -> PlatformPermissionState {
    let env_diag = diagnose_linux_systemd_user_env(&snapshot.env);
    let audio_status = if snapshot.pipewire_or_pulse_available {
        PermissionStatus::Granted
    } else {
        PermissionStatus::NotDetermined
    };

    match env_diag.session_kind {
        LinuxDisplaySessionKind::Headless => PlatformPermissionState {
            screen_capture: PermissionStatus::Denied,
            input_injection: PermissionStatus::Denied,
            audio_capture: audio_status,
            missing_permissions: vec!["linux_display_session".to_owned()],
            guidance: Some(env_diag.summary),
        },
        LinuxDisplaySessionKind::X11 => {
            if !env_diag.has_graphical_display {
                return PlatformPermissionState {
                    screen_capture: PermissionStatus::Denied,
                    input_injection: PermissionStatus::Denied,
                    audio_capture: audio_status,
                    missing_permissions: vec!["x11_display".to_owned()],
                    guidance: Some(env_diag.summary),
                };
            }
            PlatformPermissionState {
                screen_capture: PermissionStatus::Granted,
                input_injection: PermissionStatus::Granted,
                audio_capture: audio_status,
                missing_permissions: Vec::new(),
                guidance: None,
            }
        }
        LinuxDisplaySessionKind::Wayland => {
            let mut missing = Vec::new();
            let mut hints = Vec::new();

            if !env_diag.has_dbus_session {
                missing.push("dbus_session_bus".to_owned());
                hints.push(format!(
                    "未检测到 DBUS_SESSION_BUS_ADDRESS，请先执行 `{LINUX_SYSTEMD_IMPORT_ENV_COMMAND}`"
                ));
            }

            let screen_capture = if env_diag.has_dbus_session
                && snapshot.portal_screencast_available
            {
                PermissionStatus::Granted
            } else {
                missing.push("wayland_screencast_portal".to_owned());
                hints.push(
                    "请安装并启用 xdg-desktop-portal 及对应桌面后端（gnome/kde/wlr/hyprland）以支持 Wayland 屏幕共享"
                        .to_owned(),
                );
                PermissionStatus::Denied
            };

            let input_injection = if (env_diag.has_dbus_session
                && snapshot.portal_remote_desktop_available)
                || snapshot.uinput_accessible
            {
                PermissionStatus::Granted
            } else {
                missing.push("wayland_remote_desktop_portal".to_owned());
                hints.push(
                    "请启用 xdg-desktop-portal RemoteDesktop 接口，或将当前用户加入 input 组以授予 /dev/uinput 写权限"
                        .to_owned(),
                );
                PermissionStatus::Denied
            };

            let guidance = if hints.is_empty() {
                None
            } else {
                Some(hints.join("；"))
            };

            PlatformPermissionState {
                screen_capture,
                input_injection,
                audio_capture: audio_status,
                missing_permissions: missing,
                guidance,
            }
        }
    }
}

/// Linux X11 / Wayland Portal 权限状态探针适配器。
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxPermissionChecker;

impl LinuxPermissionChecker {
    /// 构造默认 Linux 权限探针。
    pub fn new() -> Self {
        Self
    }
}

impl PlatformPermissionPort for LinuxPermissionChecker {
    /// 探测当前 Linux 会话的 X11/Wayland Portal、`/dev/uinput` 与 PipeWire/PulseAudio 可用状态。
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(target_os = "linux")]
        {
            let snapshot = super::linux_probe::probe_current_permissions();
            evaluate_linux_permissions(&snapshot)
        }
        #[cfg(not(target_os = "linux"))]
        {
            PlatformPermissionState {
                screen_capture: PermissionStatus::Unsupported,
                input_injection: PermissionStatus::Unsupported,
                audio_capture: PermissionStatus::Unsupported,
                missing_permissions: Vec::new(),
                guidance: Some("当前非 Linux 平台，Linux Portal/X11 权限探针不适用".to_owned()),
            }
        }
    }

    /// Linux 权限由桌面 Portal 会话或系统组配置控制，直接返回最新实时探针快照。
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        Ok(self.check_permissions())
    }
}

/// 探测当前 Linux 会话 D-Bus 上是否已有 `org.kde.StatusNotifierWatcher` 服务宿主。
///
/// 设计原因：`tray-icon 0.27` 的 `ksni` 后端启用了 `assume_sni_available(true)`，
/// 无 SNI 宿主（如未安装 AppIndicator 扩展的 GNOME）时仍会返回 `Ok`。
/// 探测失败、超时或缺少会话总线时一律 fail-closed 返回 `false`，避免隐藏窗口后用户失联。
#[cfg(target_os = "linux")]
pub fn probe_status_notifier_watcher_available() -> bool {
    super::linux_probe::probe_status_notifier_watcher_available()
}
