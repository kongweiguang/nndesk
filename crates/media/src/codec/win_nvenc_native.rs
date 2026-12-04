//! Windows 原生 NVIDIA NVENC DirectX 11 超低延迟零拷贝视频编码器：
//! 通过运行时动态加载 `nvEncodeAPI64.dll` 直接绑定 `ID3D11Texture2D`，配置低延迟零 B 帧模式，
//! 真正解锁 **YUV 4:4:4（AYUV + HLSL 着色器）** 锐利文字与 **10-bit HDR（P010）** 硬件编码，
//! 并在流中途分辨率/DPI 变化时复用同一 NVIDIA `ID3D11Device` 平滑热重建且强制输出新鲜 IDR。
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
use tracing::{debug, warn};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView,
            ID3D11Texture2D,
        },
        Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
    },
    core::Interface,
};

use crate::{
    codec::{
        annex_b::ParameterSetCache,
        probe::CodecBackendKind,
        win_d3d11_shader::D3d11Yuv444ShaderConverter,
        win_d3d11_vp::D3d11VideoColorConverter,
        win_mf_tuning::{D3d11VideoScalingConverter, NegotiatedInputFormat},
        win_nvenc_config::{
            NvencBuildSpec, NvencSessionHandle, build_nvenc_configs, compute_rate_control_budget,
            create_nvidia_d3d11_device, create_registered_input_texture, negotiate_nvenc_format,
            open_nvenc_session, query_encode_cap, session_supports_codec_guid,
        },
        win_nvenc_ffi::{
            NV_ENC_CAPS_HEIGHT_MAX, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE, NV_ENC_CAPS_SUPPORT_CABAC,
            NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE,
            NV_ENC_CAPS_WIDTH_MAX, NV_ENC_CODEC_H264_GUID, NV_ENC_CODEC_HEVC_GUID,
            NV_ENC_CREATE_BITSTREAM_BUFFER_VER, NV_ENC_INPUT_IMAGE,
            NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX, NV_ENC_RECONFIGURE_PARAMS_VER,
            NV_ENC_REGISTER_RESOURCE_VER, NV_ENC_SUCCESS, NvEncBuf, NvEncodeApi, load_nvenc_api,
            nvenc_err,
        },
    },
    frame_pool::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool},
};

pub use crate::codec::win_nvenc_config::{
    NativeNvencCapabilities, probe_native_nvenc_capabilities,
};

/// Windows 原生 NVIDIA NVENC DirectX 11 超低延迟硬件编码器。
/// 字段顺序严格保证 NVENC 会话与 GPU 转换/缩放器先于 `context` 与 `device` 析构。
pub struct NvencNativeEncoder {
    pub(crate) handle: NvencSessionHandle,
    pub(crate) ayuv_shader: Option<D3d11Yuv444ShaderConverter>,
    pub(crate) vp_converter: Option<D3d11VideoColorConverter>,
    pub(crate) vp_scaler: Option<D3d11VideoScalingConverter>,
    pub(crate) registered_tex: ID3D11Texture2D,
    pub(crate) registered_ayuv_rtv: Option<ID3D11RenderTargetView>,
    pub(crate) upload_bgra_tex: Option<ID3D11Texture2D>,
    pub(crate) context: ID3D11DeviceContext,
    pub(crate) device: ID3D11Device,
    pub(crate) codec: VideoCodecKind,
    pub(crate) config: EncoderConfig,
    pub(crate) max_hw_width: u32,
    pub(crate) max_hw_height: u32,
    pub(crate) h264_profile_hint: H264ProfileHint,
    pub(crate) negotiated: NegotiatedInputFormat,
    pub(crate) nv_buffer_format: u32,
    pub(crate) enc_cfg: NvEncBuf<3584>,
    pub(crate) init_params: NvEncBuf<1808>,
    pub(crate) caps_custom_vbv: bool,
    pub(crate) force_next_keyframe: bool,
    pub(crate) frame_index: u64,
    pub(crate) param_cache: ParameterSetCache,
    pub(crate) cpu_bgra_scratch: Vec<u8>,
    pub(crate) scaled_cpu_scratch: Vec<u8>,
    pub(crate) fallback_pool: FrameBufferPool,
}

// SAFETY: `NvencNativeEncoder` 仅由单一编码线程独占访问，底层 D3D11 设备已启用多线程保护。
unsafe impl Send for NvencNativeEncoder {}

