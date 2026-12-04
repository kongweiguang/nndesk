//! Windows DXGI 纯显存（VRAM）零拷贝采集载体、同适配器 LUID 校验、D3D11 设备构造、
//! GPU 默认纹理缓存及脏区/硬件光标元数据提取（含 `GetCursorInfo` 二次校验）辅助模块。
//!
//! @author kongweiguang

use std::mem::size_of;

use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, DirtyRect, DisplayInfo, PixelFormat},
};
use nndesk_protocol::CursorShapeUpdate;
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice,
                ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN},
                DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIAdapter1, IDXGIDevice,
                IDXGIOutputDuplication,
            },
        },
    },
    core::Interface,
};

use crate::{
    capture::{
        cursor::{
            CursorVisibilityCheckInput, convert_color_pointer_to_rgba,
            convert_masked_color_pointer_to_rgba, convert_monochrome_pointer_to_rgba,
            resolve_cursor_visibility_with_os_check,
        },
        win_dxgi_enum::query_os_cursor_snapshot,
    },
    frame_pool::{FrameSurface, GpuSurfaceBackend},
};

/// 纯显存（VRAM）零拷贝采集帧：直接持有 `ID3D11Texture2D` GPU 纹理，彻底免除 CPU staging 读回。
#[derive(Clone, Debug)]
pub struct GpuCapturedFrame {
    pub display_id: u16,
    pub width: u32,
    pub height: u32,
    pub texture: ID3D11Texture2D,
    pub capture_timestamp_us: u64,
    pub dirty_rects: Vec<DirtyRect>,
    pub cursor: Option<CursorInfo>,
}

// SAFETY: `ID3D11Texture2D` 所属设备已开启 `SetMultithreadProtected(true)`，可在采集与编码线程间安全移交。
unsafe impl Send for GpuCapturedFrame {}

impl GpuCapturedFrame {
    /// 生成跨平台 `FrameSurface::GpuHandle` 轻量化描述符，供管线监控与跨层抽象统一识别 GPU 零拷贝帧。
    pub fn as_frame_surface_descriptor(&self) -> FrameSurface {
        FrameSurface::GpuHandle {
            backend: GpuSurfaceBackend::D3D11Texture2D,
            width: self.width,
            height: self.height,
            pixel_format: PixelFormat::Bgra8,
            shared_handle: self.texture.as_raw() as usize as u64,
        }
    }
}

/// DXGI 显存零拷贝抓取结果：静态无变化返回 `Unchanged` 节能，桌面切换/UAC 返回 `AccessLost`。
#[derive(Clone, Debug)]
pub enum GpuCaptureOutcome {
    Frame(GpuCapturedFrame),
    Unchanged,
    AccessLost,
}

/// 缓存纯显存 `D3D11_USAGE_DEFAULT` 拷贝纹理，避免 DWM 帧归还后被下一帧覆写且零重复分配。
pub(crate) struct GpuCopyTextureCache {
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl GpuCopyTextureCache {
    /// 创建空的显存纹理缓存。
    pub(crate) fn new() -> Self {
        Self {
            texture: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }

    /// 释放缓存纹理（用于切屏或 `ACCESS_LOST` 重建设备）。
    pub(crate) fn reset(&mut self) {
        self.texture = None;
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT_UNKNOWN;
    }

    /// 确保存在与源桌面纹理尺寸/格式完全匹配的默认显存纹理（供 `ID3D11VideoProcessor` 直接作为输入）。
    pub(crate) fn ensure(
        &mut self,
        device: &ID3D11Device,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        if let Some(existing) = &self.texture
            && self.width == src_desc.Width
            && self.height == src_desc.Height
            && self.format == src_desc.Format
        {
            return Ok(existing.clone());
        }
        let mut dst_desc = *src_desc;
        dst_desc.Usage = D3D11_USAGE_DEFAULT;
        dst_desc.BindFlags = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
        dst_desc.CPUAccessFlags = 0;
        dst_desc.MiscFlags = 0;
        dst_desc.MipLevels = 1;
        dst_desc.ArraySize = 1;

        let mut created = None;
        // SAFETY: `device` 有效，`dst_desc` 为合法默认显存纹理描述。
        unsafe {
            device
                .CreateTexture2D(&dst_desc, None, Some(&mut created))
                .map_err(|err| AppError::Media(format!("创建 DXGI 显存零拷贝纹理失败：{err}")))?;
        }
        let tex = created
            .ok_or_else(|| AppError::Media("CreateTexture2D 返回空显存零拷贝纹理".to_owned()))?;
        self.texture = Some(tex.clone());
        self.width = src_desc.Width;
        self.height = src_desc.Height;
        self.format = src_desc.Format;
        Ok(tex)
    }
}

/// 核验外部传入的共享 `ID3D11Device`（如硬件编码器设备）是否与目标显示器所在的 `IDXGIAdapter1`
/// 具有相同 `AdapterLuid`，确保 `DuplicateOutput` 仅在同物理 GPU 上共享设备。
pub(crate) fn device_matches_adapter(
    device: &ID3D11Device,
    target_adapter: &IDXGIAdapter1,
) -> bool {
    // SAFETY: 仅查询 DXGI 设备与适配器的只读描述符并比对 `AdapterLuid`。
    unsafe {
        let Ok(target_desc) = target_adapter.GetDesc1() else {
            return false;
        };
        let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() else {
            return false;
        };
        let Ok(dev_adapter) = dxgi_dev.GetAdapter() else {
            return false;
        };
        let Ok(dev_desc) = dev_adapter.GetDesc() else {
            return false;
        };
        dev_desc.AdapterLuid.LowPart == target_desc.AdapterLuid.LowPart
            && dev_desc.AdapterLuid.HighPart == target_desc.AdapterLuid.HighPart
    }
}

/// 在指定 DXGI 适配器上创建启用视频支持与多线程保护的独立 D3D11 设备。
pub(crate) unsafe fn create_adapter_d3d11_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext), AppError> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    // SAFETY: 按调用方传入的有效 `IDXGIAdapter1` 创建支持 BGRA 与视频处理的 D3D11 设备。
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|err| AppError::Media(format!("D3D11CreateDevice 失败：{err}")))?;
    }
    let device =
        device.ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回设备句柄".to_owned()))?;
    let context =
        context.ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回上下文句柄".to_owned()))?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        // SAFETY: 开启设备多线程保护以支持跨线程移交采集器。
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    Ok((device, context))
}

