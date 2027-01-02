//! `NvencNativeEncoder` 的显存表面准备、GPU 缩放/色彩空间转换、比特流锁定拷贝与 CPU 输入上传实现子模块。
//!
//! @author kongweiguang

use std::{ffi::c_void, time::Instant};

use nndesk_session_core::{
    AppError,
    ports::media::{CapturedFrame, EncodedPacketMeta, PixelFormat, VideoEncoder},
};
use tracing::warn;
use windows::{
    Win32::Graphics::{
        Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Resource, ID3D11Texture2D},
        Dxgi::Common::{
            DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
        },
    },
    core::Interface,
};

use crate::{
    codec::{
        win_d3d11_shader::D3d11Yuv444ShaderConverter,
        win_d3d11_vp::{
            D3d11VideoColorConverter, readback_texture_to_captured_frame_cached,
            texture_belongs_to_device,
        },
        win_mf_tuning::{
            D3d11VideoScalingConverter, VideoScaleSpec, clamp_encode_dimensions,
            downscale_captured_frame_into,
        },
        win_nvenc_ffi::{
            NV_ENC_LOCK_BITSTREAM_VER, NV_ENC_MAP_INPUT_RESOURCE_VER, NV_ENC_PIC_FLAG_FORCEIDR,
            NV_ENC_PIC_FLAG_OUTPUT_SPSPPS, NV_ENC_PIC_PARAMS_VER, NV_ENC_PIC_STRUCT_FRAME,
            NV_ENC_PIC_TYPE_IDR, NV_ENC_SUCCESS, NvEncBuf, NvEncodeApi, nvenc_err,
        },
        win_nvenc_native::{NvencNativeEncoder, validate_bgra_input_bounds},
    },
    color::{ColorSpace, I420Layout, Nv12Layout, i420_to_bgra_into, nv12_to_bgra_into},
};

