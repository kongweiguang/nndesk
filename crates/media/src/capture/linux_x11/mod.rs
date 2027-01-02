//! Linux X11 原生屏幕与硬件光标采集器（基于纯 Rust `x11rb`：XRandR + XShm + XFixes）。
//!
//! 关键工程防坑设计：
//! - XShm 共享内存段在 `shmat` + `shm::attach().check()` 成功后立即调用 `shmctl(IPC_RMID)`，
//!   由内核引用计数保障进程异常退出也不泄漏 SysV SHM 段；
//! - 通过 `x11rb` 线缆协议原生解码 `XFixesGetCursorImage` 的 `Vec<u32>` ARGB 像素，彻底免疫
//!   64 位 Xlib `c_long` 像素位宽陷阱；
//! - 静态帧比对与 `CursorStateTracker` 增量去重配合，无变化时返回 `CaptureOutcome::Unchanged` 实现 0fps 节能。
//!
//! @author kongweiguang

mod display_shm;

use std::time::Duration;

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DisplayInfo, PixelFormat, ScreenCapturer,
    },
};
use nndesk_domain::CursorCaptureMode;
use tracing::{debug, info, warn};
use x11rb::{
    connection::Connection,
    protocol::{
        shm::ConnectionExt as ShmConnectionExt,
        xfixes::ConnectionExt as XfixesConnectionExt,
        xproto::{ConnectionExt as XprotoConnectionExt, ImageFormat, Window},
    },
    rust_connection::RustConnection,
};

pub use self::display_shm::{convert_xfixes_argb_to_shape, enumerate_x11_displays};
use self::display_shm::{
    X11ShmSegment, copy_x11_zpixmap_to_bgra, enumerate_displays_on_connection, now_unix_micros,
    select_display_index,
};
use crate::{
    capture::cursor::merge_cursor_info_updates,
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
};

/// 基于 `x11rb`（XRandR + XShm + XFixes）的 Linux X11 原生屏幕采集器。
pub struct X11ScreenCapturer {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    displays: Vec<DisplayInfo>,
    selected_idx: usize,
    pool: FrameBufferPool,
    shm_supported: bool,
    xfixes_supported: bool,
    shm_seg: Option<X11ShmSegment>,
    last_frame_bytes: Vec<u8>,
    cursor_tracker: CursorStateTracker,
    last_cursor_serial: Option<u32>,
    pending_cursor: Option<CursorInfo>,
    cursor_capture_mode: CursorCaptureMode,
}

