//! Windows 原生 Media Foundation 硬件低延迟视频编码器（H.264 / HEVC）：
//! 支持同步与异步硬件 MFT（NVENC / AMF / QSV）、显存零拷贝 `ID3D11Texture2D` → `ID3D11VideoProcessor`
//! → `MFCreateDXGISurfaceBuffer` 直通编码与跨设备自动 SIMD 回退、4:4:4 / 10-bit 协商降级、
//! 零 B 帧低延迟调优、即时强制 IDR、动态改码率及参数集随 IDR 输出。
//!
//! @author kongweiguang

use std::{
    mem::ManuallyDrop,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use tracing::{debug, warn};
use windows::{
    Win32::{
        Graphics::{
            Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D},
            Dxgi::Common::{
                DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_NV12,
                DXGI_FORMAT_P010,
            },
        },
        Media::MediaFoundation::{
            CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
            CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI,
            IMFActivate, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
            MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
            MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
        },
    },
    core::Interface,
};

use crate::{
    codec::{
        annex_b::ParameterSetCache,
        probe::CodecBackendKind,
        win_d3d11_vp::{
            D3d11VideoColorConverter, create_dxgi_surface_sample,
            readback_texture_to_captured_frame, texture_belongs_to_device,
        },
        win_mf_common::{
            ActivatedMftGuard, AsyncMftEvents, MfRuntimeGuard, allocate_output_sample,
            create_memory_sample, find_hardware_mfts, query_output_stream_requirements,
            read_encoded_sample_into_vec, unlock_and_query_async,
        },
        win_mf_d3d::{MfD3d11Context, codec_api_set_u32, try_attach_d3d11_manager},
        win_mf_tuning::{
            D3d11VideoScalingConverter, NegotiatedInputFormat, VideoScaleSpec,
            apply_low_latency_codec_api_with_hint, clamp_encode_dimensions,
            configure_encoder_types_with_hint, downscale_captured_frame_into,
            prepare_cpu_input_bytes, renegotiate_encoder_output_type,
        },
    },
    frame_pool::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool},
};

/// 单帧异步硬件编码输入/输出事件等待超时（毫秒），杜绝驱动异常引起无限阻塞。
const ASYNC_ENCODE_EVENT_TIMEOUT_MS: u64 = 400;

/// Windows Media Foundation 硬件视频编码器（支持 NVENC / AMF / QSV 的 H.264 与 HEVC）。
/// 字段声明顺序严格保证析构时先释放事件生成器/VideoProcessor/编解码器/MFT，再释放 D3D11 设备，最后执行 `MFShutdown`。
pub struct MfHardwareEncoder {
    events: AsyncMftEvents,
    vp_converter: Option<D3d11VideoColorConverter>,
    vp_scaler: Option<D3d11VideoScalingConverter>,
    codec_api: Option<ICodecAPI>,
    transform: IMFTransform,
    activate: IMFActivate,
    d3d11: Option<MfD3d11Context>,
    codec: VideoCodecKind,
    backend: CodecBackendKind,
    friendly_name: String,
    config: EncoderConfig,
    h264_profile_hint: H264ProfileHint,
    max_width: u32,
    max_height: u32,
    negotiated: NegotiatedInputFormat,
    vram_input_disabled: bool,
    provides_output_samples: bool,
    output_sample_size: u32,
    nv12_scratch: Vec<u8>,
    alt_format_scratch: Vec<u8>,
    scaled_cpu_scratch: Vec<u8>,
    fallback_pool: FrameBufferPool,
    force_next_keyframe: bool,
    /// 单调递增的下一帧媒体时间戳（100ns 单位），避免 ABR 变帧率时乘法倒流扰乱编码器 VBV 码控。
    next_sample_time_100ns: i64,
    param_cache: ParameterSetCache,
    _runtime: MfRuntimeGuard,
}

// SAFETY: `MfHardwareEncoder` 仅由单一编码线程独占持有并在多线程 COM 套间初始化。
unsafe impl Send for MfHardwareEncoder {}

impl MfHardwareEncoder {
    /// 按优先顺序尝试激活本机最高分硬件 MFT 编码器并完成超低延迟与格式协商配置。
    pub fn new(codec: VideoCodecKind, config: EncoderConfig) -> Result<Self, AppError> {
        Self::new_with_profile_hint(codec, config, H264ProfileHint::High)
    }

