//! `WinVideoSurfacePresenter` 的 `ID3D11VideoProcessorBlt` 显存缩放色彩转换与翻转呈现子模块。
//! @author kongweiguang

#![cfg(target_os = "windows")]

use std::{mem::ManuallyDrop, ptr};

use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
            D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Resource,
            ID3D11Texture2D, ID3D11VideoContext1,
        },
        Dxgi::{DXGI_PRESENT, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT},
    },
    core::Interface,
};

use super::{
    WinVideoSurfacePresenter, is_device_lost_hr, select_swapchain_format_and_colorspace,
    viewport::{VideoProcessorSpec, build_video_processor_state},
};

impl WinVideoSurfacePresenter {
    /// 在 GPU 显存内执行 `ID3D11VideoProcessorBlt` 缩放色彩转换并翻转呈现；`Ok(false)` 表示设备丢失。
    pub(super) fn blit_and_present(
        &mut self,
        src_texture: &ID3D11Texture2D,
        array_slice: u32,
        src_width: u32,
        src_height: u32,
        is_hdr10: bool,
    ) -> Result<bool, String> {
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
            // DirectComposition 交换链不支持 `DXGI_PRESENT_ALLOW_TEARING`，使用零延迟标志 `0`。
            let hr = self.swap_chain.Present(0, DXGI_PRESENT(0));
            if is_device_lost_hr(hr) {
                return Ok(false);
            }
            hr.ok()
                .map_err(|e| format!("SwapChain Present 失败：{e}"))?;
        }
        Ok(true)
    }

    /// 按当前视口尺寸、源分辨率与 HDR10 状态按需重建交换链格式与 `ID3D11VideoProcessor`。
    fn ensure_video_processor(
        &mut self,
        src_width: u32,
        src_height: u32,
        is_hdr10: bool,
    ) -> Result<(), String> {
        let (dst_width, dst_height) = (self.viewport.width.max(2), self.viewport.height.max(2));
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
        let spec = VideoProcessorSpec {
            src_width,
            src_height,
            dst_width,
            dst_height,
            is_hdr10: effective_hdr10,
        };
        if self.vp_state.as_ref().is_some_and(|vp| vp.spec == spec) {
            return Ok(());
        }
        self.vp_state = Some(build_video_processor_state(
            &self.video_device,
            &self.video_context,
            vc1.as_ref(),
            spec,
        )?);
        Ok(())
    }
}
