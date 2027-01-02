//! XDG Desktop Portal (`RemoteDesktop` + `ScreenCast`) D-Bus 联合握手异步实现子模块。
//!
//! 拆离自 `linux_wayland.rs` 以保持采集器对象与 D-Bus 协议状态机各自 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    fs,
    future::poll_fn,
    os::fd::OwnedFd,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use nndesk_application::AppError;
use nndesk_domain::CursorCaptureMode;
use tracing::{debug, info, warn};
use zbus::{
    Connection, MatchRule, MessageStream, Proxy,
    export::{futures_core::Stream, serde::Serialize},
    zvariant::{OwnedFd as ZbusOwnedFd, OwnedObjectPath, OwnedValue, Value},
};

use super::{
    CURSOR_MODE_EMBEDDED, WaylandPortalSharedSession, WaylandPortalStreamInfo,
    parse::{
        build_predicted_request_path, extract_string_from_owned_value,
        load_restore_token_from_disk, next_unique_token, parse_portal_streams,
        resolve_token_file_path, save_restore_token_to_disk,
    },
    resolve_portal_cursor_mode,
};
use crate::capture::linux_session::{
    LinuxSessionEnv, PORTAL_PERSIST_UNTIL_REVOKED, PortalRecoveryAction,
    PortalRestoreTokenStateMachine, PortalStartOutcome, desktop_env_contains,
};

const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const PORTAL_REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const PORTAL_SESSION_IFACE: &str = "org.freedesktop.portal.Session";

const SOURCE_TYPE_MONITOR: u32 = 1;
const DEVICE_TYPE_KEYBOARD: u32 = 1;
const DEVICE_TYPE_POINTER: u32 = 2;

const PORTAL_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const PORTAL_START_TIMEOUT: Duration = Duration::from_secs(60);

async fn query_available_cursor_modes(conn: &Connection) -> Result<u32, AppError> {
    let query = async {
        let proxy = Proxy::new(conn, PORTAL_BUS_NAME, PORTAL_OBJECT_PATH, SCREENCAST_IFACE)
            .await
            .map_err(|err| AppError::Media(format!("创建 ScreenCast 属性代理失败：{err}")))?;
        proxy
            .get_property::<u32>("AvailableCursorModes")
            .await
            .map_err(|err| AppError::Media(format!("查询 AvailableCursorModes 失败：{err}")))
    };
    tokio::time::timeout(PORTAL_CALL_TIMEOUT, query)
        .await
        .map_err(|_| AppError::Timeout("查询 Portal 光标能力超时".to_owned()))?
}

