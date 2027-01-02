//! Linux `zbus` 解耦双层防休眠后端（System bus `login1` + 长驻 Session bus 抑制线程）。
//!
//! 拆分自 `power/linux_power.rs`，仅在 `target_os = "linux"` 编译。
//!
//! @author kongweiguang

use std::{
    os::fd::OwnedFd,
    sync::{Mutex, mpsc},
    thread::{self, JoinHandle},
};

use zbus::Connection;

use super::{
    dbus_power::run_dbus_blocking,
    sleep::{LinuxSleepInhibitBackend, SessionInhibitProvider},
};
use crate::error::InfraError;

/// Session bus 长驻抑制线程句柄：保持 `zbus::Connection::session()` 存活，释放时发送 `UnInhibit`。
struct SessionInhibitWorker {
    stop_tx: Option<mpsc::Sender<()>>,
    join: Option<JoinHandle<Result<(), InfraError>>>,
}

impl SessionInhibitWorker {
    /// 通知后台 Session bus 抑制线程调用 `UnInhibit` 并优雅退出。
    fn stop(&mut self) -> Result<(), InfraError> {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            return join.join().map_err(|_| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "Session bus 防息屏工作线程异常 panic".to_owned(),
            })?;
        }
        Ok(())
    }
}

/// 基于真实 `zbus` 的解耦双层 Linux 防休眠后端。
pub(super) struct ZbusDualLayerInhibitBackend {
    system_fd: Mutex<Option<OwnedFd>>,
    session_worker: Mutex<Option<SessionInhibitWorker>>,
}

impl ZbusDualLayerInhibitBackend {
    pub(super) fn new() -> Self {
        Self {
            system_fd: Mutex::new(None),
            session_worker: Mutex::new(None),
        }
    }
}

impl LinuxSleepInhibitBackend for ZbusDualLayerInhibitBackend {
    /// 通过 System bus `org.freedesktop.login1.Manager.Inhibit("idle:sleep", ...)` 获取并持有抑制 FD。
    fn acquire_system_inhibit(&self, reason: &str) -> Result<(), InfraError> {
        let reason_owned = reason.to_owned();
        let fd = run_dbus_blocking("linux_sleep_inhibit", async move {
            let conn = Connection::system()
                .await
                .map_err(|err| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: format!("连接 D-Bus System bus 失败：{err}"),
                })?;
            let reply = conn
                .call_method(
                    Some("org.freedesktop.login1"),
                    "/org/freedesktop/login1",
                    Some("org.freedesktop.login1.Manager"),
                    "Inhibit",
                    &("idle:sleep", "NNDesk", reason_owned.as_str(), "block"),
                )
                .await
                .map_err(|err| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: format!("调用 login1.Manager.Inhibit 失败：{err}"),
                })?;
            let zfd: zbus::zvariant::OwnedFd =
                reply
                    .body()
                    .deserialize()
                    .map_err(|err| InfraError::SystemControl {
                        action: "linux_sleep_inhibit",
                        reason: format!("解析 login1.Manager.Inhibit 返回 FD 失败：{err}"),
                    })?;
            Ok(OwnedFd::from(zfd))
        })?;

        let mut guard = self
            .system_fd
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "System bus FD 锁已中毒".to_owned(),
            })?;
        *guard = Some(fd);
        Ok(())
    }

    /// 释放持有的 `login1` 抑制 FD（Drop `OwnedFd` 即刻向内核关闭描述符并解除抑制）。
    fn release_system_inhibit(&self) -> Result<(), InfraError> {
        let mut guard = self
            .system_fd
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "System bus FD 锁已中毒".to_owned(),
            })?;
        let _ = guard.take();
        Ok(())
    }

    /// 启动独立轻量后台线程维持 `zbus::Connection::session()` 存活，并按优先级申请桌面防息屏 cookie。
    fn acquire_session_inhibit(&self, reason: &str) -> Result<SessionInhibitProvider, InfraError> {
        let reason_owned = reason.to_owned();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<SessionInhibitProvider, InfraError>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let join = thread::Builder::new()
            .name("nndesk-dbus-session-inhibit".to_owned())
            .spawn(move || -> Result<(), InfraError> {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| InfraError::SystemControl {
                        action: "linux_sleep_inhibit",
                        reason: format!("创建 D-Bus Session bus 运行时失败：{err}"),
                    })?;

                let acquired = rt.block_on(acquire_session_cookie(&reason_owned));
                let (conn, provider, cookie) = match acquired {
                    Ok(tuple) => {
                        let _ = ready_tx.send(Ok(tuple.1));
                        tuple
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return Ok(());
                    }
                };

                // 阻塞等待释放信号；期间 `conn` 保持打开状态，防止 D-Bus 自动吊销抑制 cookie。
                let _ = stop_rx.recv();
                rt.block_on(release_session_cookie(&conn, provider, cookie))
            })
            .map_err(|err| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: format!("启动 Session bus 防息屏线程失败：{err}"),
            })?;

        let provider = ready_rx.recv().map_err(|_| InfraError::SystemControl {
            action: "linux_sleep_inhibit",
            reason: "Session bus 防息屏线程在初始化前异常退出".to_owned(),
        })??;

        let mut guard = self
            .session_worker
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "Session bus 工作线程锁已中毒".to_owned(),
            })?;
        *guard = Some(SessionInhibitWorker {
            stop_tx: Some(stop_tx),
            join: Some(join),
        });
        Ok(provider)
    }

    /// 通知后台线程执行 `UnInhibit` 并回收线程。
    fn release_session_inhibit(&self) -> Result<(), InfraError> {
        let mut worker = {
            let mut guard =
                self.session_worker
                    .lock()
                    .map_err(|_| InfraError::SystemControl {
                        action: "linux_sleep_inhibit",
                        reason: "Session bus 工作线程锁已中毒".to_owned(),
                    })?;
            guard.take()
        };
        if let Some(ref mut active) = worker {
            active.stop()?;
        }
        Ok(())
    }
}

