//! `WinVideoSurfacePresenter` 的物理视口对齐、DXGI 色彩空间/格式决策、D3D11 视频设备创建与单元测试。
//!
//! 设计原因：拆离自 `win_video_surface/mod.rs` 以保持单文件不超过 500 行并隔离纯策略逻辑。
//!
//! @author kongweiguang

#![cfg(target_os = "windows")]

use std::ffi::c_void;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    Win32::{
        Foundation::{HWND, LUID, RECT},
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_11_1,
            },
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_SDK_VERSION, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
                D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11CreateDevice, ID3D11Device,
                ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext,
                ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
                ID3D11VideoProcessorEnumerator,
            },
            Dxgi::{
                Common::{
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_TYPE,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020, DXGI_FORMAT,
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_RATIONAL,
                },
                CreateDXGIFactory1, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
                IDXGIAdapter1, IDXGIFactory4,
            },
        },
    },
    core::{HRESULT, Interface},
};

const CS_RGB_FULL_709: u32 = (1 << 2) | (2 << 4);
const CS_YUV_LIMITED_709: u32 = (1 << 2) | (1 << 4);

/// `ID3D11VideoProcessor` 重建规格参数包（聚合输入输出分辨率与 HDR10 标志）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct VideoProcessorSpec {
    pub(super) src_width: u32,
    pub(super) src_height: u32,
    pub(super) dst_width: u32,
    pub(super) dst_height: u32,
    pub(super) is_hdr10: bool,
}

/// 缓存的 `ID3D11VideoProcessor` 实例与输入/输出几何及 HDR10 规格键。
pub(super) struct VideoProcessorState {
    pub(super) spec: VideoProcessorSpec,
    pub(super) enumerator: ID3D11VideoProcessorEnumerator,
    pub(super) processor: ID3D11VideoProcessor,
}

/// 按源/目标物理像素尺寸与色彩空间构造 `ID3D11VideoProcessorState`。
pub(super) fn build_video_processor_state(
    video_device: &ID3D11VideoDevice,
    video_context: &ID3D11VideoContext,
    vc1: Option<&ID3D11VideoContext1>,
    spec: VideoProcessorSpec,
) -> Result<VideoProcessorState, String> {
    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        InputWidth: spec.src_width,
        InputHeight: spec.src_height,
        OutputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        OutputWidth: spec.dst_width,
        OutputHeight: spec.dst_height,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    };
    let (enumerator, processor) = unsafe {
        let enumerator = video_device
            .CreateVideoProcessorEnumerator(&content_desc)
            .map_err(|e| format!("CreateVideoProcessorEnumerator(present) 失败：{e}"))?;
        let processor = video_device
            .CreateVideoProcessor(&enumerator, 0)
            .map_err(|e| format!("CreateVideoProcessor(present) 失败：{e}"))?;
        if let Some(ctx1) = vc1 {
            let (in_cs, out_cs) = select_vp_dxgi_colorspaces(spec.is_hdr10);
            ctx1.VideoProcessorSetStreamColorSpace1(&processor, 0, in_cs);
            ctx1.VideoProcessorSetOutputColorSpace1(&processor, out_cs);
        } else {
            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: CS_YUV_LIMITED_709,
            };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: CS_RGB_FULL_709,
            };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
        }
        video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: spec.src_width as i32,
            bottom: spec.src_height as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: spec.dst_width as i32,
            bottom: spec.dst_height as i32,
        };
        video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
        video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
        video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        (enumerator, processor)
    };
    Ok(VideoProcessorState {
        spec,
        enumerator,
        processor,
    })
}

/// 根据 HDR10 标志返回 `ID3D11VideoContext1` 精确 `(输入, 输出)` DXGI 色彩空间组合。
pub const fn select_vp_dxgi_colorspaces(
    is_hdr10: bool,
) -> (DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_TYPE) {
    if is_hdr10 {
        (
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
            DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        )
    } else {
        (
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        )
    }
}

/// 校验源纹理与目标呈现器是否同属一个 `ID3D11Device`。
pub fn texture_matches_device(src_texture: &ID3D11Texture2D, target: &ID3D11Device) -> bool {
    // SAFETY: `GetDevice` 为只读 COM 查询，对比原始 `IUnknown` 指针判断同设备归属。
    unsafe {
        src_texture
            .GetDevice()
            .is_ok_and(|owner| owner.as_raw() == target.as_raw())
    }
}

/// 判断切换 HDR10 状态或视口尺寸时是否必须重建交换链缓冲与色彩空间。
pub const fn requires_swapchain_reconfig(
    current_hdr10: bool,
    next_hdr10: bool,
    current_vp: PhysicalVideoViewport,
    next_vp: PhysicalVideoViewport,
) -> bool {
    current_hdr10 != next_hdr10
        || current_vp.width != next_vp.width
        || current_vp.height != next_vp.height
}