/// 建立完整 Portal 会话并返回共享句柄与 PipeWire `OwnedFd`，内置失效 `restore_token` 自动清盘重试。
pub(super) async fn establish_portal_session(
    requested_cursor_mode: CursorCaptureMode,
) -> Result<(Arc<WaylandPortalSharedSession>, OwnedFd), AppError> {
    let conn = Connection::session()
        .await
        .map_err(|err| AppError::Media(format!("连接 D-Bus Session 总线失败：{err}")))?;

    let env = LinuxSessionEnv::from_process();
    let token_path = resolve_token_file_path(&env);
    let initial_token = token_path.as_deref().and_then(load_restore_token_from_disk);
    let mut token_sm = PortalRestoreTokenStateMachine::new(initial_token);

    let kwin_version = if desktop_env_contains(env.xdg_current_desktop.as_deref(), "KDE") {
        query_kwin_version(&conn).await
    } else {
        None
    };
    let available_cursor_modes = match query_available_cursor_modes(&conn).await {
        Ok(modes) => modes,
        Err(err) => {
            warn!("读取 Portal 光标能力失败，按既有 Embedded 兼容路径协商：{err}");
            CURSOR_MODE_EMBEDDED
        }
    };
    let cursor_selection =
        resolve_portal_cursor_mode(requested_cursor_mode, available_cursor_modes);

    for attempt in 0..2 {
        let token_for_attempt = token_sm.current_token().map(str::to_owned);
        let (session_path, remote_desktop_enabled) = match open_combined_remote_desktop_session(
            &conn,
            token_for_attempt.as_deref(),
            cursor_selection.option,
        )
        .await
        {
            Ok(path) => (path, true),
            Err(err) => {
                warn!("RemoteDesktop 联合会话创建失败，回退至纯 ScreenCast 会话：{err}");
                let path = open_screencast_only_session(
                    &conn,
                    token_for_attempt.as_deref(),
                    cursor_selection.option,
                )
                .await?;
                (path, false)
            }
        };

        let start_iface = if remote_desktop_enabled {
            REMOTE_DESKTOP_IFACE
        } else {
            SCREENCAST_IFACE
        };

        let (outcome, streams) = start_portal_session(&conn, start_iface, &session_path).await;
        match token_sm.on_start_outcome(outcome) {
            PortalRecoveryAction::Ready { persist_token } => {
                if let Some(new_tok) = persist_token
                    && let Some(path) = token_path.as_deref()
                {
                    if let Err(err) = save_restore_token_to_disk(path, &new_tok) {
                        warn!(
                            path = %path.display(),
                            "保存 Portal restore_token 到磁盘失败：{err}"
                        );
                    } else {
                        info!(path = %path.display(), "已持久化最新 Portal restore_token");
                    }
                }
                let pw_fd = open_pipewire_remote_fd(&conn, &session_path).await?;
                let shared = Arc::new(WaylandPortalSharedSession {
                    conn,
                    session_path,
                    remote_desktop_enabled,
                    cursor_capture_mode: cursor_selection.capture_mode,
                    cursor_mode_option: cursor_selection.option,
                    available_cursor_modes,
                    streams,
                    xdg_current_desktop: env.xdg_current_desktop,
                    kwin_version,
                });
                return Ok((shared, pw_fd));
            }
            PortalRecoveryAction::ClearTokenAndRetryOnce => {
                warn!(
                    attempt,
                    "Portal 使用旧 restore_token 返回空流（no_streams），自动清除旧令牌并无令牌重试一次"
                );
                if let Some(path) = token_path.as_deref() {
                    let _ = fs::remove_file(path);
                }
                let _ = close_portal_session(&conn, &session_path).await;
                continue;
            }
            PortalRecoveryAction::Abort(reason) => {
                let _ = close_portal_session(&conn, &session_path).await;
                return Err(AppError::Media(reason));
            }
        }
    }

    Err(AppError::Media(
        "XDG Desktop Portal 恢复令牌重试后仍无法建立有效采屏会话".to_owned(),
    ))
}

/// 尝试创建 `RemoteDesktop` + `ScreenCast` 联合会话：
/// `persist_mode = 2` 与 `restore_token` 严格传入 `RemoteDesktop.SelectDevices`。
async fn open_combined_remote_desktop_session(
    conn: &Connection,
    restore_token: Option<&str>,
    cursor_mode: u32,
) -> Result<OwnedObjectPath, AppError> {
    let session_token = next_unique_token("nndesk_rd_sess");
    let session_path = call_create_session(conn, REMOTE_DESKTOP_IFACE, &session_token).await?;

    // 1. RemoteDesktop.SelectDevices（携带 persist_mode = 2 与 restore_token）。
    let dev_token = next_unique_token("nndesk_rd_dev");
    let mut dev_opts: HashMap<&str, Value<'_>> = HashMap::new();
    dev_opts.insert("handle_token", Value::from(dev_token.as_str()));
    dev_opts.insert(
        "types",
        Value::from(DEVICE_TYPE_KEYBOARD | DEVICE_TYPE_POINTER),
    );
    dev_opts.insert("persist_mode", Value::from(PORTAL_PERSIST_UNTIL_REVOKED));
    if let Some(tok) = restore_token {
        dev_opts.insert("restore_token", Value::from(tok));
    }
    if let Err(err) = call_portal_request(
        conn,
        REMOTE_DESKTOP_IFACE,
        "SelectDevices",
        &dev_token,
        (&session_path, dev_opts),
        PORTAL_CALL_TIMEOUT,
    )
    .await
    {
        let _ = close_portal_session(conn, &session_path).await;
        return Err(err);
    }

    // 2. ScreenCast.SelectSources（联合会话模式下不重复传 persist_mode/restore_token）。
    let src_token = next_unique_token("nndesk_sc_src");
    let mut src_opts: HashMap<&str, Value<'_>> = HashMap::new();
    src_opts.insert("handle_token", Value::from(src_token.as_str()));
    src_opts.insert("types", Value::from(SOURCE_TYPE_MONITOR));
    src_opts.insert("cursor_mode", Value::from(cursor_mode));
    src_opts.insert("multiple", Value::from(true));
    if let Err(err) = call_portal_request(
        conn,
        SCREENCAST_IFACE,
        "SelectSources",
        &src_token,
        (&session_path, src_opts),
        PORTAL_CALL_TIMEOUT,
    )
    .await
    {
        let _ = close_portal_session(conn, &session_path).await;
        return Err(err);
    }

    Ok(session_path)
}