    /// 以指定 `H264ProfileHint` 激活硬件 MFT 编码器（对端为 OpenH264 软解时使用 `ConstrainedBaseline` 避开 8x8 DCT/CABAC）。
    pub fn new_with_profile_hint(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
    ) -> Result<Self, AppError> {
        let _probe_rt = MfRuntimeGuard::acquire()?;
        let candidates = find_hardware_mfts(codec, true)?;
        if candidates.is_empty() {
            return Err(AppError::Media(format!(
                "本机未检测到支持 {codec:?} 的 Media Foundation 硬件编码器"
            )));
        }

        let mut last_error = String::new();
        for cand in candidates {
            match Self::activate_candidate(
                cand.activate,
                codec,
                cand.descriptor.backend,
                cand.descriptor.friendly_name,
                config.clone(),
                h264_profile_hint,
            ) {
                Ok(encoder) => return Ok(encoder),
                Err(err) => {
                    warn!("尝试激活硬件编码器候选失败：{err}");
                    last_error = err.to_string();
                }
            }
        }
        Err(AppError::Media(format!(
            "所有 {codec:?} 硬件编码器候选均初始化失败：{last_error}"
        )))
    }

    /// 返回当前生效的 H.264 档次提示。
    pub fn h264_profile_hint(&self) -> H264ProfileHint {
        self.h264_profile_hint
    }

    /// 返回当前协商编码分辨率上限 `(max_width, max_height)`。
    pub fn resolution_cap(&self) -> (u32, u32) {
        (self.max_width, self.max_height)
    }

    /// 显式更新协商分辨率上限，确保后续超出该上限的采集帧自动按比例缩放而不强推原尺寸。
    pub fn set_resolution_cap(&mut self, max_width: u32, max_height: u32) {
        self.max_width = max_width.max(2) & !1;
        self.max_height = max_height.max(2) & !1;
    }

    /// 返回当前激活硬件编码器所属厂商后端类型。
    pub fn backend(&self) -> CodecBackendKind {
        self.backend
    }

    /// 返回当前硬件 MFT 友好名称。
    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    /// 返回绑定到当前硬件 MFT 的 `ID3D11Device`，供同设备 DXGI 采集器实现纯 VRAM 零拷贝直通。
    pub fn d3d11_device(&self) -> Option<&ID3D11Device> {
        self.d3d11.as_ref().map(|ctx| &ctx.device)
    }

    /// 判断当前硬件编码器是否处于可接受同设备 VRAM 纹理零拷贝输入的状态。
    pub fn supports_vram_input(&self) -> bool {
        self.d3d11.is_some()
            && !self.vram_input_disabled
            && matches!(
                self.negotiated.dxgi_format,
                DXGI_FORMAT_NV12 | DXGI_FORMAT_P010
            )
    }

    /// 返回当前硬件编码器最终协商落地的输入表面格式、色深与色度采样信息。
    pub fn negotiated_format(&self) -> NegotiatedInputFormat {
        self.negotiated
    }

    /// 直接接收 GPU `ID3D11Texture2D`（BGRA8 / NV12 / P010）执行纯 VRAM 零 CPU 拷贝编码；
    /// 若纹理位于跨适配器/不同设备、驱动不支持 DXGI 样本输入或格式需 CPU 打包，则透明回退至 SIMD 路径，绝不黑屏或报错中断。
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

        let (target_w, target_h) =
            clamp_encode_dimensions(desc.Width, desc.Height, self.max_width, self.max_height);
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

