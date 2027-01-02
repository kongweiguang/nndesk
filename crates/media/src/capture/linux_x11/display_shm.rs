//! Linux X11 XRandR 显示器枚举、XShm 共享内存 RAII 段与 XFixes 光标像素转换辅助子模块。
//!
//! 拆离自 `linux_x11.rs` 以保持采集状态机精简清晰，所有公开函数由父模块原样重导出。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ptr,
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_application::{AppError, ports::media::DisplayInfo};
use nndesk_protocol::CursorShapeUpdate;
use x11rb::{
    connection::Connection,
    protocol::{
        randr::{self, ConnectionExt as RandrConnectionExt},
        shm::{self, ConnectionExt as ShmConnectionExt},
        xfixes,
    },
    rust_connection::RustConnection,
};

use crate::capture::cursor::compute_cursor_shape_id;

/// 枚举当前 X11 会话的所有已连接物理/虚拟显示器（基于 XRandR 1.3+，无输出时回退根窗口尺寸）。
pub fn enumerate_x11_displays() -> Result<Vec<DisplayInfo>, AppError> {
    let (conn, screen_num) = RustConnection::connect(None)
        .map_err(|err| AppError::Media(format!("连接 X11 显示服务器失败：{err}")))?;
    enumerate_displays_on_connection(&conn, screen_num)
}

/// 在已建立的 `x11rb` 连接上枚举全部活跃 XRandR 显示器拓扑。
pub(super) fn enumerate_displays_on_connection(
    conn: &RustConnection,
    screen_num: usize,
) -> Result<Vec<DisplayInfo>, AppError> {
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| AppError::Media(format!("X11 屏幕索引 {screen_num} 不存在")))?;
    let root = screen.root;

    let mut displays = Vec::new();
    let primary_output = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.output)
        .unwrap_or(0);

    let resources_opt = conn
        .randr_get_screen_resources_current(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|r| (r.config_timestamp, r.outputs, r.modes))
        .or_else(|| {
            conn.randr_get_screen_resources(root)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|r| (r.config_timestamp, r.outputs, r.modes))
        });

    if let Some((config_timestamp, outputs, modes)) = resources_opt {
        for (idx, &output) in outputs.iter().enumerate() {
            let Ok(out_cookie) = conn.randr_get_output_info(output, config_timestamp) else {
                continue;
            };
            let Ok(out_info) = out_cookie.reply() else {
                continue;
            };
            if out_info.connection != randr::Connection::CONNECTED || out_info.crtc == 0 {
                continue;
            }
            let Ok(crtc_cookie) = conn.randr_get_crtc_info(out_info.crtc, config_timestamp) else {
                continue;
            };
            let Ok(crtc_info) = crtc_cookie.reply() else {
                continue;
            };
            if crtc_info.width == 0 || crtc_info.height == 0 {
                continue;
            }

            let refresh_hz = modes
                .iter()
                .find(|m| m.id == crtc_info.mode)
                .map_or(60, compute_mode_refresh_hz);
            let name = String::from_utf8_lossy(&out_info.name).trim().to_owned();
            let display_name = if name.is_empty() {
                format!("X11-Display-{}", idx + 1)
            } else {
                name
            };

            let model_name = crate::capture::normalize_monitor_model_name(&display_name);
            displays.push(DisplayInfo {
                id: u16::try_from(displays.len()).unwrap_or(u16::MAX),
                name: display_name,
                model_name,
                width: u32::from(crtc_info.width),
                height: u32::from(crtc_info.height),
                refresh_hz,
                x: i32::from(crtc_info.x),
                y: i32::from(crtc_info.y),
                is_primary: output == primary_output,
                is_virtual: false,
                scale_percent: 100,
                dpi_scale_percent: 100,
            });
        }
    }

    if displays.is_empty() {
        displays.push(DisplayInfo {
            id: 0,
            name: format!("X11-Screen-{screen_num}"),
            model_name: None,
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        });
    } else if !displays.iter().any(|d| d.is_primary) {
        displays[0].is_primary = true;
    }

    Ok(displays)
}

/// 根据 XRandR `ModeInfo` 像素时钟与总扫描周期计算显示器刷新率（Hz）。
fn compute_mode_refresh_hz(mode: &randr::ModeInfo) -> u16 {
    let denom = u64::from(mode.htotal).saturating_mul(u64::from(mode.vtotal));
    if denom == 0 || mode.dot_clock == 0 {
        return 60;
    }
    let hz = ((u64::from(mode.dot_clock) + (denom / 2)) / denom).clamp(24, 360);
    hz as u16
}

/// XShm 共享内存段 RAII 句柄：创建并附着到 X 服务器后立即 `IPC_RMID`，析构时安全解除附着与映射。
pub(super) struct X11ShmSegment {
    pub(super) seg_id: shm::Seg,
    mapped_ptr: *mut u8,
    byte_len: usize,
}

// SAFETY: `X11ShmSegment` 独占该共享内存映射指针并仅由拥有它的 `X11ScreenCapturer` 访问。
unsafe impl Send for X11ShmSegment {}