/// 物理像素整数对齐后的视频呈现视口矩形。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PhysicalVideoViewport {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl PhysicalVideoViewport {
    /// 将 GPUI 逻辑像素边界按窗口 DPI `scale_factor` 四舍五入到真实物理像素整数格点。
    pub fn from_logical(x: f32, y: f32, width: f32, height: f32, scale_factor: f32) -> Self {
        let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
            f64::from(scale_factor)
        } else {
            1.0
        };
        let to_i32 = |v: f32| {
            if v.is_finite() {
                (f64::from(v) * sf).round() as i32
            } else {
                0
            }
        };
        let to_u32 = |v: f32| {
            if v.is_finite() && v > 0.0 {
                (f64::from(v) * sf).round().clamp(1.0, 16384.0) as u32
            } else {
                0
            }
        };
        Self {
            x: to_i32(x),
            y: to_i32(y),
            width: to_u32(width),
            height: to_u32(height),
        }
    }

    /// 判断视口是否具备可呈现的正像素面积。
    pub const fn is_non_empty(self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// 根据源帧色彩特性选择输出翻转交换链格式与 DXGI 色彩空间（HDR10 保留 10-bit P2020）。
pub const fn select_swapchain_format_and_colorspace(
    is_hdr10: bool,
) -> (DXGI_FORMAT, DXGI_COLOR_SPACE_TYPE) {
    if is_hdr10 {
        (
            DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        )
    } else {
        (
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        )
    }
}

/// 判断 HRESULT 是否属于需要原地重建交换链与设备的 DXGI 设备丢失。
pub fn is_device_lost_hr(hr: HRESULT) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET
}

/// 从任意实现 `HasWindowHandle` 的 GPUI `Window` 中安全提取 Win32 `HWND`。
pub fn extract_hwnd(window: &impl HasWindowHandle) -> Result<HWND, String> {
    let handle = window
        .window_handle()
        .map_err(|err| format!("获取窗口原始句柄失败：{err}"))?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Ok(HWND(win32.hwnd.get() as *mut c_void)),
        other => Err(format!("当前平台窗口句柄非 Win32 HWND：{other:?}")),
    }
}

/// 创建带多线程保护与视频扩展接口的硬件 D3D11 设备；
/// 指定 `preferred_luid` 时优先经 `IDXGIFactory4::EnumAdapterByLuid` 精确匹配解码适配器（P1-A）。
pub(super) fn create_d3d11_video_device_for_luid(
    preferred_luid: Option<(u32, i32)>,
) -> Result<
    (
        ID3D11Device,
        ID3D11DeviceContext,
        ID3D11VideoDevice,
        ID3D11VideoContext,
    ),
    String,
> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let preferred_adapter: Option<IDXGIAdapter1> = preferred_luid.and_then(|(low, high)| {
        // SAFETY: 按 DXGI LUID 查询匹配物理显卡适配器，失败时平滑回退默认硬件适配器。
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory1().ok()?;
            factory
                .EnumAdapterByLuid(LUID {
                    LowPart: low,
                    HighPart: high,
                })
                .ok()
        }
    });
    let try_create = |adapter: Option<&IDXGIAdapter1>| -> windows::core::Result<(
        Option<ID3D11Device>,
        Option<ID3D11DeviceContext>,
    )> {
        let (mut dev, mut ctx) = (None, None);
        // SAFETY: 按适配器或默认硬件创建支持 BGRA 与视频加速的 D3D11 设备。
        unsafe {
            let (driver_type, base_adapter) = match adapter {
                Some(a) => (D3D_DRIVER_TYPE_UNKNOWN, a.cast().ok()),
                None => (D3D_DRIVER_TYPE_HARDWARE, None),
            };
            D3D11CreateDevice(
                base_adapter.as_ref(),
                driver_type,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
        }
        Ok((dev, ctx))
    };
    let (device, context) = match try_create(preferred_adapter.as_ref()) {
        Ok(pair) => pair,
        Err(_) if preferred_adapter.is_some() => {
            try_create(None).map_err(|e| format!("D3D11CreateDevice(present) 失败：{e}"))?
        }
        Err(e) => return Err(format!("D3D11CreateDevice(present) 失败：{e}")),
    };
    let device = device.ok_or_else(|| "D3D11CreateDevice 返回空设备".to_owned())?;
    let context = context.ok_or_else(|| "D3D11CreateDevice 返回空上下文".to_owned())?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    let video_device: ID3D11VideoDevice = device
        .cast()
        .map_err(|e| format!("查询 ID3D11VideoDevice 失败：{e}"))?;
    let video_context: ID3D11VideoContext = context
        .cast()
        .map_err(|e| format!("查询 ID3D11VideoContext 失败：{e}"))?;
    Ok((device, context, video_device, video_context))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_viewport_snaps_hidpi_coordinates() {
        let vp = PhysicalVideoViewport::from_logical(10.4, 20.6, 1280.0, 720.0, 1.5);
        assert_eq!(
            vp,
            PhysicalVideoViewport {
                x: 16,
                y: 31,
                width: 1920,
                height: 1080
            }
        );
        assert!(vp.is_non_empty());
    }

    #[test]
    fn swapchain_format_preserves_hdr10_colorspace() {
        assert_eq!(
            select_swapchain_format_and_colorspace(true),
            (
                DXGI_FORMAT_R10G10B10A2_UNORM,
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
            )
        );
        assert_eq!(
            select_swapchain_format_and_colorspace(false),
            (
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            )
        );
    }

    #[test]
    fn rejects_zero_or_nan_viewport_safely() {
        assert!(
            !PhysicalVideoViewport::from_logical(f32::NAN, -0.0, 0.0, f32::INFINITY, 0.0)
                .is_non_empty()
        );
    }

    #[test]
    fn vp_colorspaces_and_hdr_reconfig_match_contract() {
        assert_eq!(
            select_vp_dxgi_colorspaces(true),
            (
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
            )
        );
        assert_eq!(
            select_vp_dxgi_colorspaces(false),
            (
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            )
        );
        let vp = PhysicalVideoViewport {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert!(!requires_swapchain_reconfig(false, false, vp, vp));
        assert!(requires_swapchain_reconfig(false, true, vp, vp));
    }
}
