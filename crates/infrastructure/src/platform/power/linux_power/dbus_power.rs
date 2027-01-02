//! Linux `org.freedesktop.login1` 电源动作与短周期 D-Bus 阻塞执行器。
//!
//! 拆分自 `power/linux_power.rs`，仅在 `target_os = "linux"` 编译。
//!
//! @author kongweiguang

use std::{future::Future, process::Command, thread};

use zbus::{Connection, zvariant::OwnedObjectPath};

use crate::error::InfraError;

/// 锁定当前用户桌面会话：优先 `org.freedesktop.login1.Session.Lock`，失败回落 `loginctl lock-session`。
pub(super) fn lock_session() -> Result<(), InfraError> {
    call_login1_current_session_method("lock_screen", "Lock")
        .or_else(|_| run_command_checked("lock_screen", "loginctl", &["lock-session"]))
}

/// 注销当前用户桌面会话：优先 `org.freedesktop.login1.Session.Terminate`，失败回落 `loginctl terminate-session`。
pub(super) fn terminate_session() -> Result<(), InfraError> {
    call_login1_current_session_method("sign_out", "Terminate").or_else(|_| {
        let session_id = std::env::var("XDG_SESSION_ID").unwrap_or_default();
        if session_id.trim().is_empty() {
            Err(InfraError::SystemControl {
                action: "sign_out",
                reason: "无法定位当前 Linux 会话 ID（XDG_SESSION_ID 为空且 login1 解析失败）"
                    .to_owned(),
            })
        } else {
            run_command_checked(
                "sign_out",
                "loginctl",
                &["terminate-session", session_id.trim()],
            )
        }
    })
}

/// 通过 `org.freedesktop.login1.Manager.Reboot(false)` 执行宿主机重启。
pub(super) fn reboot_system() -> Result<(), InfraError> {
    run_dbus_blocking("restart", async {
        let conn = Connection::system()
            .await
            .map_err(|err| InfraError::SystemControl {
                action: "restart",
                reason: format!("连接 D-Bus System bus 失败：{err}"),
            })?;
        conn.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Reboot",
            &(false,),
        )
        .await
        .map(|_| ())
        .map_err(|err| InfraError::SystemControl {
            action: "restart",
            reason: format!("调用 login1.Manager.Reboot 失败：{err}"),
        })
    })
}

/// 通过 `org.freedesktop.login1.Manager.PowerOff(false)` 执行宿主机关机。
pub(super) fn power_off_system() -> Result<(), InfraError> {
    run_dbus_blocking("shutdown", async {
        let conn = Connection::system()
            .await
            .map_err(|err| InfraError::SystemControl {
                action: "shutdown",
                reason: format!("连接 D-Bus System bus 失败：{err}"),
            })?;
        conn.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "PowerOff",
            &(false,),
        )
        .await
        .map(|_| ())
        .map_err(|err| InfraError::SystemControl {
            action: "shutdown",
            reason: format!("调用 login1.Manager.PowerOff 失败：{err}"),
        })
    })
}

/// 在 `org.freedesktop.login1` 上定位当前会话对象路径并调用指定会话方法（`Lock` / `Terminate`）。
fn call_login1_current_session_method(
    action: &'static str,
    method: &'static str,
) -> Result<(), InfraError> {
    let session_id = std::env::var("XDG_SESSION_ID")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let pid = std::process::id();

    run_dbus_blocking(action, async move {
        let conn = Connection::system()
            .await
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("连接 D-Bus System bus 失败：{err}"),
            })?;

        let session_path: OwnedObjectPath = if let Some(ref sid) = session_id {
            let reply = conn
                .call_method(
                    Some("org.freedesktop.login1"),
                    "/org/freedesktop/login1",
                    Some("org.freedesktop.login1.Manager"),
                    "GetSession",
                    &(sid.as_str(),),
                )
                .await
                .map_err(|err| InfraError::SystemControl {
                    action,
                    reason: format!("login1.GetSession({sid}) 失败：{err}"),
                })?;
            reply
                .body()
                .deserialize()
                .map_err(|err| InfraError::SystemControl {
                    action,
                    reason: format!("解析 login1 会话路径失败：{err}"),
                })?
        } else {
            let reply = conn
                .call_method(
                    Some("org.freedesktop.login1"),
                    "/org/freedesktop/login1",
                    Some("org.freedesktop.login1.Manager"),
                    "GetSessionByPID",
                    &(pid,),
                )
                .await
                .map_err(|err| InfraError::SystemControl {
                    action,
                    reason: format!("login1.GetSessionByPID({pid}) 失败：{err}"),
                })?;
            reply
                .body()
                .deserialize()
                .map_err(|err| InfraError::SystemControl {
                    action,
                    reason: format!("解析 login1 会话路径失败：{err}"),
                })?
        };

        conn.call_method(
            Some("org.freedesktop.login1"),
            session_path.as_str(),
            Some("org.freedesktop.login1.Session"),
            method,
            &(),
        )
        .await
        .map(|_| ())
        .map_err(|err| InfraError::SystemControl {
            action,
            reason: format!("调用 login1.Session.{method} 失败：{err}"),
        })
    })
}

/// 在独立单线程 Tokio 运行时上执行短周期 D-Bus 异步调用，避免在外部已有 Tokio 运行时线程内直接 `block_on` 引发 panic。
pub(super) fn run_dbus_blocking<F, T>(action: &'static str, future: F) -> Result<T, InfraError>
where
    F: Future<Output = Result<T, InfraError>> + Send + 'static,
    T: Send + 'static,
{
    let join = thread::Builder::new()
        .name("nndesk-dbus-call".to_owned())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| InfraError::SystemControl {
                    action,
                    reason: format!("创建临时 Tokio D-Bus 运行时失败：{err}"),
                })?;
            rt.block_on(future)
        })
        .map_err(|err| InfraError::SystemControl {
            action,
            reason: format!("启动 D-Bus 执行线程失败：{err}"),
        })?;

    join.join().map_err(|_| InfraError::SystemControl {
        action,
        reason: "D-Bus 执行线程异常 panic".to_owned(),
    })?
}

/// 执行外部系统命令并检查退出码。
pub(super) fn run_command_checked(
    action: &'static str,
    program: &str,
    args: &[&str],
) -> Result<(), InfraError> {
    let output =
        Command::new(program)
            .args(args)
            .output()
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("执行 {program} 失败：{err}"),
            })?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(InfraError::SystemControl {
            action,
            reason: format!(
                "执行 {program} 返回非零退出码（{}）：{}",
                output.status,
                stderr.trim()
            ),
        })
    }
}
