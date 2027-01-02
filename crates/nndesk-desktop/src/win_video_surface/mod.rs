//! Windows DirectComposition 独立硬件视频呈现层（方案 A：不修改锁定版 `gpui = "=0.3.0"`）：
//! 在宿主 `HWND` 上挂载 `IDCompositionVisual` + `CreateSwapChainForComposition`
//! （`DXGI_SWAP_EFFECT_FLIP_DISCARD` + `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`），
//! 经 `ID3D11VideoProcessorBlt` 在 GPU 显存内零 CPU 拷贝完成 NV12 / P010 / AYUV / BGRA 缩放与色彩空间转换；
//! 支持 `IDXGIFactory4::EnumAdapterByLuid` 匹配解码适配器（P1-A）、`SetClip` 裁剪矩形（P1-B）与按需 staging 回读（P1-F）。
//!
//! @author kongweiguang

#![cfg(target_os = "windows")]

mod present;
mod readback;
mod shared;
mod viewport;

use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct3D11::{
                ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext,
                ID3D11VideoDevice,
            },
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
                IDCompositionVisual,
            },
            Dxgi::{
                Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_SAMPLE_DESC},
                DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
                DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
                IDXGISwapChain3,
            },
        },
    },
    core::{IUnknown, Interface},
};

pub use readback::readback_d3d11_surface_bgra;
pub use shared::{
    CONSUMER_KEYED_MUTEX_TIMEOUT_MS, KeyedMutexGuard, SharedTextureCache, SharedTextureRoute,
    decide_shared_texture_route, query_device_adapter_luid,
};
pub use viewport::{
    PhysicalVideoViewport, extract_hwnd, is_device_lost_hr, requires_swapchain_reconfig,
    select_swapchain_format_and_colorspace, select_vp_dxgi_colorspaces, texture_matches_device,
};
use viewport::{VideoProcessorState, create_d3d11_video_device_for_luid};

/// Windows DirectComposition 独立硬件翻转交换链视频呈现器（`topmost = false` 置于 GPUI 控件层之下）。
pub struct WinVideoSurfacePresenter {
    hwnd: HWND,
    device: ID3D11Device,
    adapter_luid: Option<(u32, i32)>,
    _context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    comp_device: IDCompositionDevice,
    comp_target: IDCompositionTarget,
    comp_visual: IDCompositionVisual,
    swap_chain: IDXGISwapChain3,
    shared_cache: SharedTextureCache,
    viewport: PhysicalVideoViewport,
    last_clip: (f32, f32, f32, f32),
    is_hdr10: bool,
    visible: bool,
    vp_state: Option<VideoProcessorState>,
}

// SAFETY: 呈现器由单一专用视频呈现线程串行驱动，底层 D3D11 设备已启用 `ID3D11Multithread` 保护。
unsafe impl Send for WinVideoSurfacePresenter {}

impl WinVideoSurfacePresenter {
    /// 在指定 `HWND` 下挂载 DirectComposition 硬件翻转视频呈现层（默认自动选择硬件适配器）。
    pub fn new(
        hwnd: HWND,
        viewport: PhysicalVideoViewport,
        is_hdr10: bool,
    ) -> Result<Self, String> {
        Self::new_for_luid(hwnd, viewport, is_hdr10, None)
    }

    /// 按可选解码适配器 `LUID` 创建呈现器并设置 `IDCompositionVisual::SetClip` 视口裁剪（P1-A/B）。
    pub fn new_for_luid(
        hwnd: HWND,
        viewport: PhysicalVideoViewport,
        is_hdr10: bool,
        preferred_luid: Option<(u32, i32)>,
    ) -> Result<Self, String> {
        if hwnd.0.is_null() {
            return Err("WinVideoSurfacePresenter 拒绝空 HWND".to_owned());
        }
        let (device, context, video_device, video_context) =
            create_d3d11_video_device_for_luid(preferred_luid)?;
        let adapter_luid = query_device_adapter_luid(&device);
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
            let clip = comp_device
                .CreateRectangleClip()
                .map_err(|e| format!("CreateRectangleClip 失败：{e}"))?;
            clip.SetLeft2(0.0)
                .and_then(|()| clip.SetTop2(0.0))
                .and_then(|()| clip.SetRight2(viewport.width as f32))
                .and_then(|()| clip.SetBottom2(viewport.height as f32))
                .map_err(|e| format!("设置 DirectComposition 裁剪矩形失败：{e}"))?;
            comp_visual
                .SetClip(&clip)
                .map_err(|e| format!("SetClip 失败：{e}"))?;
            comp_target
                .SetRoot(&comp_visual)
                .map_err(|e| format!("SetRoot 失败：{e}"))?;
            comp_device
                .Commit()
                .map_err(|e| format!("DirectComposition Commit 失败：{e}"))?;
            (comp_device, comp_target, comp_visual)
        };