impl NvencNativeEncoder {
    /// 在本机 NVIDIA GPU 上初始化原生 NVENC DirectX 11 编码器（支持 NV12 / P010 / 真 4:4:4 AYUV）。
    pub fn new(codec: VideoCodecKind, config: EncoderConfig) -> Result<Self, AppError> {
        Self::new_with_profile_hint(codec, config, H264ProfileHint::High)
    }

    /// 以指定 `H264ProfileHint` 初始化原生 NVENC DirectX 11 编码器；
    /// 当对端声明 `ConstrainedBaseline` 时自动切换 Baseline + CAVLC 零 8x8 DCT 配置，兼容 OpenH264 软解。
    pub fn new_with_profile_hint(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
    ) -> Result<Self, AppError> {
        let api = load_nvenc_api()?;
        let (device, context) = create_nvidia_d3d11_device()?;
        Self::new_with_device(api, codec, config, h264_profile_hint, device, context)
    }

    /// 返回当前生效的 H.264 编码档次提示。
    pub fn h264_profile_hint(&self) -> H264ProfileHint {
        self.h264_profile_hint
    }

    /// 返回绑定到当前原生 NVENC 会话的 NVIDIA `ID3D11Device`（供同设备 DXGI 采集共享零拷贝）。
    pub fn d3d11_device(&self) -> &ID3D11Device {
        &self.device
    }

    /// 返回固定后端标识 `CodecBackendKind::NvencNative`。
    pub fn backend(&self) -> CodecBackendKind {
        CodecBackendKind::NvencNative
    }

    /// 返回当前编码器最终协商落地的输入表面格式、色深与色度元信息。
    pub fn negotiated_format(&self) -> NegotiatedInputFormat {
        self.negotiated
    }