/// 当合成器不支持 `RemoteDesktop` 时回退创建纯 `ScreenCast` 会话，并在 `SelectSources` 中持久化令牌。
async fn open_screencast_only_session(
    conn: &Connection,
    restore_token: Option<&str>,
    cursor_mode: u32,
) -> Result<OwnedObjectPath, AppError> {
    let session_token = next_unique_token("nndesk_sc_sess");
    let session_path = call_create_session(conn, SCREENCAST_IFACE, &session_token).await?;

    let src_token = next_unique_token("nndesk_sc_only_src");
    let mut src_opts: HashMap<&str, Value<'_>> = HashMap::new();
    src_opts.insert("handle_token", Value::from(src_token.as_str()));
    src_opts.insert("types", Value::from(SOURCE_TYPE_MONITOR));
    src_opts.insert("cursor_mode", Value::from(cursor_mode));
    src_opts.insert("multiple", Value::from(true));
    src_opts.insert("persist_mode", Value::from(PORTAL_PERSIST_UNTIL_REVOKED));
    if let Some(tok) = restore_token {
        src_opts.insert("restore_token", Value::from(tok));
    }

    if let Err(err) = call_portal_request(
        conn,
        SCREENCAST_IFACE,
        "SelectSources",
        &src_token,
        (&session_path, src_opts),
        PORTAL_CALL_TIMEOUT,
    )
    .await
    {
        let _ = close_portal_session(conn, &session_path).await;
        return Err(err);
    }
    Ok(session_path)
}

/// 调用 `CreateSession` 并从 `Request::Response` 中提取 `session_handle`。
async fn call_create_session(
    conn: &Connection,
    interface: &str,
    session_token: &str,
) -> Result<OwnedObjectPath, AppError> {
    let req_token = next_unique_token("nndesk_create");
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(req_token.as_str()));
    opts.insert("session_handle_token", Value::from(session_token));

    let results = call_portal_request(
        conn,
        interface,
        "CreateSession",
        &req_token,
        (opts,),
        PORTAL_CALL_TIMEOUT,
    )
    .await?;

    let handle_val = results.get("session_handle").ok_or_else(|| {
        AppError::Media(format!("{interface}.CreateSession 响应缺少 session_handle"))
    })?;
    let handle_str = extract_string_from_owned_value(handle_val).ok_or_else(|| {
        AppError::Media(format!(
            "{interface}.CreateSession 返回非法 session_handle 类型"
        ))
    })?;
    OwnedObjectPath::try_from(handle_str)
        .map_err(|err| AppError::Media(format!("解析 Portal session_handle 对象路径失败：{err}")))
}

/// 调用 `Start` 启动会话，解析流列表与可能更新的 `restore_token`。
async fn start_portal_session(
    conn: &Connection,
    interface: &str,
    session_path: &OwnedObjectPath,
) -> (PortalStartOutcome, Vec<WaylandPortalStreamInfo>) {
    let req_token = next_unique_token("nndesk_start");
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(req_token.as_str()));

    let results = match call_portal_request(
        conn,
        interface,
        "Start",
        &req_token,
        (session_path, "", opts),
        PORTAL_START_TIMEOUT,
    )
    .await
    {
        Ok(dict) => dict,
        Err(err) => return (PortalStartOutcome::Failed(err.to_string()), Vec::new()),
    };

    let streams = parse_portal_streams(&results);
    if streams.is_empty() {
        return (PortalStartOutcome::NoStreams, Vec::new());
    }

    let new_token = results
        .get("restore_token")
        .and_then(extract_string_from_owned_value);
    (PortalStartOutcome::Success { new_token }, streams)
}