impl NvencNativeEncoder {
    /// 接收 GPU `ID3D11Texture2D`（BGRA8 / NV12 / P010 / AYUV）执行纯 VRAM 零 CPU 拷贝编码；
    /// 采集尺寸变化时自动平滑热重配，超硬件上限或奇数尺寸自动硬件缩降，跨 GPU 设备纹理自动安全回读上传。
    pub fn encode_d3d11_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        capture_timestamp_us: u64,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        if self.handle.session.is_null() {
            self.reset_hardware_session()?;
        }
        let started = Instant::now();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` 为有效 COM 引用。
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width < 2 || desc.Height < 2 {
            return Err(AppError::Media(format!(
                "原生 NVENC 输入纹理尺寸过小：{}x{}",
                desc.Width, desc.Height
            )));
        }

        let (target_w, target_h) = clamp_encode_dimensions(
            desc.Width,
            desc.Height,
            self.max_hw_width,
            self.max_hw_height,
        );
        if target_w != self.config.width || target_h != self.config.height {
            let mut next_cfg = self.config.clone();
            next_cfg.width = target_w;
            next_cfg.height = target_h;
            self.reconfigure(&next_cfg)?;
        }

        let needs_scale = desc.Width != target_w || desc.Height != target_h;
        let can_gpu_stage = texture_belongs_to_device(texture, &self.device)
            && (!needs_scale || self.negotiated.dxgi_format != DXGI_FORMAT_AYUV);
        if can_gpu_stage {
            self.stage_same_device_texture(texture, &desc)?;
            return self.encode_registered_surface(started, out);
        }

        let captured = readback_texture_to_captured_frame_cached(
            texture,
            0,
            capture_timestamp_us,
            &self.fallback_pool,
            &mut self.readback_staging,
        )?;
        let res = self.encode(&captured, out);
        self.fallback_pool.recycle(captured.data);
        res
    }

    /// 将同设备输入纹理通过纯显存路径（HLSL AYUV 着色器 / VideoProcessor 缩放或色彩转换 / GPU CopyResource）写入已注册 NVENC 纹理。
    pub(crate) fn stage_same_device_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(), AppError> {
        let needs_scale = desc.Width != self.config.width || desc.Height != self.config.height;
        if !needs_scale && desc.Format == self.negotiated.dxgi_format {
            return self.copy_gpu_texture_to_registered(texture);
        }

        let is_bgra = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
        let is_yuv = desc.Format == DXGI_FORMAT_NV12 || desc.Format == DXGI_FORMAT_P010;

        if needs_scale {
            if !is_bgra && !is_yuv {
                return Err(AppError::Media(format!(
                    "原生 NVENC 显存缩放不支持输入格式 {:?}",
                    desc.Format
                )));
            }
            let spec = VideoScaleSpec {
                input_width: desc.Width,
                input_height: desc.Height,
                input_is_rgb: is_bgra,
                output_width: self.config.width,
                output_height: self.config.height,
                output_format: self.negotiated.dxgi_format,
            };
            let rebuild_scaler = self
                .vp_scaler
                .as_ref()
                .is_none_or(|scaler| !scaler.matches(spec));
            if rebuild_scaler {
                self.vp_scaler = Some(D3d11VideoScalingConverter::new(
                    self.device.clone(),
                    &self.context,
                    spec,
                )?);
            }
            let scaled_tex = self
                .vp_scaler
                .as_mut()
                .ok_or_else(|| AppError::Media("NVENC VideoProcessor 缩放器未就绪".to_owned()))?
                .scale_and_convert(texture)?;
            return self.copy_gpu_texture_to_registered(&scaled_tex);
        }

        if !is_bgra {
            return Err(AppError::Media(format!(
                "原生 NVENC 显存转换不支持输入格式 {:?}",
                desc.Format
            )));
        }

        if self.negotiated.dxgi_format == DXGI_FORMAT_AYUV {
            let needs_init = match &self.ayuv_shader {
                Some(shader) => !shader.matches(self.config.width, self.config.height),
                None => true,
            };
            if needs_init {
                self.ayuv_shader = Some(D3d11Yuv444ShaderConverter::new(
                    self.device.clone(),
                    &self.context,
                    self.config.width,
                    self.config.height,
                )?);
            }
            let rtv = self
                .registered_ayuv_rtv
                .as_ref()
                .ok_or_else(|| AppError::Media("缺少 AYUV 注册纹理 RTV".to_owned()))?;
            let shader = self
                .ayuv_shader
                .as_mut()
                .ok_or_else(|| AppError::Media("AYUV 着色器未就绪".to_owned()))?;
            shader.convert_bgra_into_rtv(texture, rtv)?;
            return Ok(());
        }

        let target_fmt = self.negotiated.dxgi_format;
        let needs_vp = match &self.vp_converter {
            Some(vp) => !vp.matches(self.config.width, self.config.height, target_fmt),
            None => true,
        };
        if needs_vp {
            self.vp_converter = Some(D3d11VideoColorConverter::new(
                self.device.clone(),
                &self.context,
                self.config.width,
                self.config.height,
                target_fmt,
            )?);
        }
        let yuv_tex = self
            .vp_converter
            .as_mut()
            .ok_or_else(|| AppError::Media("VideoProcessor 未就绪".to_owned()))?
            .convert_bgra_to_yuv(texture)?;
        self.copy_gpu_texture_to_registered(&yuv_tex)
    }

    /// 将同设备同格式的源纹理直接 `CopyResource` 拷贝至 NVENC 已注册显存纹理。
    fn copy_gpu_texture_to_registered(&self, src_tex: &ID3D11Texture2D) -> Result<(), AppError> {
        // SAFETY: 同设备同格式同尺寸显存拷贝。
        unsafe {
            let dst: ID3D11Resource = self.registered_tex.cast().map_err(|err| {
                AppError::Media(format!("registered_tex 转 Resource 失败：{err}"))
            })?;
            let src: ID3D11Resource = src_tex
                .cast()
                .map_err(|err| AppError::Media(format!("源纹理转 Resource 失败：{err}")))?;
            self.context.CopyResource(&dst, &src);
            self.context.Flush();
        }
        Ok(())
    }

    /// 映射已注册显存表面、提交同步超低延迟编码并锁定拷出比特流（确保异常路径配对 Unmap/Unlock）。
    pub(crate) fn encode_registered_surface(
        &mut self,
        started: Instant,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let api = self.handle.api;
        let session = self.handle.session;
        if session.is_null()
            || self.handle.registered_resource.is_null()
            || self.handle.bitstream.is_null()
        {
            return Err(AppError::Media(
                "原生 NVENC 会话或显存输入/比特流句柄为空，拒绝调用编码 FFI".to_owned(),
            ));
        }

        let mut map_req = NvEncBuf::<1544>::with_version(NV_ENC_MAP_INPUT_RESOURCE_VER);
        map_req.write_ptr(16, self.handle.registered_resource);
        // SAFETY: 映射已注册 GPU 纹理，下方局部守卫保证无论成功失败均配对 Unmap。
        let map_status = unsafe { (api.map_input_resource)(session, map_req.as_mut_ptr()) };
        if map_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(api, session, "nvEncMapInputResource", map_status));
        }
        let mapped_res = map_req.read_ptr(24);
        let mapped_fmt = map_req.read_u32(32);

        struct UnmapGuard {
            api: &'static NvEncodeApi,
            session: *mut c_void,
            mapped: *mut c_void,
        }
        impl Drop for UnmapGuard {
            /// 退出作用域时配对解除已映射的 NVENC 输入显存资源。
            fn drop(&mut self) {
                // SAFETY: 与 `nvEncMapInputResource` 严格配对。
                let _ = unsafe { (self.api.unmap_input_resource)(self.session, self.mapped) };
            }
        }
        let _unmap_guard = UnmapGuard {
            api,
            session,
            mapped: mapped_res,
        };

        let force_idr = self.force_next_keyframe;
        let fps = u64::from(self.config.target_fps.max(1));
        let duration_100ns = 10_000_000 / fps;
        let timestamp_100ns = self.frame_index.saturating_mul(duration_100ns);

        let mut pic = NvEncBuf::<3360>::with_version(NV_ENC_PIC_PARAMS_VER);
        pic.write_u32(4, self.config.width);
        pic.write_u32(8, self.config.height);
        pic.write_u32(12, self.config.width);
        pic.write_u32(
            16,
            if force_idr {
                NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
            } else {
                0
            },
        );
        pic.write_u32(20, (self.frame_index & 0xFFFF_FFFF) as u32);
        pic.write_u64(24, timestamp_100ns);
        pic.write_u64(32, duration_100ns);
        pic.write_ptr(40, mapped_res);
        pic.write_ptr(48, self.handle.bitstream);
        pic.write_u32(
            64,
            if mapped_fmt != 0 {
                mapped_fmt
            } else {
                self.nv_buffer_format
            },
        );
        pic.write_u32(68, NV_ENC_PIC_STRUCT_FRAME);

        // SAFETY: `pic` 含已映射显存输入与输出比特流缓冲，执行零 B 帧同步编码。
        let enc_status = unsafe { (api.encode_picture)(session, pic.as_mut_ptr()) };
        if enc_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(api, session, "nvEncEncodePicture", enc_status));
        }

        let mut lock = NvEncBuf::<1544>::with_version(NV_ENC_LOCK_BITSTREAM_VER);
        lock.write_ptr(8, self.handle.bitstream);
        // SAFETY: 锁定输出比特流读取 Annex-B 负载，立即由局部 RAII 守卫确保在任何退出/展开路径配对解锁。
        let lock_status = unsafe { (api.lock_bitstream)(session, lock.as_mut_ptr()) };
        if lock_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(api, session, "nvEncLockBitstream", lock_status));
        }
        // 仅在 `nvEncLockBitstream` 成功后清除强制关键帧与推进帧序号，避免锁失败丢失 IDR 恢复请求。
        self.force_next_keyframe = false;
        self.frame_index = self.frame_index.saturating_add(1);

        struct UnlockBitstreamGuard {
            api: &'static NvEncodeApi,
            session: *mut c_void,
            bitstream: *mut c_void,
        }
        impl Drop for UnlockBitstreamGuard {
            /// 在解除输入映射前优先配对解锁 NVENC 输出比特流缓冲。
            fn drop(&mut self) {
                // SAFETY: 声明在 `_unmap_guard` 之后，严格保证先 `UnlockBitstream` 再 `UnmapInputResource`。
                let status = unsafe { (self.api.unlock_bitstream)(self.session, self.bitstream) };
                if status != NV_ENC_SUCCESS {
                    warn!("nvEncUnlockBitstream 返回非零状态：{status}");
                }
            }
        }
        let unlock_guard = UnlockBitstreamGuard {
            api,
            session,
            bitstream: self.handle.bitstream,
        };

        let bs_len = lock.read_u32(36) as usize;
        let bs_ptr = lock.read_ptr(56).cast::<u8>();
        let pic_type = lock.read_u32(64);
        out.clear();
        if !bs_ptr.is_null() && bs_len > 0 {
            // SAFETY: `nvEncLockBitstream` 保证 `[bs_ptr, bs_ptr + bs_len)` 在 `unlock_guard` 析构前只读有效。
            let slice = unsafe { std::slice::from_raw_parts(bs_ptr, bs_len) };
            out.extend_from_slice(slice);
        }
        drop(unlock_guard);

        let summary = self.param_cache.inspect_and_update(self.codec, out);
        self.param_cache
            .ensure_parameter_sets_on_idr(self.codec, summary, out);
        let is_keyframe = pic_type == NV_ENC_PIC_TYPE_IDR || summary.has_idr;

        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            is_hdr10: self.negotiated.is_hdr10(),
            is_chroma_444: self.negotiated.is_chroma_444(),
        })
    }

    /// 执行 CPU `CapturedFrame` 上传至 GPU 并完成单帧同步硬编（支持奇数尺寸或超上限分辨率自动缩降）。
    pub(crate) fn encode_cpu_frame_internal(
        &mut self,
        frame: &CapturedFrame,
        started: Instant,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        if frame.width < 2 || frame.height < 2 {
            return Err(AppError::Media(format!(
                "原生 NVENC 输入帧尺寸过小：{}x{}",
                frame.width, frame.height
            )));
        }
        let (target_w, target_h) = clamp_encode_dimensions(
            frame.width,
            frame.height,
            self.max_hw_width,
            self.max_hw_height,
        );
        if target_w != self.config.width || target_h != self.config.height {
            let mut next_cfg = self.config.clone();
            next_cfg.width = target_w;
            next_cfg.height = target_h;
            self.reconfigure(&next_cfg)?;
        }

        let mut scaled_holder: Option<CapturedFrame> = None;
        let active_frame = if frame.width != target_w || frame.height != target_h {
            scaled_holder = Some(downscale_captured_frame_into(
                frame,
                target_w,
                target_h,
                &mut self.scaled_cpu_scratch,
            )?);
            scaled_holder.as_ref().unwrap_or(frame)
        } else {
            frame
        };

        let upload_tex = self.ensure_upload_bgra_texture()?;
        let res = self.upload_and_stage_cpu_frame(active_frame, &upload_tex);
        if let Some(mut scaled) = scaled_holder {
            self.scaled_cpu_scratch = std::mem::take(&mut scaled.data);
        }
        res?;
        self.encode_registered_surface(started, out)
    }

    /// 校验 CPU 帧像素格式与边界后上传至临时 D3D11 纹理，再经 GPU 色彩转换写入已注册表面。
    fn upload_and_stage_cpu_frame(
        &mut self,
        frame: &CapturedFrame,
        upload_tex: &ID3D11Texture2D,
    ) -> Result<(), AppError> {
        let (bgra_bytes, bgra_stride) = match frame.pixel_format {
            PixelFormat::Bgra8 => {
                validate_bgra_input_bounds(frame.width, frame.height, frame.stride, &frame.data)?;
                (frame.data.as_slice(), frame.stride)
            }
            PixelFormat::Nv12 => {
                let layout = Nv12Layout::with_strides(
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.stride,
                )?;
                let stride = frame.width * 4;
                nv12_to_bgra_into(
                    &frame.data,
                    layout,
                    ColorSpace::Bt709Limited,
                    stride,
                    &mut self.cpu_bgra_scratch,
                )?;
                (self.cpu_bgra_scratch.as_slice(), stride)
            }
            PixelFormat::I420 => {
                let layout = I420Layout::packed(frame.width, frame.height)?;
                let stride = frame.width * 4;
                i420_to_bgra_into(
                    &frame.data,
                    layout,
                    ColorSpace::Bt709Limited,
                    stride,
                    &mut self.cpu_bgra_scratch,
                )?;
                (self.cpu_bgra_scratch.as_slice(), stride)
            }
            other => {
                return Err(AppError::Media(format!(
                    "原生 NVENC CPU 路径暂不支持输入像素格式 {other:?}"
                )));
            }
        };

        validate_bgra_input_bounds(frame.width, frame.height, bgra_stride, bgra_bytes)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: 已通过受检乘法核验 `bgra_stride >= width * 4` 且 `bgra_bytes` 覆盖完整图像行，无越界读取。
        unsafe {
            upload_tex.GetDesc(&mut desc);
            let dst_res: ID3D11Resource = upload_tex
                .cast()
                .map_err(|err| AppError::Media(format!("upload_tex 转 Resource 失败：{err}")))?;
            self.context.UpdateSubresource(
                &dst_res,
                0,
                None,
                bgra_bytes.as_ptr().cast(),
                bgra_stride,
                0,
            );
        }
        self.stage_same_device_texture(upload_tex, &desc)
    }
}