    /// 返回当前编码器友好名称。
    pub fn friendly_name(&self) -> &'static str {
        match self.codec {
            VideoCodecKind::H264 => "NVIDIA Native NVENC H.264 (D3D11)",
            VideoCodecKind::Hevc => "NVIDIA Native NVENC HEVC (D3D11)",
            VideoCodecKind::Av1 => "NVIDIA Native NVENC AV1 (D3D11)",
        }
    }

    /// 确保存在用于 CPU `CapturedFrame` 上传的同尺寸默认 BGRA8 显存纹理。
    pub(crate) fn ensure_upload_bgra_texture(&mut self) -> Result<ID3D11Texture2D, AppError> {
        if let Some(tex) = &self.upload_bgra_tex {
            return Ok(tex.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.config.width,
            Height: self.config.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut created = None;
        // SAFETY: 在所属 NVIDIA 设备创建标准 BGRA8 默认纹理用于 `UpdateSubresource`。
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut created))
                .map_err(|err| AppError::Media(format!("创建 NVENC CPU 上传纹理失败：{err}")))?;
        }
        let tex = created.ok_or_else(|| AppError::Media("创建上传纹理返回空句柄".to_owned()))?;
        self.upload_bgra_tex = Some(tex.clone());
        Ok(tex)
    }

    /// 在已有 NVIDIA D3D11 设备上打开 NVENC 会话、协商格式、配置超低延迟参数并注册显存表面。
    pub(crate) fn new_with_device(
        api: &'static NvEncodeApi,
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
    ) -> Result<Self, AppError> {
        let encode_guid = match codec {
            VideoCodecKind::H264 => NV_ENC_CODEC_H264_GUID,
            VideoCodecKind::Hevc => NV_ENC_CODEC_HEVC_GUID,
            VideoCodecKind::Av1 => {
                return Err(AppError::Media(
                    "原生 NVENC 管线当前聚焦 H.264 / HEVC".to_owned(),
                ));
            }
        };
        if config.width == 0
            || config.height == 0
            || !config.width.is_multiple_of(2)
            || !config.height.is_multiple_of(2)
        {
            return Err(AppError::Media(format!(
                "原生 NVENC 要求正偶数分辨率，实际 {}x{}",
                config.width, config.height
            )));
        }

        let session = open_nvenc_session(api, &device)?;
        let mut handle = NvencSessionHandle::new(api, session);
        if !session_supports_codec_guid(api, session, encode_guid)? {
            return Err(AppError::Media(format!(
                "当前 NVIDIA GPU 不支持 {codec:?} 原生编码"
            )));
        }

        let max_w = query_encode_cap(api, session, encode_guid, NV_ENC_CAPS_WIDTH_MAX) as u32;
        let max_h = query_encode_cap(api, session, encode_guid, NV_ENC_CAPS_HEIGHT_MAX) as u32;
        if (max_w > 0 && config.width > max_w) || (max_h > 0 && config.height > max_h) {
            return Err(AppError::Media(format!(
                "请求分辨率 {}x{} 超出 NVENC 上限 {}x{}",
                config.width, config.height, max_w, max_h
            )));
        }
        let max_hw_width = if max_w > 0 { max_w & !1 } else { 4096 };
        let max_hw_height = if max_h > 0 { max_h & !1 } else { 4096 };

        let caps_444 =
            query_encode_cap(api, session, encode_guid, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE) != 0;
        let caps_10bit =
            query_encode_cap(api, session, encode_guid, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE) != 0;
        let caps_cabac =
            query_encode_cap(api, session, encode_guid, NV_ENC_CAPS_SUPPORT_CABAC) != 0;
        let caps_custom_vbv = query_encode_cap(
            api,
            session,
            encode_guid,
            NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE,
        ) != 0;

        let (negotiated, nv_buffer_format) =
            negotiate_nvenc_format(codec, &config, h264_profile_hint, caps_444, caps_10bit);
        let spec = NvencBuildSpec {
            codec,
            encode_guid,
            cfg: &config,
            negotiated,
            h264_profile_hint,
            caps_cabac,
            caps_custom_vbv,
        };
        let (enc_cfg, mut init_params) = build_nvenc_configs(api, session, &spec)?;
        init_params.write_ptr(88, enc_cfg.as_ptr());

        // SAFETY: `init_params` 与 `enc_cfg` 版本、尺寸与对齐均严格符合 NVENC v12.0 ABI。
        let init_status = unsafe { (api.initialize_encoder)(session, init_params.as_mut_ptr()) };
        if init_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(
                api,
                session,
                "nvEncInitializeEncoder",
                init_status,
            ));
        }

        let mut bs_req = NvEncBuf::<776>::with_version(NV_ENC_CREATE_BITSTREAM_BUFFER_VER);
        // SAFETY: 调用 `nvEncCreateBitstreamBuffer` 分配 GPU 编码输出缓冲。
        let bs_status = unsafe { (api.create_bitstream_buffer)(session, bs_req.as_mut_ptr()) };
        if bs_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(
                api,
                session,
                "nvEncCreateBitstreamBuffer",
                bs_status,
            ));
        }
        handle.bitstream = bs_req.read_ptr(16);

        let (registered_tex, registered_ayuv_rtv) = create_registered_input_texture(
            &device,
            config.width,
            config.height,
            negotiated.dxgi_format,
        )?;
        let mut reg = NvEncBuf::<1536>::with_version(NV_ENC_REGISTER_RESOURCE_VER);
        reg.write_u32(4, NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX);
        reg.write_u32(8, config.width);
        reg.write_u32(12, config.height);
        reg.write_ptr(24, registered_tex.as_raw());
        reg.write_u32(40, nv_buffer_format);
        reg.write_u32(44, NV_ENC_INPUT_IMAGE);
        // SAFETY: 注册同设备 D3D11 纹理至 NVENC 会话，由 `NvencSessionHandle::drop` 保证反注册。
        let reg_status = unsafe { (api.register_resource)(session, reg.as_mut_ptr()) };
        if reg_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(api, session, "nvEncRegisterResource", reg_status));
        }
        handle.registered_resource = reg.read_ptr(32);

        debug!(
            ?codec,
            width = config.width,
            height = config.height,
            max_hw_width,
            max_hw_height,
            negotiated = ?negotiated,
            "原生 NVENC DirectX 11 超低延迟硬件编码器初始化完成"
        );

        Ok(Self {
            handle,
            ayuv_shader: None,
            vp_converter: None,
            vp_scaler: None,
            registered_tex,
            registered_ayuv_rtv,
            upload_bgra_tex: None,
            context,
            device,
            codec,
            config,
            max_hw_width,
            max_hw_height,
            h264_profile_hint,
            negotiated,
            nv_buffer_format,
            enc_cfg,
            init_params,
            caps_custom_vbv,
            force_next_keyframe: true,
            frame_index: 0,
            param_cache: ParameterSetCache::new(),
            cpu_bgra_scratch: Vec::new(),
            scaled_cpu_scratch: Vec::new(),
            fallback_pool: FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES),
        })
    }
}

impl VideoEncoder for NvencNativeEncoder {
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
            let (mean_bps, max_bps, vbv_bits) = compute_rate_control_budget(cfg);
            let fps = u32::from(cfg.target_fps.clamp(1, 240));
            self.enc_cfg.write_u32(60, mean_bps);
            self.enc_cfg.write_u32(64, max_bps);
            if self.caps_custom_vbv {
                self.enc_cfg.write_u32(68, vbv_bits);
                self.enc_cfg.write_u32(72, vbv_bits);
            }
            self.init_params.write_u32(52, fps);
            self.init_params.write_ptr(88, self.enc_cfg.as_ptr());