impl X11ShmSegment {
    /// 分配并附着足以容纳 `byte_len` 字节的 SysV 共享内存段，完成后立即执行 `IPC_RMID` 防止泄漏。
    pub(super) fn create(conn: &RustConnection, byte_len: usize) -> Result<Self, AppError> {
        if byte_len == 0 {
            return Err(AppError::Media("XShm 共享内存尺寸不能为 0".to_owned()));
        }

        // SAFETY: 标准 POSIX SysV 共享内存分配，使用私有键与 0o600 最小权限。
        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, byte_len, libc::IPC_CREAT | 0o600) };
        if shmid < 0 {
            return Err(AppError::Media(format!(
                "shmget({byte_len}) 失败：{}",
                std::io::Error::last_os_error()
            )));
        }

        // SAFETY: 映射刚创建的共享内存段到本进程只读/读写地址空间。
        let mapped = unsafe { libc::shmat(shmid, ptr::null(), 0) };
        if mapped == (-1isize) as *mut c_void {
            let os_err = std::io::Error::last_os_error();
            // SAFETY: 映射失败立即销毁段。
            unsafe {
                libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
            }
            return Err(AppError::Media(format!("shmat 失败：{os_err}")));
        }

        let seg_id = match conn.generate_id() {
            Ok(id) => id,
            Err(err) => {
                // SAFETY: 清理已映射段与段 ID。
                unsafe {
                    libc::shmdt(mapped);
                    libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                }
                return Err(AppError::Media(format!("分配 XShm Seg ID 失败：{err}")));
            }
        };

        let attach_res = conn
            .shm_attach(seg_id, shmid as u32, false)
            .map_err(x11rb::errors::ReplyError::from)
            .and_then(|cookie| cookie.check());

        // 无论 X 服务器附着成功与否，均立即标记 IPC_RMID：
        // 成功时双端均已附着，内核会在双端 detach 或任意一端崩溃时自动回收；
        // 失败时立即彻底释放内核 SHM 资源，零泄漏。
        // SAFETY: `shmid` 为本函数刚创建的有效 SysV SHM 标识。
        unsafe {
            libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
        }

        if let Err(err) = attach_res {
            // SAFETY: X 服务器附着失败，解除本进程映射。
            unsafe {
                libc::shmdt(mapped);
            }
            return Err(AppError::Media(format!("xcb_shm_attach 失败：{err}")));
        }

        Ok(Self {
            seg_id,
            mapped_ptr: mapped.cast::<u8>(),
            byte_len,
        })
    }

    /// 返回当前共享内存映射的只读字节切片。
    pub(super) fn as_slice(&self) -> &[u8] {
        // SAFETY: `mapped_ptr` 在 `Self` 存活期内有效且长度严格等于 `byte_len`。
        unsafe { std::slice::from_raw_parts(self.mapped_ptr, self.byte_len) }
    }

    /// 显式从 X 服务器解绑并解除本进程映射。
    pub(super) fn detach_from(mut self, conn: &RustConnection) {
        let _ = conn.shm_detach(self.seg_id);
        let _ = conn.flush();
        if !self.mapped_ptr.is_null() {
            // SAFETY: `mapped_ptr` 由 `shmat` 返回且仅解绑一次。
            unsafe {
                libc::shmdt(self.mapped_ptr.cast::<c_void>());
            }
            self.mapped_ptr = ptr::null_mut();
        }
    }
}

impl Drop for X11ShmSegment {
    fn drop(&mut self) {
        if !self.mapped_ptr.is_null() {
            // SAFETY: 防御性兜底解除本进程内存映射；连接关闭时 X 服务器端自动 detach。
            unsafe {
                libc::shmdt(self.mapped_ptr.cast::<c_void>());
            }
            self.mapped_ptr = ptr::null_mut();
        }
    }
}

/// 按请求 ID 解析目标显示器索引，缺省优先主屏，兜底第 0 块屏幕。
pub(super) fn select_display_index(displays: &[DisplayInfo], display_id: Option<u16>) -> usize {
    if let Some(target_id) = display_id
        && let Some(idx) = displays.iter().position(|d| d.id == target_id)
    {
        return idx;
    }
    displays.iter().position(|d| d.is_primary).unwrap_or(0)
}

/// 将 X11 24/32-bit `ZPixmap`（小端 `BGRx`/`BGRA`）拷贝到输出缓冲，并在 24-bit 深度时强制补齐 `Alpha = 0xFF`。
pub(super) fn copy_x11_zpixmap_to_bgra(src: &[u8], dst: &mut [u8], depth: u8) {
    let len = dst.len().min(src.len());
    dst[..len].copy_from_slice(&src[..len]);
    if depth <= 24 {
        for px in dst[..len].as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }
    }
}

/// 将 `x11rb` XFixes 原生 `u32` ARGB 光标像素转换为协议层 RGBA32，并传播调用方计算的真实可见性。
/// 隐藏或越界时保留形状身份与像素供恢复时复用，但 `visible` 绝不硬编码为 `true`。
pub fn convert_xfixes_argb_to_shape(
    reply: &xfixes::GetCursorImageReply,
    visible: bool,
) -> Option<CursorShapeUpdate> {
    let w = reply.width;
    let h = reply.height;
    let pixel_count = usize::from(w).checked_mul(usize::from(h))?;
    if pixel_count == 0 || reply.cursor_image.len() < pixel_count {
        return None;
    }
    let mut rgba = Vec::with_capacity(pixel_count * 4);
    for &argb in &reply.cursor_image[..pixel_count] {
        let a = ((argb >> 24) & 0xFF) as u8;
        let r = ((argb >> 16) & 0xFF) as u8;
        let g = ((argb >> 8) & 0xFF) as u8;
        let b = (argb & 0xFF) as u8;
        rgba.extend_from_slice(&[r, g, b, a]);
    }
    let shape_id = compute_cursor_shape_id(w, h, reply.xhot, reply.yhot, &rgba);
    Some(CursorShapeUpdate {
        shape_id,
        visible,
        width: w,
        height: h,
        hotspot_x: reply.xhot,
        hotspot_y: reply.yhot,
        rgba_pixels: rgba,
    })
}

/// 返回当前 UNIX 微秒时间戳。
pub(super) fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