        let initial_clip = (0.0, 0.0, viewport.width as f32, viewport.height as f32);
        Ok(Self {
            hwnd,
            device,
            adapter_luid,
            _context: context,
            video_device,
            video_context,
            comp_device,
            comp_target,
            comp_visual,
            swap_chain,
            shared_cache: SharedTextureCache::default(),
            viewport,
            last_clip: initial_clip,
            is_hdr10,
            visible: true,
            vp_state: None,
        })
    }

    /// 同步物理像素视口偏移、交换链尺寸与 `comp_visual.SetClip` 裁剪矩形（P1-B）。
    pub fn sync_viewport(&mut self, viewport: PhysicalVideoViewport) -> Result<(), String> {
        self.sync_viewport_with_clip(
            viewport,
            (0.0, 0.0, viewport.width as f32, viewport.height as f32),
        )
    }

    /// 同步视口及相对于交换链原点的图像裁剪矩形 `(left, top, right, bottom)`。
    pub fn sync_viewport_with_clip(
        &mut self,
        viewport: PhysicalVideoViewport,
        image_bounds: (f32, f32, f32, f32),
    ) -> Result<(), String> {
        if self.viewport == viewport && self.last_clip == image_bounds {
            return Ok(());
        }
        let size_changed =
            self.viewport.width != viewport.width || self.viewport.height != viewport.height;
        self.viewport = viewport;
        self.last_clip = image_bounds;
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
            let clip = self
                .comp_device
                .CreateRectangleClip()
                .map_err(|e| format!("CreateRectangleClip 失败：{e}"))?;
            clip.SetLeft2(image_bounds.0)
                .and_then(|()| clip.SetTop2(image_bounds.1))
                .and_then(|()| clip.SetRight2(image_bounds.2.max(image_bounds.0)))
                .and_then(|()| clip.SetBottom2(image_bounds.3.max(image_bounds.1)))
                .map_err(|e| format!("设置 DirectComposition 裁剪矩形失败：{e}"))?;
            self.comp_visual
                .SetClip(&clip)
                .map_err(|e| format!("SetClip 失败：{e}"))?;
            self.comp_device
                .Commit()
                .map_err(|e| format!("DirectComposition Commit 失败：{e}"))?;
        }
        Ok(())
    }

    /// 控制硬件视频层可见性（软解回退、截屏或 `LOSSLESS_STILL` 时隐藏）。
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

    /// 呈现 `D3d11SharedVideoSurface`：同设备直接 Blit；跨设备同 `AdapterLuid` 时经
    /// `OpenSharedResource` + `IDXGIKeyedMutex` RAII 守卫完成 100% VRAM 零拷贝呈现。
    pub fn present_shared_surface(
        &mut self,
        surface: &nndesk_media::frame_pool::D3d11SharedVideoSurface,
    ) -> Result<bool, String> {
        if !self.viewport.is_non_empty() || surface.width < 2 || surface.height < 2 {
            return Ok(true);
        }
        let same_device = texture_matches_device(&surface.texture, &self.device);
        let shared_handle = (!same_device)
            .then(|| surface.try_shared_handle())
            .flatten();
        match decide_shared_texture_route(
            same_device,
            surface.adapter_luid,
            self.adapter_luid,
            shared_handle,
        ) {
            SharedTextureRoute::SameDevice => self.blit_and_present(
                &surface.texture,
                surface.array_slice,
                surface.width,
                surface.height,
                surface.is_hdr10,
            ),
            SharedTextureRoute::OpenSharedSameLuid { handle } => {
                let opened = self.shared_cache.open_or_get(
                    &self.device,
                    handle,
                    surface.width,
                    surface.height,
                    surface.dxgi_format,
                )?;
                let _mutex_guard = if let (Some(mutex), Some(acq), Some(rel)) = (
                    opened.keyed_mutex.as_ref(),
                    surface.keyed_mutex_acquire_key,
                    surface.keyed_mutex_release_key,
                ) {
                    Some(KeyedMutexGuard::acquire(
                        mutex,
                        acq,
                        rel,
                        CONSUMER_KEYED_MUTEX_TIMEOUT_MS,
                    )?)
                } else {
                    None
                };
                self.blit_and_present(
                    &opened.texture,
                    0,
                    surface.width,
                    surface.height,
                    surface.is_hdr10,
                )
            }
            SharedTextureRoute::FallbackCpu(reason) => Err(reason.to_owned()),
        }
    }

    /// 兼容同设备纹理直接呈现入口；跨设备纹理将显式返回错误供调用方回退 BGRA8。
    #[allow(dead_code)]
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
        if !texture_matches_device(src_texture, &self.device) {
            return Err(
                "源纹理与 DirectComposition 呈现器不在同一 D3D11 设备，回退 BGRA8".to_owned(),
            );
        }
        self.blit_and_present(src_texture, array_slice, src_width, src_height, is_hdr10)
    }

    /// 遇到设备丢失/重置后原地清空共享缓存并按原适配器 `LUID` 重建 D3D11 设备与交换链。
    pub fn recreate_on_device_lost(&mut self) -> Result<(), String> {
        self.shared_cache.clear();
        *self = Self::new_for_luid(self.hwnd, self.viewport, self.is_hdr10, self.adapter_luid)?;
        Ok(())
    }

    /// 返回当前呈现层绑定的 `ID3D11Device`。
    #[allow(dead_code)]
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }
}

impl Drop for WinVideoSurfacePresenter {
    /// 销毁前清空共享纹理缓存、视觉内容并解绑 `IDCompositionTarget` 根节点。
    fn drop(&mut self) {
        self.shared_cache.clear();
        unsafe {
            let _ = self.comp_visual.SetContent(None::<&IUnknown>);
            let _ = self.comp_target.SetRoot(None::<&IDCompositionVisual>);
            let _ = self.comp_device.Commit();
        }
    }
}
