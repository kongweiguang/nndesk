//! Linux Wayland 原生采屏器与 XDG Desktop Portal (`RemoteDesktop` + `ScreenCast`) 联合会话管理器。
//!
//! 关键治本设计：
//! - 纯 Rust `zbus 5` 驱动 D-Bus，彻底消除 GLib/GIO 与 GStreamer 依赖；
//! - **先订阅 `org.freedesktop.portal.Request::Response` 信号再发起 D-Bus 方法调用**，根除竞态丢响应；
//! - 联合会话中严格把 `persist_mode = 2` 与 `restore_token` 传给 `RemoteDesktop.SelectDevices`
//!   （而非 `ScreenCast.SelectSources`），根治重连反复弹系统授权框的顽疾；
//! - 收到新 `restore_token` 立即按 `XDG_SESSION_DESKTOP` 分后缀落盘，遇 `no_streams` 自动清理旧令牌并重试一次；
//! - 将 `OpenPipeWireRemote` 返回的 `OwnedFd` 交由 `linux_pipewire_dl::PipeWireDlStream` 零 GStreamer 采集。
//!
//! @author kongweiguang

mod parse;
mod portal;

use std::sync::{Arc, Mutex, OnceLock};

use nndesk_application::{
    AppError,
    ports::media::{CaptureOutcome, DisplayInfo, ScreenCapturer},
};
use nndesk_domain::CursorCaptureMode;
use tracing::info;
use zbus::{Connection, zvariant::OwnedObjectPath};

use self::{
    parse::select_stream_index,
    portal::{close_portal_session, establish_portal_session, open_pipewire_remote_fd},
};
use crate::{capture::linux_pipewire_dl::PipeWireDlStream, frame_pool::FrameBufferPool};

/// XDG ScreenCast `cursor_mode`：不在视频中合成光标。
pub const CURSOR_MODE_HIDDEN: u32 = 1;
/// XDG ScreenCast `cursor_mode`：将光标烘焙进视频。
pub const CURSOR_MODE_EMBEDDED: u32 = 2;

static ACTIVE_PORTAL_SESSION: OnceLock<Mutex<Option<Arc<WaylandPortalSharedSession>>>> =
    OnceLock::new();

/// Portal `Start` 响应中解析出的单个 PipeWire 显示器流元数据。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WaylandPortalStreamInfo {
    pub display_id: u16,
    pub pipewire_node_id: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub pos_x: i32,
    pub pos_y: i32,
    pub name: String,
}

impl WaylandPortalStreamInfo {
    /// 转换为应用层通用的 `DisplayInfo`。
    pub fn to_display_info(&self, is_primary: bool) -> DisplayInfo {
        DisplayInfo {
            id: self.display_id,
            name: self.name.clone(),
            model_name: crate::capture::normalize_monitor_model_name(&self.name),
            width: self.logical_width,
            height: self.logical_height,
            refresh_hz: 60,
            x: self.pos_x,
            y: self.pos_y,
            is_primary,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }
    }
}

/// 采屏端与 `WaylandPortalInjector` 共享的 XDG Desktop Portal 会话句柄。
#[derive(Debug)]
pub struct WaylandPortalSharedSession {
    pub conn: Connection,
    pub session_path: OwnedObjectPath,
    pub remote_desktop_enabled: bool,
    /// `SelectSources` 已接受且当前 PipeWire 流实际使用的光标形态。
    pub cursor_capture_mode: CursorCaptureMode,
    /// 本次会话协商时使用的 Portal 选项与能力快照，避免无效重建和重复授权。
    pub cursor_mode_option: u32,
    pub available_cursor_modes: u32,
    pub streams: Vec<WaylandPortalStreamInfo>,
    pub xdg_current_desktop: Option<String>,
    pub kwin_version: Option<String>,
}

/// 返回当前活跃且启用了 `RemoteDesktop` 的共享 Portal 会话（供 `WaylandPortalInjector` 复用同一会话）。
pub fn active_wayland_portal_session() -> Option<Arc<WaylandPortalSharedSession>> {
    let lock = ACTIVE_PORTAL_SESSION.get_or_init(|| Mutex::new(None));
    lock.lock().ok().and_then(|guard| guard.clone())
}

/// 更新进程内活跃的共享 Portal 会话注册表。
fn set_active_wayland_portal_session(session: Option<Arc<WaylandPortalSharedSession>>) {
    let lock = ACTIVE_PORTAL_SESSION.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = session;
    }
}

/// 只清理属于当前实例的活跃会话，避免热替换时旧实例 Drop 误删新会话注册。
fn clear_active_wayland_portal_session(session: &Arc<WaylandPortalSharedSession>) {
    let lock = ACTIVE_PORTAL_SESSION.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock()
        && guard
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, session))
    {
        *guard = None;
    }
}

/// Portal 光标选项与领域层真实形态的确认结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortalCursorModeSelection {
    pub option: u32,
    pub capture_mode: CursorCaptureMode,
}

/// 根据 Portal 能力位掩码选择可诚实报告的光标形态；当前不解析 metadata，因此绝不伪装 Separate。
pub fn resolve_portal_cursor_mode(
    requested: CursorCaptureMode,
    available_modes: u32,
) -> PortalCursorModeSelection {
    let hidden = || PortalCursorModeSelection {
        option: CURSOR_MODE_HIDDEN,
        capture_mode: CursorCaptureMode::Excluded,
    };
    let embedded = || PortalCursorModeSelection {
        option: CURSOR_MODE_EMBEDDED,
        capture_mode: CursorCaptureMode::Embedded,
    };
    match requested {
        CursorCaptureMode::Excluded if available_modes & CURSOR_MODE_HIDDEN != 0 => hidden(),
        CursorCaptureMode::Embedded if available_modes & CURSOR_MODE_EMBEDDED != 0 => embedded(),
        _ if available_modes & CURSOR_MODE_EMBEDDED != 0 => embedded(),
        _ if available_modes & CURSOR_MODE_HIDDEN != 0 => hidden(),
        // 属性缺失或旧 Portal 未通告位掩码时沿用既有 Embedded 行为；SelectSources 失败会直接报错。
        _ => embedded(),
    }
}