            let mut reconf = NvEncBuf::<1824>::with_version(NV_ENC_RECONFIGURE_PARAMS_VER);
            reconf.as_bytes_mut()[8..8 + 1808].copy_from_slice(self.init_params.as_bytes());
            reconf.update_bits_u32(1816, 0x3, 0x0);
            // SAFETY: 热更新当前活跃 NVENC 会话码率与帧率参数（零重建 D3D11 设备）。
            let mut status = unsafe {
                (self.handle.api.reconfigure_encoder)(self.handle.session, reconf.as_mut_ptr())
            };
            if status != NV_ENC_SUCCESS {
                debug!(
                    status,
                    bitrate_kbps = cfg.bitrate_kbps,
                    target_fps = cfg.target_fps,
                    "NVENC 无重置热重配被驱动拒绝，自动以 resetEncoder+forceIDR 兜底生效"
                );
                reconf.update_bits_u32(1816, 0x3, 0x3);
                // SAFETY: 与上方相同已验证缓冲区，仅置位 resetEncoder/forceIDR 重试。
                status = unsafe {
                    (self.handle.api.reconfigure_encoder)(self.handle.session, reconf.as_mut_ptr())
                };
            }
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(
                    self.handle.api,
                    self.handle.session,
                    "nvEncReconfigureEncoder",
                    status,
                ));
            }
            self.config = cfg.clone();
            return Ok(());
        }

        // 分辨率/色度/位深变化时优先在现有 NVIDIA D3D11Device 上平滑重建 NVENC 会话，
        // 避免更换 ID3D11Device 指针打断共享设备的 DXGI Desktop Duplication 会话。
        let api = self.handle.api;
        let reused_device = self.device.clone();
        let reused_context = self.context.clone();
        let hint = self.h264_profile_hint;
        let preserved_index = self.frame_index;
        let mut aligned = cfg.clone();
        aligned.width = (aligned.width & !1).max(2).min(self.max_hw_width);
        aligned.height = (aligned.height & !1).max(2).min(self.max_hw_height);
        let mut rebuilt = Self::new_with_device(
            api,
            self.codec,
            aligned.clone(),
            hint,
            reused_device,
            reused_context,
        )
        .or_else(|_| Self::new_with_profile_hint(self.codec, aligned, hint))?;
        rebuilt.frame_index = preserved_index;
        rebuilt.force_next_keyframe = true;
        *self = rebuilt;
        Ok(())
    }

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        if self.h264_profile_hint == hint {
            return;
        }
        self.h264_profile_hint = hint;
        if self.codec == VideoCodecKind::H264 {
            match Self::new_with_profile_hint(self.codec, self.config.clone(), hint) {
                Ok(rebuilt) => *self = rebuilt,
                Err(err) => {
                    warn!(
                        ?hint,
                        "切换原生 NVENC H.264 档次提示失败，保持现有会话：{err}"
                    );
                }
            }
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
        self.encode_cpu_frame_internal(frame, started, out)
    }
}

/// 严格校验 CPU BGRA8 输入帧的行步长与缓冲字节长度，杜绝 `UpdateSubresource` 越界内存读 UB。
pub(crate) fn validate_bgra_input_bounds(
    width: u32,
    height: u32,
    stride: u32,
    bytes: &[u8],
) -> Result<(), AppError> {
    if width == 0 || height == 0 {
        return Err(AppError::Media(format!(
            "BGRA8 输入帧尺寸非法：{width}x{height}"
        )));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("BGRA8 行字节数计算溢出".to_owned()))?;
    let stride_usize = stride as usize;
    if stride_usize < row_bytes {
        return Err(AppError::Media(format!(
            "BGRA8 输入帧 stride ({stride}) 小于最小行宽 ({row_bytes})"
        )));
    }
    let required_bytes = (height as usize)
        .saturating_sub(1)
        .checked_mul(stride_usize)
        .and_then(|v| v.checked_add(row_bytes))
        .ok_or_else(|| AppError::Media("BGRA8 总字节数计算溢出".to_owned()))?;
    if bytes.len() < required_bytes {
        return Err(AppError::Media(format!(
            "BGRA8 输入帧缓冲长度不足：actual={}, required={required_bytes} ({width}x{height}, stride={stride})",
            bytes.len()
        )));
    }
    Ok(())
}
