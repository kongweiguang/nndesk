//! Linux 真实运行环境下的 X11/Wayland Portal、`/dev/uinput`、音频套接字与 SNI 托盘宿主 D-Bus 探针。
//!
//! 设计约束：
//! - D-Bus 探测在独立轻量 Tokio 线程上执行并限制短超时，任何错误或缺失均 fail-closed。
//!
//! @author kongweiguang


use std::{ffi::CString, path::Path};

use super::permissions::{LinuxDisplayEnvSnapshot, LinuxPermissionProbeSnapshot};

/// 在真实 Linux 环境下非破坏性地探测图形会话、xdg-desktop-portal 接口、`/dev/uinput` 与音频套接字。
pub(super) fn probe_current_permissions() -> LinuxPermissionProbeSnapshot {
    let env = LinuxDisplayEnvSnapshot::from_current_env();
    let uinput_accessible = check_path_writable("/dev/uinput");
    let pipewire_or_pulse_available =
        check_audio_socket_available(env.xdg_runtime_dir.as_deref());
    let (portal_screencast_available, portal_remote_desktop_available) =
        if env.dbus_session_bus_address.is_some() {
            probe_xdg_desktop_portal_interfaces()
        } else {
            (false, false)
        };

    LinuxPermissionProbeSnapshot {
        env,
        portal_screencast_available,
        portal_remote_desktop_available,
        uinput_accessible,
        pipewire_or_pulse_available,
    }
}

/// 通过 `libc::access(W_OK)` 检查 `/dev/uinput` 是否对当前进程可写。
fn check_path_writable(path: &str) -> bool {
    let Ok(c_path) = CString::new(path) else {
        return false;
    };
    // SAFETY: `c_path` 为合法 NUL 结尾路径字符串。
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

/// 检查 `XDG_RUNTIME_DIR` 下是否存在 PipeWire 或 PulseAudio 活跃套接字。
fn check_audio_socket_available(xdg_runtime_dir: Option<&str>) -> bool {
    let Some(dir) = xdg_runtime_dir else {
        return false;
    };
    let base = Path::new(dir);
    base.join("pipewire-0").exists() || base.join("pulse").join("native").exists()
}

/// 在独立轻量 Tokio 线程上通过 `zbus` 查询 `org.freedesktop.portal.Desktop` 内省 XML，
/// 检测 `ScreenCast` 与 `RemoteDesktop` 接口是否由当前桌面 Portal 提供。
fn probe_xdg_desktop_portal_interfaces() -> (bool, bool) {
    let handle = std::thread::Builder::new()
        .name("nndesk-portal-probe".to_owned())
        .spawn(|| {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return (false, false);
            };
            rt.block_on(async {
                let Ok(conn) = zbus::Connection::session().await else {
                    return (false, false);
                };
                let Ok(reply) = conn
                    .call_method(
                        Some("org.freedesktop.portal.Desktop"),
                        "/org/freedesktop/portal/desktop",
                        Some("org.freedesktop.DBus.Introspectable"),
                        "Introspect",
                        &(),
                    )
                    .await
                else {
                    return (false, false);
                };
                let Ok(xml) = reply.body().deserialize::<String>() else {
                    return (false, false);
                };
                (
                    xml.contains("org.freedesktop.portal.ScreenCast"),
                    xml.contains("org.freedesktop.portal.RemoteDesktop"),
                )
            })
        });

    handle
        .ok()
        .and_then(|join| join.join().ok())
        .unwrap_or((false, false))
}

/// 在独立轻量 Tokio 线程上通过 `zbus` 查询 `org.freedesktop.DBus.NameHasOwner("org.kde.StatusNotifierWatcher")`。
/// 限制短超时并在任何连接错误、D-Bus 错误或超时场景下 fail-closed 返回 `false`。
pub(super) fn probe_status_notifier_watcher_available() -> bool {
    let handle = std::thread::Builder::new()
        .name("nndesk-sni-probe".to_owned())
        .spawn(|| {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return false;
            };
            rt.block_on(async {
                let probe = async {
                    let conn = zbus::Connection::session().await.ok()?;
                    let reply = conn
                        .call_method(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            Some("org.freedesktop.DBus"),
                            "NameHasOwner",
                            &("org.kde.StatusNotifierWatcher",),
                        )
                        .await
                        .ok()?;
                    reply.body().deserialize::<bool>().ok()
                };
                tokio::time::timeout(std::time::Duration::from_millis(800), probe)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or(false)
            })
        });

    handle
        .ok()
        .and_then(|join| join.join().ok())
        .unwrap_or(false)
}