/// 先订阅 `org.freedesktop.portal.Request::Response` 再发起 D-Bus 调用，彻底消除信号竞态。
async fn call_portal_request<B>(
    conn: &Connection,
    interface: &str,
    method: &str,
    handle_token: &str,
    body: B,
    timeout: Duration,
) -> Result<HashMap<String, OwnedValue>, AppError>
where
    B: Serialize + zbus::zvariant::DynamicType,
{
    let request_path = build_predicted_request_path(conn, handle_token)?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PORTAL_BUS_NAME)
        .map_err(|err| AppError::Media(format!("构造 D-Bus sender 规则失败：{err}")))?
        .interface(PORTAL_REQUEST_IFACE)
        .map_err(|err| AppError::Media(format!("构造 D-Bus interface 规则失败：{err}")))?
        .member("Response")
        .map_err(|err| AppError::Media(format!("构造 D-Bus member 规则失败：{err}")))?
        .path(request_path.as_str())
        .map_err(|err| AppError::Media(format!("构造 D-Bus path 规则失败：{err}")))?
        .build();

    // 关键顺序：必须在发出方法调用之前完成 MatchRule 订阅，确保零竞态窗口。
    let mut signal_stream = MessageStream::for_match_rule(rule, conn, Some(4))
        .await
        .map_err(|err| AppError::Media(format!("订阅 Portal Request::Response 信号失败：{err}")))?;

    let reply = conn
        .call_method(
            Some(PORTAL_BUS_NAME),
            PORTAL_OBJECT_PATH,
            Some(interface),
            method,
            &body,
        )
        .await
        .map_err(|err| AppError::Media(format!("调用 {interface}.{method} 失败：{err}")))?;

    if let Ok(actual_path) = reply.body().deserialize::<OwnedObjectPath>()
        && actual_path.as_str() != request_path
    {
        debug!(
            predicted = request_path,
            actual = actual_path.as_str(),
            "Portal 返回的 Request 路径与预测值不同"
        );
    }

    let next_signal = poll_fn(|cx| Pin::new(&mut signal_stream).poll_next(cx));
    let response_msg = tokio::time::timeout(timeout, next_signal)
        .await
        .map_err(|_| {
            AppError::Media(format!(
                "等待 {interface}.{method} 的 Portal Response 超时（{} 秒）",
                timeout.as_secs()
            ))
        })?
        .ok_or_else(|| AppError::Media(format!("{interface}.{method} 响应信号流提前关闭")))?
        .map_err(|err| AppError::Media(format!("读取 {interface}.{method} 响应消息失败：{err}")))?;

    let (response_code, results): (u32, HashMap<String, OwnedValue>) = response_msg
        .body()
        .deserialize()
        .map_err(|err| AppError::Media(format!("反序列化 {interface}.{method} 响应失败：{err}")))?;

    match response_code {
        0 => Ok(results),
        1 => Err(AppError::PermissionDenied(format!(
            "用户在系统弹窗中取消了 {interface}.{method} 授权"
        ))),
        other => Err(AppError::Media(format!(
            "{interface}.{method} 返回异常状态码：{other}"
        ))),
    }
}

/// 调用 `ScreenCast.OpenPipeWireRemote` 获取与当前 Portal 会话绑定的 PipeWire `OwnedFd`。
pub(super) async fn open_pipewire_remote_fd(
    conn: &Connection,
    session_path: &OwnedObjectPath,
) -> Result<OwnedFd, AppError> {
    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let reply = conn
        .call_method(
            Some(PORTAL_BUS_NAME),
            PORTAL_OBJECT_PATH,
            Some(SCREENCAST_IFACE),
            "OpenPipeWireRemote",
            &(session_path, empty_opts),
        )
        .await
        .map_err(|err| {
            AppError::Media(format!("调用 ScreenCast.OpenPipeWireRemote 失败：{err}"))
        })?;

    let zfd: ZbusOwnedFd = reply
        .body()
        .deserialize()
        .map_err(|err| AppError::Media(format!("解析 OpenPipeWireRemote 返回 fd 失败：{err}")))?;
    Ok(OwnedFd::from(zfd))
}

/// 显式关闭 Portal 会话，释放合成器侧录制状态与远程桌面控制权限。
pub(super) async fn close_portal_session(
    conn: &Connection,
    session_path: &OwnedObjectPath,
) -> Result<(), AppError> {
    conn.call_method(
        Some(PORTAL_BUS_NAME),
        session_path.as_str(),
        Some(PORTAL_SESSION_IFACE),
        "Close",
        &(),
    )
    .await
    .map_err(|err| AppError::Media(format!("关闭 Portal 会话失败：{err}")))?;
    Ok(())
}

/// 通过 `org.kde.KWin.supportInformation` 探测当前运行中的 KWin 版本号（供滚轮倍率适配）。
async fn query_kwin_version(conn: &Connection) -> Option<String> {
    let reply = tokio::time::timeout(
        Duration::from_secs(2),
        conn.call_method(
            Some("org.kde.KWin"),
            "/KWin",
            Some("org.kde.KWin"),
            "supportInformation",
            &(),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let info: String = reply.body().deserialize().ok()?;
    info.lines()
        .find_map(|line| line.strip_prefix("KWin version:"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}