impl X11ScreenCapturer {
    /// 初始化 X11 屏幕采集器，自动探测 XShm 与 XFixes 扩展并锁定目标显示器（`None` 为主屏）。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|err| AppError::Media(format!("连接 X11 显示服务器失败：{err}")))?;
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| AppError::Media(format!("X11 屏幕索引 {screen_num} 无效")))?
            .root;

        let displays = enumerate_displays_on_connection(&conn, screen_num)?;
        let selected_idx = select_display_index(&displays, display_id);

        let shm_supported = conn
            .shm_query_version()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        let xfixes_supported = conn
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        let mut capturer = Self {
            conn,
            screen_num,
            root,
            displays,
            selected_idx,
            pool,
            shm_supported,
            xfixes_supported,
            shm_seg: None,
            last_frame_bytes: Vec::new(),
            cursor_tracker: CursorStateTracker::new(),
            last_cursor_serial: None,
            pending_cursor: None,
            cursor_capture_mode: CursorCaptureMode::Separate,
        };
        capturer.rebuild_shm_segment();
        info!(
            display_count = capturer.displays.len(),
            selected = capturer.displays[capturer.selected_idx].name,
            shm_supported,
            xfixes_supported,
            "Linux X11 (x11rb) 屏幕采集器已就绪"
        );
        Ok(capturer)
    }

    /// 根据当前选中显示器尺寸重建 XShm 共享内存段；失败时自动退回 `GetImage` 兼容路径。
    fn rebuild_shm_segment(&mut self) {
        if let Some(old) = self.shm_seg.take() {
            old.detach_from(&self.conn);
        }
        if !self.shm_supported {
            return;
        }
        let disp = &self.displays[self.selected_idx];
        let Some(byte_len) = (disp.width as usize)
            .checked_mul(disp.height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            return;
        };
        match X11ShmSegment::create(&self.conn, byte_len) {
            Ok(seg) => {
                debug!(
                    width = disp.width,
                    height = disp.height,
                    byte_len,
                    "已建立 XShm 零拷贝采屏共享内存段"
                );
                self.shm_seg = Some(seg);
            }
            Err(err) => {
                warn!("XShm 共享内存初始化失败，自动降级至 XProto GetImage：{err}");
                self.shm_supported = false;
            }
        }
    }

    /// 返回当前真实光标形态；X11 视频不内嵌光标，只支持独立元数据或完全排除。
    pub const fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_capture_mode
    }

    /// 热切换 XFixes 光标元数据；`Embedded` 请求降级为 `Separate`，排除时清空所有旧状态。
    pub fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let actual = if mode == CursorCaptureMode::Excluded {
            CursorCaptureMode::Excluded
        } else {
            CursorCaptureMode::Separate
        };
        if self.cursor_capture_mode != actual {
            self.cursor_tracker.reset();
            self.last_cursor_serial = None;
            self.pending_cursor = None;
        }
        self.cursor_capture_mode = actual;
        Ok(actual)
    }

    /// 采集 XFixes 原生 32 位 ARGB 光标并经由 `CursorStateTracker` 执行位置/形状指纹增量去重。
    fn capture_cursor_delta(&mut self, disp: &DisplayInfo) -> Option<CursorInfo> {
        if !self.xfixes_supported || self.cursor_capture_mode == CursorCaptureMode::Excluded {
            return None;
        }
        let reply = self.conn.xfixes_get_cursor_image().ok()?.reply().ok()?;

        let rel_x = i32::from(reply.x) - disp.x;
        let rel_y = i32::from(reply.y) - disp.y;
        let has_pixels = usize::from(reply.width)
            .checked_mul(usize::from(reply.height))
            .is_some_and(|count| count > 0 && reply.cursor_image.len() >= count);
        let visible = has_pixels
            && rel_x >= 0
            && rel_y >= 0
            && rel_x < disp.width as i32
            && rel_y < disp.height as i32;

        let shape_update = if self.last_cursor_serial != Some(reply.cursor_serial) {
            self.last_cursor_serial = Some(reply.cursor_serial);
            convert_xfixes_argb_to_shape(&reply, visible)
        } else {
            None
        };

        let raw = CursorInfo {
            x: rel_x.clamp(0, disp.width.saturating_sub(1) as i32),
            y: rel_y.clamp(0, disp.height.saturating_sub(1) as i32),
            visible,
            shape_update,
        };
        self.cursor_tracker.filter_delta(raw)
    }

    /// 执行一次 XShm 或 GetImage 抓取，返回原始 32bpp 像素切片长度并写入池化缓冲。
    fn grab_bgra_into(&mut self, disp: &DisplayInfo) -> Result<Vec<u8>, AppError> {
        let x = i16::try_from(disp.x).unwrap_or(0);
        let y = i16::try_from(disp.y).unwrap_or(0);
        let w = u16::try_from(disp.width)
            .map_err(|_| AppError::Media(format!("显示器宽度 {} 超出 X11 u16 上限", disp.width)))?;
        let h = u16::try_from(disp.height).map_err(|_| {
            AppError::Media(format!("显示器高度 {} 超出 X11 u16 上限", disp.height))
        })?;
        let expected_len = (disp.width as usize)
            .checked_mul(disp.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| AppError::Media("X11 帧尺寸乘法溢出".to_owned()))?;

        let mut pooled = self.pool.acquire_sized(expected_len);
        let dst = pooled.as_vec_mut();

        if let Some(seg) = &self.shm_seg {
            let reply = self
                .conn
                .shm_get_image(
                    self.root,
                    x,
                    y,
                    w,
                    h,
                    !0u32,
                    u8::from(ImageFormat::Z_PIXMAP),
                    seg.seg_id,
                    0,
                )
                .map_err(|err| AppError::Media(format!("发送 XShmGetImage 请求失败：{err}")))?
                .reply()
                .map_err(|err| AppError::Media(format!("接收 XShmGetImage 响应失败：{err}")))?;

            let src = seg.as_slice();
            if src.len() < expected_len {
                return Err(AppError::Media(format!(
                    "XShm 缓冲区长度不足：期望 {expected_len}，实际 {}",
                    src.len()
                )));
            }
            copy_x11_zpixmap_to_bgra(src, dst, reply.depth);
        } else {
            let reply = self
                .conn
                .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, w, h, !0u32)
                .map_err(|err| AppError::Media(format!("发送 XProto GetImage 失败：{err}")))?
                .reply()
                .map_err(|err| AppError::Media(format!("接收 XProto GetImage 响应失败：{err}")))?;

            if reply.data.len() < expected_len {
                return Err(AppError::Media(format!(
                    "X11 GetImage 返回数据不足：期望 {expected_len}，实际 {}",
                    reply.data.len()
                )));
            }
            copy_x11_zpixmap_to_bgra(&reply.data, dst, reply.depth);
        }

        Ok(pooled.into_vec())
    }
}