/// DXGI 脏区与硬件光标增量提取器，复用内部暂存缓冲消除每帧堆分配。
pub(crate) struct DxgiMetadataExtractor {
    dirty_rect_buf: Vec<RECT>,
    pointer_shape_buf: Vec<u8>,
    last_cursor_visible: bool,
    last_cursor_pos: (i32, i32),
    last_shape_id: Option<u64>,
    pending_cursor: Option<CursorInfo>,
}

impl DxgiMetadataExtractor {
    /// 创建带预分配缓冲区的 DXGI 帧元数据提取器。
    pub(crate) fn new() -> Self {
        Self {
            dirty_rect_buf: Vec::with_capacity(64),
            pointer_shape_buf: Vec::with_capacity(32 * 32 * 4),
            last_cursor_visible: true,
            last_cursor_pos: (0, 0),
            last_shape_id: None,
            pending_cursor: None,
        }
    }

    /// 切屏或重建桌面复制会话时重置已缓存形状指纹，确保新显示器首次光标变化完整推送。
    pub(crate) fn reset_for_display_change(&mut self) {
        self.last_shape_id = None;
        self.pending_cursor = None;
    }

    /// 取出当前累积待发送的光标增量状态。
    pub(crate) fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.pending_cursor.take()
    }

    /// 当 `AcquireNextFrame` 返回 `WAIT_TIMEOUT` 时使用 Win32 `GetCursorInfo` 轻量轮询光标增量，
    /// 保证模态窗口拖拽或硬件光标未唤醒复制接口时鼠标依然跟手可见。
    pub(crate) fn poll_os_cursor_on_timeout(&mut self, display_info: &DisplayInfo) {
        let os_cursor = query_os_cursor_snapshot().map(|s| (s.showing, s.screen_x, s.screen_y));
        if let Some((visible, rel_pos)) =
            resolve_cursor_visibility_with_os_check(CursorVisibilityCheckInput {
                mouse_updated: false,
                dxgi_visible: self.last_cursor_visible,
                dxgi_pos: self.last_cursor_pos,
                os_cursor,
                display_origin: (display_info.x, display_info.y),
                display_size: (display_info.width, display_info.height),
                prev_visible: self.last_cursor_visible,
                prev_pos: self.last_cursor_pos,
            })
        {
            self.last_cursor_visible = visible;
            self.last_cursor_pos = rel_pos;
            let latest = CursorInfo {
                x: rel_pos.0,
                y: rel_pos.1,
                visible,
                shape_update: None,
            };
            let previous = self.pending_cursor.take();
            self.pending_cursor = Some(merge_cursor_updates(previous, latest));
        }
    }

    /// 提取当前帧硬件光标位置、可见性（结合 `GetCursorInfo(CURSOR_SHOWING)` 二次交叉校验）及形状增量。
    pub(crate) fn update_cursor(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        display_info: &DisplayInfo,
    ) {
        let mouse_updated = info.LastMouseUpdateTime != 0;
        let shape_updated = info.PointerShapeBufferSize != 0;
        let os_cursor = query_os_cursor_snapshot().map(|s| (s.showing, s.screen_x, s.screen_y));

        let pos_delta = resolve_cursor_visibility_with_os_check(CursorVisibilityCheckInput {
            mouse_updated,
            dxgi_visible: info.PointerPosition.Visible.as_bool(),
            dxgi_pos: (
                info.PointerPosition.Position.x,
                info.PointerPosition.Position.y,
            ),
            os_cursor,
            display_origin: (display_info.x, display_info.y),
            display_size: (display_info.width, display_info.height),
            prev_visible: self.last_cursor_visible,
            prev_pos: self.last_cursor_pos,
        });

        if pos_delta.is_none() && !shape_updated {
            return;
        }
        if let Some((visible, rel_pos)) = pos_delta {
            self.last_cursor_visible = visible;
            self.last_cursor_pos = rel_pos;
        }

        let mut shape_update: Option<CursorShapeUpdate> = None;
        if shape_updated {
            shape_update = self.extract_pointer_shape(duplication, info);
        }

        let latest = CursorInfo {
            x: self.last_cursor_pos.0,
            y: self.last_cursor_pos.1,
            visible: self.last_cursor_visible,
            shape_update,
        };
        let previous = self.pending_cursor.take();
        self.pending_cursor = Some(merge_cursor_updates(previous, latest));
    }

    /// 从当前 DXGI 帧提取光标位图并转换为 RGBA32（对单色/反色 XOR 光标自动补全深色实心核与 1px 白边 Halo）。
    fn extract_pointer_shape(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Option<CursorShapeUpdate> {
        let size = info.PointerShapeBufferSize as usize;
        if self.pointer_shape_buf.len() < size {
            self.pointer_shape_buf.resize(size, 0);
        }
        let mut req_size = 0u32;
        let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: 仅在持有当前帧期间调用 `GetFramePointerShape`，缓冲区长度 >= 所需字节数。
        let got_shape = unsafe {
            duplication.GetFramePointerShape(
                info.PointerShapeBufferSize,
                self.pointer_shape_buf.as_mut_ptr().cast(),
                &mut req_size,
                &mut shape_info,
            )
        };
        if got_shape.is_err() {
            return None;
        }
        let raw = &self.pointer_shape_buf[..size.min(req_size as usize)];
        let hx = u16::try_from(shape_info.HotSpot.x.max(0)).unwrap_or(0);
        let hy = u16::try_from(shape_info.HotSpot.y.max(0)).unwrap_or(0);
        let converted = match shape_info.Type {
            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 => {
                convert_color_pointer_to_rgba(
                    raw,
                    shape_info.Width,
                    shape_info.Height,
                    shape_info.Pitch,
                    hx,
                    hy,
                    self.last_cursor_visible,
                )
            }
            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 => {
                convert_monochrome_pointer_to_rgba(
                    raw,
                    shape_info.Width,
                    shape_info.Height,
                    shape_info.Pitch,
                    hx,
                    hy,
                    self.last_cursor_visible,
                )
            }
            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 => {
                convert_masked_color_pointer_to_rgba(
                    raw,
                    shape_info.Width,
                    shape_info.Height,
                    shape_info.Pitch,
                    hx,
                    hy,
                    self.last_cursor_visible,
                )
            }
            _ => None,
        }?;
        if self.last_shape_id == Some(converted.shape_id) {
            return None;
        }
        self.last_shape_id = Some(converted.shape_id);
        Some(converted)
    }

    /// 提取当前帧的精确脏区矩形列表，供静态跳过与后续局部优化使用。
    pub(crate) fn extract_dirty_rects(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        width: u32,
        height: u32,
    ) -> Vec<DirtyRect> {
        let total_meta = info.TotalMetadataBufferSize as usize;
        if total_meta == 0 {
            return Vec::new();
        }
        let rect_size = size_of::<RECT>();
        let needed_rects = total_meta.div_ceil(rect_size).max(1);
        if self.dirty_rect_buf.len() < needed_rects {
            self.dirty_rect_buf.resize(needed_rects, RECT::default());
        }
        let mut required_bytes = 0u32;
        let buf_bytes = (self.dirty_rect_buf.len() * rect_size) as u32;
        // SAFETY: 仅在 `AcquireNextFrame` 持有帧期间查询脏区，缓冲区尺寸准确传入。
        let res = unsafe {
            duplication.GetFrameDirtyRects(
                buf_bytes,
                self.dirty_rect_buf.as_mut_ptr(),
                &mut required_bytes,
            )
        };
        if res.is_err() || required_bytes == 0 {
            return Vec::new();
        }
        let count = (required_bytes as usize) / rect_size;
        let mut dirty = Vec::with_capacity(count);
        for rect in &self.dirty_rect_buf[..count.min(self.dirty_rect_buf.len())] {
            let x0 = rect.left.max(0) as u32;
            let y0 = rect.top.max(0) as u32;
            let x1 = (rect.right.max(0) as u32).min(width);
            let y1 = (rect.bottom.max(0) as u32).min(height);
            if x1 > x0 && y1 > y0 {
                dirty.push(DirtyRect {
                    x: x0,
                    y: y0,
                    width: x1 - x0,
                    height: y1 - y0,
                });
            }
        }
        dirty
    }
}

/// 合并两次光标增量：保留尚未发送的旧 `shape_update`（除非新更新提供了更新的形状）。
fn merge_cursor_updates(previous: Option<CursorInfo>, mut latest: CursorInfo) -> CursorInfo {
    if latest.shape_update.is_none()
        && let Some(prev) = previous
    {
        latest.shape_update = prev.shape_update;
    }
    latest
}