    /// 尝试在同设备 VRAM 内准备好与编码器协商分辨率和格式一致的 GPU 纹理；超限时经 `D3D11VideoProcessor` 硬件缩降至协商上限。
    fn try_prepare_vram_surface(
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

    /// 仅针对实际输入目标尺寸重建底层 MFT，严格保留当前会话协商分辨率上限与 H.264 档次提示。
    fn reconfigure_preserving_cap(&mut self, target_w: u32, target_h: u32) -> Result<(), AppError> {
        let cap_w = self.max_width;
        let cap_h = self.max_height;
        let hint = self.h264_profile_hint;
        let mut next_cfg = self.config.clone();
        next_cfg.width = target_w;
        next_cfg.height = target_h;
        let mut rebuilt = Self::new_with_profile_hint(self.codec, next_cfg, hint)?;
        rebuilt.max_width = cap_w;
        rebuilt.max_height = cap_h;
        *self = rebuilt;
        Ok(())
    }

    /// 激活单个候选 `IMFActivate`，配置低延迟输出/输入媒体类型并启动流式会话（失败自动释放硬件槽位）。
    fn activate_candidate(
        activate: IMFActivate,
        codec: VideoCodecKind,
        backend: CodecBackendKind,
        friendly_name: String,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
    ) -> Result<Self, AppError> {
        let runtime = MfRuntimeGuard::acquire()?;
        // SAFETY: 激活 COM 硬件 MFT，并立即交由 `ActivatedMftGuard` 保护防止中途失败泄漏。
        let transform: IMFTransform = unsafe {
            activate.ActivateObject().map_err(|err| {
                AppError::Media(format!("ActivateObject({friendly_name}) 失败：{err}"))
            })?
        };
        let guard = ActivatedMftGuard::new(activate);

        let is_async = unlock_and_query_async(&transform)?;
        let d3d11 = try_attach_d3d11_manager(&transform, backend);
        let codec_api = transform.cast::<ICodecAPI>().ok();

        if let Some(api) = &codec_api {
            apply_low_latency_codec_api_with_hint(
                api,
                codec,
                &config,
                NegotiatedInputFormat::nv12(),
                h264_profile_hint,
            );
        }
        let negotiated =
            configure_encoder_types_with_hint(&transform, codec, &config, h264_profile_hint)?;
        if let Some(api) = &codec_api {
            apply_low_latency_codec_api_with_hint(
                api,
                codec,
                &config,
                negotiated,
                h264_profile_hint,
            );
        }

        let (provides_output_samples, output_sample_size) =
            query_output_stream_requirements(&transform)?;
        let events = AsyncMftEvents::new(&transform, is_async)?;

        // SAFETY: 通知 MFT 预分配内部资源并启动流。
        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        debug!(
            ?codec,
            ?backend,
            ?h264_profile_hint,
            name = %friendly_name,
            is_async,
            d3d11 = d3d11.is_some(),
            negotiated = ?negotiated,
            "MF 硬件编码器启动完成"
        );

        let max_width = config.width.max(2) & !1;
        let max_height = config.height.max(2) & !1;
        Ok(Self {
            events,
            vp_converter: None,
            vp_scaler: None,
            codec_api,
            transform,
            activate: guard.into_inner(),
            d3d11,
            codec,
            backend,
            friendly_name,
            config,
            h264_profile_hint,
            max_width,
            max_height,
            negotiated,
            vram_input_disabled: false,
            provides_output_samples,
            output_sample_size,
            nv12_scratch: Vec::new(),
            alt_format_scratch: Vec::new(),
            scaled_cpu_scratch: Vec::new(),
            fallback_pool: FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES),
            force_next_keyframe: true,
            next_sample_time_100ns: 0,
            param_cache: ParameterSetCache::new(),
            _runtime: runtime,
        })
    }

    /// 预览下一帧单调递增时间戳与当前目标帧率对应的帧时长（100ns 单位）。
    fn peek_next_sample_timing(&self) -> (i64, i64) {
        let fps = u64::from(self.config.target_fps.max(1));
        let duration_100ns = (10_000_000 / fps) as i64;
        (self.next_sample_time_100ns, duration_100ns)
    }

    /// 若挂起强制 IDR 请求，在投喂前通过 `CODECAPI_AVEncVideoForceKeyFrame` 下发并清零标记。
    fn apply_pending_keyframe_request(&mut self) {
        if self.force_next_keyframe {
            if let Some(api) = &self.codec_api {
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }
            self.force_next_keyframe = false;
        }
    }