impl ScreenCapturer for X11ScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        enumerate_displays_on_connection(&self.conn, self.screen_num)
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let fresh = enumerate_displays_on_connection(&self.conn, self.screen_num)?;
        self.displays = fresh;
        self.selected_idx = select_display_index(&self.displays, Some(display_id));
        self.last_frame_bytes.clear();
        self.cursor_tracker.reset();
        self.last_cursor_serial = None;
        self.pending_cursor = None;
        self.rebuild_shm_segment();
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let disp = self.displays[self.selected_idx].clone();
        let data = match self.grab_bgra_into(&disp) {
            Ok(buf) => buf,
            Err(err) => {
                // 分辨率切换或 RandR 重排时 XShmGetImage 可能返回 BadMatch，返回 AccessLost 触发重建。
                warn!("X11 抓帧失败，通知管线触发采集重建：{err}");
                return Ok(CaptureOutcome::AccessLost);
            }
        };
        let cursor = self.capture_cursor_delta(&disp);

        let pixels_unchanged = self.last_frame_bytes == data;
        if pixels_unchanged {
            // 纯光标运动只进入待取槽，绝不把未变化桌面包装成新视频帧触发全帧编码。
            if let Some(latest) = cursor {
                self.pending_cursor = Some(merge_cursor_info_updates(
                    self.pending_cursor.take(),
                    latest,
                ));
            }
            self.pool.recycle(data);
            let sleep_ms = u64::from(timeout_ms).min(16);
            if sleep_ms > 0 {
                std::thread::sleep(Duration::from_millis(sleep_ms));
            }
            return Ok(CaptureOutcome::Unchanged);
        }

        self.last_frame_bytes.clear();
        self.last_frame_bytes.extend_from_slice(&data);
        let cursor = match (self.pending_cursor.take(), cursor) {
            (previous, Some(latest)) => Some(merge_cursor_info_updates(previous, latest)),
            (Some(previous), None) => Some(previous),
            (None, None) => None,
        };

        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: disp.id,
            width: disp.width,
            height: disp.height,
            stride: disp.width * 4,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_micros(),
            dirty_rects: Vec::new(),
            data,
            cursor,
        }))
    }

    /// 取出静帧期间累积的光标更新，不触发任何视频帧编码。
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.take_pending_cursor_update()
    }

    /// 返回 X11 采集后端诊断短标签。
    fn backend_label(&self) -> Option<&'static str> {
        Some("X11")
    }

    /// 返回 XFixes 元数据的真实采集形态。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        X11ScreenCapturer::cursor_capture_mode(self)
    }

    /// 热切换 XFixes 元数据并返回真实降级结果。
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        X11ScreenCapturer::set_cursor_capture_mode(self, mode)
    }
}

/// 固有待取槽实现，供 trait 转发时避免方法递归。
impl X11ScreenCapturer {
    /// 取出静帧期间累积的最新光标状态；Excluded 模式不保留或返回任何元数据。
    fn take_pending_cursor_update(&mut self) -> Option<CursorInfo> {
        if self.cursor_capture_mode == CursorCaptureMode::Excluded {
            self.pending_cursor = None;
            None
        } else {
            self.pending_cursor.take()
        }
    }
}

impl Drop for X11ScreenCapturer {
    fn drop(&mut self) {
        if let Some(seg) = self.shm_seg.take() {
            seg.detach_from(&self.conn);
        }
    }
}
