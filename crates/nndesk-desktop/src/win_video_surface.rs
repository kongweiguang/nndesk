//! Windows DirectComposition 独立硬件视频呈现层（方案 A：不修改锁定版 `gpui = "=0.3.0"`）：
//! 在宿主 `HWND` 上挂载 `IDCompositionVisual` + `CreateSwapChainForComposition`
//! （`DXGI_SWAP_EFFECT_FLIP_DISCARD` + `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`），
//! 经 `ID3D11VideoProcessorBlt` 在 GPU 显存内零 CPU 拷贝完成 NV12 / P010 / AYUV / BGRA 缩放与色彩空间转换。
//!
//! 约束与回退策略：
//! - 仅在硬解产出 D3D11 纹理且当前处于正常桌面窗口模式时激活；
//! - 软解 OpenH264、无头测试窗口、截屏及 `LOSSLESS_STILL` 自动切回 `VideoFrameStore` BGRA `RenderImage`；
//! - 遇到 `DXGI_ERROR_DEVICE_REMOVED / RESET` 时返回 `Ok(false)` 供调用方原地重建并回退。
//!
//! @author kongweiguang

#![cfg(target_os = "windows")]

use std::{ffi::c_void, mem::ManuallyDrop, ptr};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
                D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
                D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
                D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device,
                ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource, ID3D11Texture2D,
                ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
                ID3D11VideoProcessorEnumerator,
            },
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
                IDCompositionVisual,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_TYPE,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020, DXGI_FORMAT,
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_RATIONAL,
                    DXGI_SAMPLE_DESC,
                },
                DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT,
                DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
                DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
                IDXGISwapChain3,
            },
        },
    },
    core::{HRESULT, IUnknown, Interface},
};

const CS_RGB_FULL_709: u32 = (1 << 2) | (2 << 4);
const CS_YUV_LIMITED_709: u32 = (1 << 2) | (1 << 4);

/// 根据 HDR10 标志返回 `ID3D11VideoContext1` 精确 `(输入, 输出)` DXGI 色彩空间组合，
/// 杜绝 HDR10 P2020 输入与硬编码 BT.709 输出混配导致的色彩失真。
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