    /// 拉取硬件输出比特流、补全 IDR 参数集并封装 `EncodedPacketMeta`。
    fn finish_encoded_frame(
        &mut self,
        started: Instant,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let (produced, clean_point) = self.pull_encoded_output(out)?;
        let summary = if produced {
            let s = self.param_cache.inspect_and_update(self.codec, out);
            self.param_cache
                .ensure_parameter_sets_on_idr(self.codec, s, out);
            s
        } else {
            Default::default()
        };
        let is_keyframe = clean_point || summary.has_idr;

        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            is_hdr10: self.negotiated.is_hdr10(),
            is_chroma_444: self.negotiated.is_chroma_444(),
        })
    }

    /// 推送单个 `IMFSample`（显存 DXGI 样本或系统内存样本）进入硬件编码器；
    /// 仅在 `ProcessInput` 成功后才消耗异步 `need_input` 令牌，确保显存样本被拒后无缝回退不死锁。
    fn feed_input_sample(&mut self, sample: &IMFSample) -> Result<(), AppError> {
        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_ENCODE_EVENT_TIMEOUT_MS);
            while self.events.need_input == 0 {
                if !self.events.wait_for_event_until(deadline)? {
                    break;
                }
            }
            if self.events.need_input == 0 {
                return Err(AppError::Timeout(
                    "异步硬件编码器未在有界时间内发出 METransformNeedInput".to_owned(),
                ));
            }
        }

        // SAFETY: `sample` 含完整帧数据（DXGI 显存表面或内存缓冲），提交到输入流 0。
        let res = unsafe { self.transform.ProcessInput(0, sample, 0) };
        let accepted = match res {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                let mut discard = Vec::new();
                let _ = self.poll_output_once(&mut discard);
                unsafe { self.transform.ProcessInput(0, sample, 0) }
                    .map_err(|e| AppError::Media(format!("MF 编码器 ProcessInput 失败：{e}")))
            }
            Err(err) => Err(AppError::Media(format!(
                "MF 编码器 ProcessInput 失败：{err}"
            ))),
        };
        if accepted.is_ok() && self.events.is_async() {
            self.events.need_input = self.events.need_input.saturating_sub(1);
        }
        accepted
    }

    /// 拉取硬件编码器输出比特流；自动处理 `MF_E_TRANSFORM_STREAM_CHANGE` 与有界异步 `METransformHaveOutput`。
    fn pull_encoded_output(&mut self, out: &mut Vec<u8>) -> Result<(bool, bool), AppError> {
        out.clear();
        if self.events.is_async() {
            let deadline = Instant::now() + Duration::from_millis(ASYNC_ENCODE_EVENT_TIMEOUT_MS);
            self.events.drain_nonblocking()?;
            while self.events.have_output == 0 {
                if !self.events.wait_for_event_until(deadline)? {
                    break;
                }
            }
            if self.events.have_output == 0 {
                return Ok((false, false));
            }
            self.events.have_output -= 1;
        }
        self.poll_output_once(out)
    }

    /// 执行单次 `ProcessOutput`，遇到 `MF_E_TRANSFORM_STREAM_CHANGE` 时自动刷新输出媒体类型并重试。
    fn poll_output_once(&mut self, out: &mut Vec<u8>) -> Result<(bool, bool), AppError> {
        for _ in 0..3 {
            let preallocated = if self.provides_output_samples {
                None
            } else {
                Some(allocate_output_sample(
                    self.output_sample_size.max(512 * 1024),
                )?)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(preallocated),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: 调用 `ProcessOutput` 后立即将 `ManuallyDrop` 字段移出释放，零 COM 泄漏。
            let res = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) };

            match res {
                Ok(()) => {
                    let Some(out_sample) = sample else {
                        return Ok((false, false));
                    };
                    let clean_point = read_encoded_sample_into_vec(&out_sample, out)?;
                    return Ok((true, clean_point));
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    return Ok((false, false));
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    debug!("MF 硬件编码器触发 STREAM_CHANGE，重新协商输出媒体类型");
                    renegotiate_encoder_output_type(&self.transform)?;
                    let (provides, size) = query_output_stream_requirements(&self.transform)?;
                    self.provides_output_samples = provides;
                    self.output_sample_size = size;
                }
                Err(err) => {
                    return Err(AppError::Media(format!(
                        "MF 硬件编码器 ProcessOutput 失败：{err}"
                    )));
                }
            }
        }
        Ok((false, false))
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
        // 仅分辨率/色度/位深变化时才重建 MFT；ABR 调帧率由采集节奏控制、码率经 ICodecAPI 热更新，避免频繁重建引发 IDR 风暴。
        let same_pipeline = self.config.width == cfg.width
            && self.config.height == cfg.height
            && self.config.chroma == cfg.chroma
            && self.config.color_depth == cfg.color_depth;
        if same_pipeline {
            if let Some(api) = &self.codec_api {
                let bps = cfg
                    .bitrate_kbps
                    .saturating_mul(1000)
                    .clamp(256_000, 200_000_000);
                let max_bps = bps.saturating_add(bps / 2).clamp(bps, 240_000_000);
                let vbv_bytes = ((bps / 8) / 2).clamp(65_536, 4_000_000);
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMeanBitRate, bps);
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMaxBitRate, max_bps);
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonBufferSize, vbv_bytes);
            }
            self.config = cfg.clone();
            return Ok(());
        }
        let rebuilt = Self::new_with_profile_hint(self.codec, cfg.clone(), self.h264_profile_hint)?;
        *self = rebuilt;
        Ok(())
    }

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        if self.h264_profile_hint == hint {
            return;
        }
        self.h264_profile_hint = hint;
        if self.codec == VideoCodecKind::H264 {
            let cap_w = self.max_width;
            let cap_h = self.max_height;
            match Self::new_with_profile_hint(self.codec, self.config.clone(), hint) {
                Ok(mut rebuilt) => {
                    rebuilt.max_width = cap_w;
                    rebuilt.max_height = cap_h;
                    *self = rebuilt;
                }
                Err(err) => {
                    warn!(
                        ?hint,
                        "切换 MF H.264 档次提示失败，维持现有硬件编码会话：{err}"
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
        let (target_w, target_h) =
            clamp_encode_dimensions(frame.width, frame.height, self.max_width, self.max_height);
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
            // 归还缩放暂存缓冲给 `self.scaled_cpu_scratch`，稳态零重复堆分配。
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

impl Drop for MfHardwareEncoder {
    fn drop(&mut self) {
        // SAFETY: 退出前冲刷并关闭激活对象，确保 GPU 硬件编码会话槽位立即归还。
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}
