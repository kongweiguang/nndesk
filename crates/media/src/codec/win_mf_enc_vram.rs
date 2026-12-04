//! `MfHardwareEncoder` 的 `VideoEncoder` 端口实现、纯显存（VRAM）纹理输入与 `ID3D11VideoProcessor` 缩放/色彩转换子模块。
//!
//! @author kongweiguang

use std::time::Instant;

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use tracing::warn;
use windows::Win32::{
    Graphics::{
        Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D},
        Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_NV12,
            DXGI_FORMAT_P010,
        },
    },
    Media::MediaFoundation::{
        CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
        CODECAPI_AVEncCommonMeanBitRate,
    },
};

use crate::codec::{
    win_d3d11_vp::{
        D3d11VideoColorConverter, create_dxgi_surface_sample, readback_texture_to_captured_frame,
        texture_belongs_to_device,
    },
    win_mf_common::create_memory_sample,
    win_mf_d3d::codec_api_set_u32,
    win_mf_enc::MfHardwareEncoder,
    win_mf_tuning::{
        D3d11VideoScalingConverter, VideoScaleSpec, clamp_encode_dimensions,
        downscale_captured_frame_into, prepare_cpu_input_bytes,
    },
};

impl MfHardwareEncoder {
    /// 直接接收 GPU `ID3D11Texture2D`（BGRA8 / NV12 / P010）执行纯 VRAM 零 CPU 拷贝编码；
    /// 采集分辨率变化（如 1080P -> 2K / 4K）时自动按 4K 硬件上限平滑热重建编码器（复用同一 D3D11Device）。
    pub fn encode_d3d11_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        capture_timestamp_us: u64,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let started = Instant::now();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` 为有效 COM 接口引用。
        unsafe { texture.GetDesc(&mut desc) };

        let (cap_w, cap_h) = self.effective_resolution_cap(desc.Width, desc.Height);
        let (target_w, target_h) = clamp_encode_dimensions(desc.Width, desc.Height, cap_w, cap_h);
        if target_w != self.config.width || target_h != self.config.height {
            self.reconfigure_preserving_cap(target_w, target_h)?;
        }

        let same_device = self
            .d3d11
            .as_ref()
            .is_some_and(|ctx| texture_belongs_to_device(texture, &ctx.device));

        if self.supports_vram_input() && same_device {
            match self.try_prepare_vram_surface(texture, &desc) {
                Ok(Some(vram_tex)) => {
                    let (timestamp_100ns, duration_100ns) = self.peek_next_sample_timing();
                    match create_dxgi_surface_sample(&vram_tex, timestamp_100ns, duration_100ns) {
                        Ok(sample) => {
                            let had_keyframe_req = self.force_next_keyframe;
                            self.apply_pending_keyframe_request();
                            match self.feed_input_sample(&sample) {
                                Ok(()) => {
                                    self.next_sample_time_100ns =
                                        self.next_sample_time_100ns.saturating_add(duration_100ns);
                                    return self.finish_encoded_frame(started, out);
                                }
                                Err(err) => {
                                    warn!(
                                        "硬件 MFT 拒绝 DXGI 显存输入样本，本会话自动回退至 CPU SIMD 路径：{err}"
                                    );
                                    self.force_next_keyframe |= had_keyframe_req;
                                    self.vram_input_disabled = true;
                                }
                            }
                        }
                        Err(err) => {
                            warn!("封装 DXGI 显存样本失败，回退至 CPU SIMD 路径：{err}");
                            self.vram_input_disabled = true;
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(
                        "D3D11VideoProcessor 显存色彩/缩放转换失败，透明回退至 CPU SIMD 路径：{err}"
                    );
                    self.vp_converter = None;
                    self.vp_scaler = None;
                }
            }
        }

        let captured = readback_texture_to_captured_frame(
            texture,
            0,
            capture_timestamp_us,
            &self.fallback_pool,
        )?;
        let res = self.encode(&captured, out);
        self.fallback_pool.recycle(captured.data);
        res
    }

    /// 在同设备 VRAM 内准备与编码器协商分辨率和格式一致的 GPU 纹理；超限时经 `D3D11VideoProcessor` 硬件缩降。
    pub(crate) fn try_prepare_vram_surface(
        &mut self,
        texture: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<Option<ID3D11Texture2D>, AppError> {
        let target_w = self.config.width;
        let target_h = self.config.height;
        let target_fmt = self.negotiated.dxgi_format;
        let needs_scale = desc.Width != target_w || desc.Height != target_h;
        if !needs_scale && desc.Format == target_fmt {
            return Ok(Some(texture.clone()));
        }

        let is_bgra = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
        let is_yuv = desc.Format == DXGI_FORMAT_NV12 || desc.Format == DXGI_FORMAT_P010;
        if target_fmt != DXGI_FORMAT_NV12 && target_fmt != DXGI_FORMAT_P010 {
            return Ok(None);
        }

        if needs_scale {
            if !is_bgra && !is_yuv {
                return Ok(None);
            }
            let scale_spec = VideoScaleSpec {
                input_width: desc.Width,
                input_height: desc.Height,
                input_is_rgb: is_bgra,
                output_width: target_w,
                output_height: target_h,
                output_format: target_fmt,
            };
            let needs_rebuild = match &self.vp_scaler {
                Some(vp) => !vp.matches(scale_spec),
                None => true,
            };
            if needs_rebuild {
                let d3d = self
                    .d3d11
                    .as_ref()
                    .ok_or_else(|| AppError::Media("缺少编码器 D3D11 上下文".to_owned()))?;
                self.vp_scaler = Some(D3d11VideoScalingConverter::new(
                    d3d.device.clone(),
                    &d3d.context,
                    scale_spec,
                )?);
            }
            let scaler = self
                .vp_scaler
                .as_mut()
                .ok_or_else(|| AppError::Media("VideoProcessor 缩放器初始化异常".to_owned()))?;
            let scaled_tex = scaler.scale_and_convert(texture)?;
            return Ok(Some(scaled_tex));
        }

        if !is_bgra {
            return Ok(None);
        }
        let needs_rebuild = match &self.vp_converter {
            Some(vp) => !vp.matches(desc.Width, desc.Height, target_fmt),
            None => true,
        };
        if needs_rebuild {
            let d3d = self
                .d3d11
                .as_ref()
                .ok_or_else(|| AppError::Media("缺少编码器 D3D11 上下文".to_owned()))?;
            self.vp_converter = Some(D3d11VideoColorConverter::new(
                d3d.device.clone(),
                &d3d.context,
                desc.Width,
                desc.Height,
                target_fmt,
            )?);
        }
        let vp = self
            .vp_converter
            .as_mut()
            .ok_or_else(|| AppError::Media("VideoProcessor 初始化状态异常".to_owned()))?;
        let yuv_tex = vp.convert_bgra_to_yuv(texture)?;
        Ok(Some(yuv_tex))
    }
}

impl VideoEncoder for MfHardwareEncoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        let same_pipeline = self.config.width == cfg.width
            && self.config.height == cfg.height
            && self.config.chroma == cfg.chroma
            && self.config.color_depth == cfg.color_depth;
        if same_pipeline {
            if let Some(api) = &self.codec_api {
                let bps = cfg
                    .bitrate_kbps
                    .saturating_mul(1000)
                    .clamp(256_000, 500_000_000);
                let max_bps = bps.saturating_add(bps / 2).clamp(bps, 600_000_000);
                let vbv_bytes = ((bps / 8) / 2).clamp(65_536, 16_000_000);
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMeanBitRate, bps);
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMaxBitRate, max_bps);
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonBufferSize, vbv_bytes);
            }
            self.config = cfg.clone();
            return Ok(());
        }
        self.rebuild_with_config(cfg.clone())
    }

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        if self.h264_profile_hint == hint {
            return;
        }
        self.h264_profile_hint = hint;
        if self.codec == VideoCodecKind::H264
            && let Err(err) = self.rebuild_with_config(self.config.clone())
        {
            warn!(
                ?hint,
                "切换 MF H.264 档次提示失败，维持现有硬件编码会话：{err}"
            );
        }
    }

    fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let started = Instant::now();
        let (cap_w, cap_h) = self.effective_resolution_cap(frame.width, frame.height);
        let (target_w, target_h) = clamp_encode_dimensions(frame.width, frame.height, cap_w, cap_h);
        if target_w != self.config.width || target_h != self.config.height {
            self.reconfigure_preserving_cap(target_w, target_h)?;
        }

        let (timestamp_100ns, duration_100ns) = self.peek_next_sample_timing();
        let sample = if frame.width != target_w || frame.height != target_h {
            let mut scaled = downscale_captured_frame_into(
                frame,
                target_w,
                target_h,
                &mut self.scaled_cpu_scratch,
            )?;
            let bytes = prepare_cpu_input_bytes(
                &scaled,
                self.negotiated,
                &mut self.nv12_scratch,
                &mut self.alt_format_scratch,
            )?;
            let sample = create_memory_sample(bytes, timestamp_100ns, duration_100ns)?;
            self.scaled_cpu_scratch = std::mem::take(&mut scaled.data);
            sample
        } else {
            let bytes = prepare_cpu_input_bytes(
                frame,
                self.negotiated,
                &mut self.nv12_scratch,
                &mut self.alt_format_scratch,
            )?;
            create_memory_sample(bytes, timestamp_100ns, duration_100ns)?
        };
        self.apply_pending_keyframe_request();
        self.feed_input_sample(&sample)?;
        self.next_sample_time_100ns = self.next_sample_time_100ns.saturating_add(duration_100ns);
        self.finish_encoded_frame(started, out)
    }
}