/// 依次尝试 `ScreenSaver`、`gnome.SessionManager`、`PowerManagement.Inhibit` 获取桌面抑制 cookie。
async fn acquire_session_cookie(
    reason: &str,
) -> Result<(Connection, SessionInhibitProvider, u32), InfraError> {
    let conn = Connection::session()
        .await
        .map_err(|err| InfraError::SystemControl {
            action: "linux_sleep_inhibit",
            reason: format!("连接 D-Bus Session bus 失败：{err}"),
        })?;

    let mut errors = Vec::new();

    // 1. org.freedesktop.ScreenSaver
    match conn
        .call_method(
            Some("org.freedesktop.ScreenSaver"),
            "/org/freedesktop/ScreenSaver",
            Some("org.freedesktop.ScreenSaver"),
            "Inhibit",
            &("NNDesk", reason),
        )
        .await
    {
        Ok(reply) => {
            if let Ok(cookie) = reply.body().deserialize::<u32>() {
                return Ok((conn, SessionInhibitProvider::FreeDesktopScreenSaver, cookie));
            }
        }
        Err(err) => errors.push(format!("ScreenSaver: {err}")),
    }

    // 2. org.gnome.SessionManager（flags = 4 suspend | 8 idle = 12）
    match conn
        .call_method(
            Some("org.gnome.SessionManager"),
            "/org/gnome/SessionManager",
            Some("org.gnome.SessionManager"),
            "Inhibit",
            &("com.kongweiguang.nndesk", 0u32, reason, 12u32),
        )
        .await
    {
        Ok(reply) => {
            if let Ok(cookie) = reply.body().deserialize::<u32>() {
                return Ok((conn, SessionInhibitProvider::GnomeSessionManager, cookie));
            }
        }
        Err(err) => errors.push(format!("gnome.SessionManager: {err}")),
    }

    // 3. org.freedesktop.PowerManagement.Inhibit
    match conn
        .call_method(
            Some("org.freedesktop.PowerManagement.Inhibit"),
            "/org/freedesktop/PowerManagement/Inhibit",
            Some("org.freedesktop.PowerManagement.Inhibit"),
            "Inhibit",
            &("NNDesk", reason),
        )
        .await
    {
        Ok(reply) => {
            if let Ok(cookie) = reply.body().deserialize::<u32>() {
                return Ok((
                    conn,
                    SessionInhibitProvider::FreeDesktopPowerManagement,
                    cookie,
                ));
            }
        }
        Err(err) => errors.push(format!("PowerManagement: {err}")),
    }

    Err(InfraError::SystemControl {
        action: "linux_sleep_inhibit",
        reason: format!(
            "所有 Session bus 防息屏接口均不可用（{}）",
            errors.join("; ")
        ),
    })
}

/// 向对应的 Session bus 提供者调用配对的 `UnInhibit`/`Uninhibit` 释放抑制 cookie。
async fn release_session_cookie(
    conn: &Connection,
    provider: SessionInhibitProvider,
    cookie: u32,
) -> Result<(), InfraError> {
    let (dest, path, iface, method) = match provider {
        SessionInhibitProvider::FreeDesktopScreenSaver => (
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
            "UnInhibit",
        ),
        SessionInhibitProvider::GnomeSessionManager => (
            "org.gnome.SessionManager",
            "/org/gnome/SessionManager",
            "org.gnome.SessionManager",
            "Uninhibit",
        ),
        SessionInhibitProvider::FreeDesktopPowerManagement => (
            "org.freedesktop.PowerManagement.Inhibit",
            "/org/freedesktop/PowerManagement/Inhibit",
            "org.freedesktop.PowerManagement.Inhibit",
            "UnInhibit",
        ),
    };
    conn.call_method(Some(dest), path, Some(iface), method, &(cookie,))
        .await
        .map(|_| ())
        .map_err(|err| InfraError::SystemControl {
            action: "linux_sleep_inhibit",
            reason: format!("调用 {iface}.{method}({cookie}) 失败：{err}"),
        })
}