/// 校验源纹理与目标呈现器是否同属一个 `ID3D11Device`（跨设备纹理必须显式回退或经共享句柄导入）。
pub fn texture_matches_device(src_texture: &ID3D11Texture2D, target: &ID3D11Device) -> bool {
    // SAFETY: `GetDevice` 仅返回 COM 引用计数对象，比较 `IUnknown` 原始指针判定同设备。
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

struct VideoProcessorState {
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
    is_hdr10: bool,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

/// Windows DirectComposition 独立硬件翻转交换链视频呈现器（`topmost = false` 置于 GPUI 控件层之下）。
pub struct WinVideoSurfacePresenter {
    hwnd: HWND,
    device: ID3D11Device,
    _context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    comp_device: IDCompositionDevice,
    comp_target: IDCompositionTarget,
    comp_visual: IDCompositionVisual,
    swap_chain: IDXGISwapChain3,
    viewport: PhysicalVideoViewport,
    is_hdr10: bool,
    visible: bool,
    vp_state: Option<VideoProcessorState>,
}

// SAFETY: 呈现器由单一专用视频呈现线程串行驱动，底层 D3D11 设备已启用 `ID3D11Multithread` 保护。
unsafe impl Send for WinVideoSurfacePresenter {}

impl WinVideoSurfacePresenter {
    /// 在指定 `HWND` 下挂载 DirectComposition 硬件翻转视频呈现层。
    pub fn new(
        hwnd: HWND,
        viewport: PhysicalVideoViewport,
        is_hdr10: bool,
    ) -> Result<Self, String> {
        if hwnd.0.is_null() {
            return Err("WinVideoSurfacePresenter 拒绝空 HWND".to_owned());
        }
        let (device, context, video_device, video_context) = create_d3d11_video_device()?;
        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("查询 IDXGIDevice 失败：{e}"))?;
        let adapter = unsafe { dxgi_device.GetAdapter() }
            .map_err(|e| format!("获取 DXGI 适配器失败：{e}"))?;
        let factory: IDXGIFactory2 =
            unsafe { adapter.GetParent() }.map_err(|e| format!("获取 IDXGIFactory2 失败：{e}"))?;

        let (format, color_space) = select_swapchain_format_and_colorspace(is_hdr10);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: viewport.width.max(2),
            Height: viewport.height.max(2),
            Format: format,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
        };
        let swap_chain1: IDXGISwapChain1 =
            unsafe { factory.CreateSwapChainForComposition(&device, &desc, None) }
                .map_err(|e| format!("CreateSwapChainForComposition 失败：{e}"))?;
        let swap_chain: IDXGISwapChain3 = swap_chain1
            .cast()
            .map_err(|e| format!("查询 IDXGISwapChain3 失败：{e}"))?;
        unsafe {
            let _ = swap_chain.SetMaximumFrameLatency(1);
            let _ = swap_chain.SetColorSpace1(color_space);
        }

        // SAFETY: 在现有窗口上挂载底部（`topmost = false`）DirectComposition 视觉层。
        let (comp_device, comp_target, comp_visual) = unsafe {
            let comp_device: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)
                .map_err(|e| format!("DCompositionCreateDevice 失败：{e}"))?;
            let comp_target = comp_device
                .CreateTargetForHwnd(hwnd, false)
                .map_err(|e| format!("CreateTargetForHwnd 失败：{e}"))?;
            let comp_visual = comp_device
                .CreateVisual()
                .map_err(|e| format!("CreateVisual 失败：{e}"))?;
            comp_visual
                .SetContent(&swap_chain)
                .map_err(|e| format!("SetContent 失败：{e}"))?;
            comp_visual
                .SetOffsetX2(viewport.x as f32)
                .map_err(|e| format!("SetOffsetX 失败：{e}"))?;
            comp_visual
                .SetOffsetY2(viewport.y as f32)
                .map_err(|e| format!("SetOffsetY 失败：{e}"))?;
            comp_target
                .SetRoot(&comp_visual)
                .map_err(|e| format!("SetRoot 失败：{e}"))?;
            comp_device
                .Commit()
                .map_err(|e| format!("DirectComposition Commit 失败：{e}"))?;
            (comp_device, comp_target, comp_visual)
        };

        Ok(Self {
            hwnd,
            device,
            _context: context,
            video_device,
            video_context,
            comp_device,
            comp_target,
            comp_visual,
            swap_chain,
            viewport,
            is_hdr10,
            visible: true,
            vp_state: None,
        })
    }

    /// 同步物理像素视口偏移与交换链尺寸；尺寸未变时仅更新视觉偏移并提交。
    pub fn sync_viewport(&mut self, viewport: PhysicalVideoViewport) -> Result<(), String> {
        if self.viewport == viewport {
            return Ok(());
        }
        let size_changed =
            self.viewport.width != viewport.width || self.viewport.height != viewport.height;
        self.viewport = viewport;
        if size_changed && viewport.is_non_empty() {
            self.vp_state = None;
            let (format, _) = select_swapchain_format_and_colorspace(self.is_hdr10);
            unsafe {
                self.swap_chain
                    .ResizeBuffers(
                        2,
                        viewport.width.max(2),
                        viewport.height.max(2),
                        format,
                        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                    )
                    .map_err(|e| format!("SwapChain ResizeBuffers 失败：{e}"))?;
            }
        }
        unsafe {
            self.comp_visual
                .SetOffsetX2(viewport.x as f32)
                .map_err(|e| format!("SetOffsetX 失败：{e}"))?;
            self.comp_visual
                .SetOffsetY2(viewport.y as f32)
                .map_err(|e| format!("SetOffsetY 失败：{e}"))?;
            self.comp_device
                .Commit()
                .map_err(|e| format!("DirectComposition Commit 失败：{e}"))?;
        }
        Ok(())
    }

    /// 控制硬件视频层可见性（软解回退、截屏或 `LOSSLESS_STILL` 时立即隐藏）。
    pub fn set_visible(&mut self, visible: bool) -> Result<(), String> {
        if self.visible == visible {
            return Ok(());
        }
        self.visible = visible;
        unsafe {
            if visible {
                self.comp_visual
                    .SetContent(&self.swap_chain)
                    .map_err(|e| format!("恢复硬件视频层失败：{e}"))?;
            } else {
                self.comp_visual
                    .SetContent(None::<&IUnknown>)
                    .map_err(|e| format!("隐藏硬件视频层失败：{e}"))?;
            }
            self.comp_device
                .Commit()
                .map_err(|e| format!("DirectComposition Commit 失败：{e}"))?;
        }
        Ok(())
    }

    /// 在 GPU 显存内经 `ID3D11VideoProcessorBlt` 缩放并翻转呈现到交换链；返回 `Ok(false)` 表示设备丢失。
    pub fn present_d3d11_texture(
        &mut self,
        src_texture: &ID3D11Texture2D,
        array_slice: u32,
        src_width: u32,
        src_height: u32,
        is_hdr10: bool,
    ) -> Result<bool, String> {
        if !self.viewport.is_non_empty() || src_width < 2 || src_height < 2 {
            return Ok(true);
        }
        // 拦截跨设备 `ID3D11Texture2D`，避免传入 `CreateVideoProcessorInputView` 触发 `E_INVALIDARG`，
        // 让调用方无缝回退到池化 BGRA `RenderImage` 路径。
        if !texture_matches_device(src_texture, &self.device) {
            return Err(
                "源纹理与 DirectComposition 呈现器不在同一 D3D11 设备，回退 BGRA8".to_owned(),
            );
        }
        if !self.visible {
            self.set_visible(true)?;
        }
        self.ensure_video_processor(src_width, src_height, is_hdr10)?;
        let Some(vp) = self.vp_state.as_ref() else {
            return Err("VideoProcessor 状态未就绪".to_owned());
        };
        let back_buffer: ID3D11Texture2D = unsafe { self.swap_chain.GetBuffer(0) }
            .map_err(|e| format!("GetBuffer(0) 失败：{e}"))?;
        let out_res: ID3D11Resource = back_buffer
            .cast()
            .map_err(|e| format!("BackBuffer 转 Resource 失败：{e}"))?;
        let src_res: ID3D11Resource = src_texture
            .cast()
            .map_err(|e| format!("源纹理转 Resource 失败：{e}"))?;
        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: array_slice,
                },
            },
        };
        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let (mut in_view, mut out_view) = (None, None);
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(
                    &src_res,
                    &vp.enumerator,
                    &in_desc,
                    Some(&mut in_view),
                )
                .map_err(|e| format!("CreateVideoProcessorInputView(present) 失败：{e}"))?;
            self.video_device
                .CreateVideoProcessorOutputView(
                    &out_res,
                    &vp.enumerator,
                    &out_desc,
                    Some(&mut out_view),
                )
                .map_err(|e| format!("CreateVideoProcessorOutputView(present) 失败：{e}"))?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(in_view),
                ppFutureSurfaces: ptr::null_mut(),
                ppPastSurfacesRight: ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: ptr::null_mut(),
            };
            let blt_res = self.video_context.VideoProcessorBlt(
                &vp.processor,
                out_view.as_ref().ok_or_else(|| "输出视图为空".to_owned())?,
                0,
                std::slice::from_ref(&stream),
            );
            let _ = ManuallyDrop::take(&mut stream.pInputSurface);
            let _ = ManuallyDrop::take(&mut stream.pInputSurfaceRight);
            if let Err(err) = blt_res {
                return if is_device_lost_hr(err.code()) {
                    Ok(false)
                } else {
                    Err(format!("VideoProcessorBlt(present) 失败：{err}"))
                };
            }
            // DirectComposition 交换链不支持 `DXGI_PRESENT_ALLOW_TEARING`，直接走零延迟翻页标志 `0`。
            let hr = self.swap_chain.Present(0, DXGI_PRESENT(0));
            if is_device_lost_hr(hr) {
                return Ok(false);
            }
            hr.ok()
                .map_err(|e| format!("SwapChain Present 失败：{e}"))?;
        }
        Ok(true)
    }

    /// 遇到设备丢失/重置后原地重建 D3D11 设备、交换链与 DirectComposition 视觉层。
    pub fn recreate_on_device_lost(&mut self) -> Result<(), String> {
        *self = Self::new(self.hwnd, self.viewport, self.is_hdr10)?;
        Ok(())
    }

    /// 返回当前呈现层绑定的 `ID3D11Device`（供同设备零拷贝纹理共享校验）。
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    fn ensure_video_processor(
        &mut self,
        src_width: u32,
        src_height: u32,
        is_hdr10: bool,
    ) -> Result<(), String> {
        let (dst_width, dst_height) = (self.viewport.width.max(2), self.viewport.height.max(2));
        // 若 HDR10 开关发生动态变化，必须先同步重配交换链像素格式与 DXGI 色彩空间，再重建 VideoProcessor。
        let vc1: Option<ID3D11VideoContext1> = self.video_context.cast().ok();
        let effective_hdr10 = is_hdr10 && vc1.is_some();
        if self.is_hdr10 != effective_hdr10 {
            let (format, sc_cs) = select_swapchain_format_and_colorspace(effective_hdr10);
            unsafe {
                self.swap_chain
                    .ResizeBuffers(
                        2,
                        dst_width,
                        dst_height,
                        format,
                        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                    )
                    .map_err(|e| format!("HDR10 切换 ResizeBuffers 失败：{e}"))?;
                self.swap_chain
                    .SetColorSpace1(sc_cs)
                    .map_err(|e| format!("HDR10 切换 SetColorSpace1 失败：{e}"))?;
            }
            self.is_hdr10 = effective_hdr10;
            self.vp_state = None;
        }
        if self.vp_state.as_ref().is_some_and(|vp| {
            vp.src_width == src_width
                && vp.src_height == src_height
                && vp.dst_width == dst_width
                && vp.dst_height == dst_height
                && vp.is_hdr10 == effective_hdr10
        }) {
            return Ok(());
        }
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: dst_width,
            OutputHeight: dst_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let (enumerator, processor) = unsafe {
            let enumerator = self
                .video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("CreateVideoProcessorEnumerator(present) 失败：{e}"))?;
            let processor = self
                .video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor(present) 失败：{e}"))?;
            if let Some(ctx1) = vc1.as_ref() {
                let (in_cs, out_cs) = select_vp_dxgi_colorspaces(effective_hdr10);
                ctx1.VideoProcessorSetStreamColorSpace1(&processor, 0, in_cs);
                ctx1.VideoProcessorSetOutputColorSpace1(&processor, out_cs);
            } else {
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: CS_YUV_LIMITED_709,
                };
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: CS_RGB_FULL_709,
                };
                self.video_context
                    .VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                self.video_context
                    .VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            }
            self.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src_width as i32,
                bottom: src_height as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dst_width as i32,
                bottom: dst_height as i32,
            };
            self.video_context.VideoProcessorSetStreamSourceRect(
                &processor,
                0,
                true,
                Some(&src_rect),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&dst_rect),
            );
            self.video_context
                .VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
            (enumerator, processor)
        };
        self.vp_state = Some(VideoProcessorState {
            src_width,
            src_height,
            dst_width,
            dst_height,
            is_hdr10: effective_hdr10,
            enumerator,
            processor,
        });
        Ok(())
    }
}

impl Drop for WinVideoSurfacePresenter {
    /// 销毁前清空视觉内容并解绑 `IDCompositionTarget` 根节点，避免残留黑框或句柄泄漏。
    fn drop(&mut self) {
        unsafe {
            let _ = self.comp_visual.SetContent(None::<&IUnknown>);
            let _ = self.comp_target.SetRoot(None::<&IDCompositionVisual>);
            let _ = self.comp_device.Commit();
        }
    }
}

fn create_d3d11_video_device() -> Result<
    (
        ID3D11Device,
        ID3D11DeviceContext,
        ID3D11VideoDevice,
        ID3D11VideoContext,
    ),
    String,
> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| format!("D3D11CreateDevice(present) 失败：{e}"))?;
    }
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