/// Wayland XDG Desktop Portal + 动态加载 PipeWire 原生屏幕采集器。
pub struct WaylandPortalCapturer {
    rt: tokio::runtime::Runtime,
    shared_session: Arc<WaylandPortalSharedSession>,
    pw_stream: PipeWireDlStream,
    pool: FrameBufferPool,
    selected_idx: usize,
}

impl WaylandPortalCapturer {
    /// 按宿主媒体配置的保守默认值 `Excluded` 创建 Portal 会话。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        Self::new_with_cursor_mode(display_id, pool, CursorCaptureMode::Excluded)
    }

    /// 按请求形态建立 Portal 会话，并在 `SelectSources` 前查询真实能力位掩码。
    pub fn new_with_cursor_mode(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        cursor_capture_mode: CursorCaptureMode,
    ) -> Result<Self, AppError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| {
                AppError::Media(format!("创建 Wayland Portal Tokio 运行时失败：{err}"))
            })?;

        let (shared_session, pipewire_fd) =
            rt.block_on(establish_portal_session(cursor_capture_mode))?;
        let selected_idx = select_stream_index(&shared_session.streams, display_id);
        let stream_info = &shared_session.streams[selected_idx];

        let pw_stream = PipeWireDlStream::connect(
            pipewire_fd,
            stream_info.pipewire_node_id,
            stream_info.display_id,
            stream_info.logical_width,
            stream_info.logical_height,
            pool.clone(),
        )?;

        if shared_session.remote_desktop_enabled {
            set_active_wayland_portal_session(Some(Arc::clone(&shared_session)));
        }

        info!(
            stream_count = shared_session.streams.len(),
            selected_node = stream_info.pipewire_node_id,
            remote_desktop = shared_session.remote_desktop_enabled,
            "Linux Wayland Portal + PipeWire 屏幕采集器已就绪"
        );

        Ok(Self {
            rt,
            shared_session,
            pw_stream,
            pool,
            selected_idx,
        })
    }

    /// 返回当前 Portal 流已确认的真实光标形态。
    pub fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.shared_session.cursor_capture_mode
    }

    /// Portal 的 `SelectSources` 每会话仅允许一次，因此跨模式热改必须重建采集与输入会话。
    /// 此处保留原会话并明确报错，避免静默断开既有 `WaylandPortalInjector` 或谎报模式已生效。
    pub fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let selection =
            resolve_portal_cursor_mode(mode, self.shared_session.available_cursor_modes);
        if selection.option == self.shared_session.cursor_mode_option
            && selection.capture_mode == self.cursor_capture_mode()
        {
            return Ok(selection.capture_mode);
        }
        Err(AppError::InvalidState(
            "Wayland Portal 光标形态仅可在创建会话时协商；请使用带模式的工厂入口同步重建采集器与输入注入器"
                .to_owned(),
        ))
    }

    /// 返回与 `WaylandPortalInjector` 共享的底层 Portal 会话句柄。
    pub fn shared_session(&self) -> Arc<WaylandPortalSharedSession> {
        Arc::clone(&self.shared_session)
    }

    /// 返回当前已建立流列表对应的 `DisplayInfo`。
    fn build_display_infos(&self) -> Vec<DisplayInfo> {
        self.shared_session
            .streams
            .iter()
            .enumerate()
            .map(|(idx, s)| s.to_display_info(idx == 0))
            .collect()
    }
}

impl ScreenCapturer for WaylandPortalCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(self.build_display_infos())
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let new_idx = select_stream_index(&self.shared_session.streams, Some(display_id));
        if new_idx == self.selected_idx {
            return Ok(());
        }
        let target = &self.shared_session.streams[new_idx];
        let fd = self.rt.block_on(open_pipewire_remote_fd(
            &self.shared_session.conn,
            &self.shared_session.session_path,
        ))?;
        let next_stream = PipeWireDlStream::connect(
            fd,
            target.pipewire_node_id,
            target.display_id,
            target.logical_width,
            target.logical_height,
            self.pool.clone(),
        )?;
        self.pw_stream = next_stream;
        self.selected_idx = new_idx;
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.pw_stream.capture_next(timeout_ms)
    }

    /// 返回 Portal/PipeWire 后端诊断短标签。
    fn backend_label(&self) -> Option<&'static str> {
        Some("PipeWire")
    }

    /// 返回 `SelectSources` 已确认的真实光标形态。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        WaylandPortalCapturer::cursor_capture_mode(self)
    }

    /// 同模式直接确认；跨模式请求明确要求整组重建，不断开既有输入会话。
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        WaylandPortalCapturer::set_cursor_capture_mode(self, mode)
    }
}

impl Drop for WaylandPortalCapturer {
    fn drop(&mut self) {
        if self.shared_session.remote_desktop_enabled {
            clear_active_wayland_portal_session(&self.shared_session);
        }
        let conn = self.shared_session.conn.clone();
        let path = self.shared_session.session_path.clone();
        self.rt.block_on(async move {
            let _ = close_portal_session(&conn, &path).await;
        });
    }
}
