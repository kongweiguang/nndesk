//! Windows 原生 Media Foundation 硬件低延迟视频编码器（H.264 / HEVC）：
//! - 默认放开硬件真实分辨率上限（4K `3840×2160`），彻底根除建链初始尺寸锁死 1080P 的底层 Bug；
//! - 采集分辨率变化时优先复用同一 `MfD3d11Context`（`ID3D11Device`）平滑热重建 MFT，零中断 DXGI 采集；
//! - 支持 1~500 Mbps 动态码率热调、零 B 帧超低延迟与每个 IDR 自动内联参数集。
//!
//! @author kongweiguang

use std::{
    mem::ManuallyDrop,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{EncodedPacketMeta, EncoderConfig, H264ProfileHint},
};
use nndesk_domain::VideoCodecKind;
use tracing::{debug, warn};
use windows::{
    Win32::{
        Graphics::{
            Direct3D11::ID3D11Device,
            Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_FORMAT_P010},
        },
        Media::MediaFoundation::{
            CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI, IMFActivate, IMFSample, IMFTransform,
            MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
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
        win_d3d11_vp::D3d11VideoColorConverter,
        win_mf_common::{
            ActivatedMftGuard, AsyncMftEvents, MfRuntimeGuard, allocate_output_sample,
            find_hardware_mfts, query_output_stream_requirements, read_encoded_sample_into_vec,
            unlock_and_query_async,
        },
        win_mf_d3d::{MfD3d11Context, codec_api_set_u32, try_attach_or_reuse_d3d11_manager},
        win_mf_tuning::{
            D3d11VideoScalingConverter, NegotiatedInputFormat,
            apply_low_latency_codec_api_with_hint, configure_encoder_types_with_hint,
            renegotiate_encoder_output_type,
        },
    },
    frame_pool::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool},
};

/// 单帧异步硬件编码输入/输出事件等待超时（毫秒），杜绝驱动异常引起无限阻塞。
const ASYNC_ENCODE_EVENT_TIMEOUT_MS: u64 = 400;
/// 硬件编码器默认允许的真实 4K 宽度上限（不再被建链初始 1080P 锁死）。
pub const MF_HARDWARE_DEFAULT_MAX_WIDTH: u32 = 3840;
/// 硬件编码器默认允许的真实 4K 高度上限。
pub const MF_HARDWARE_DEFAULT_MAX_HEIGHT: u32 = 2160;

/// Windows Media Foundation 硬件视频编码器（支持 NVENC / AMF / QSV 的 H.264 与 HEVC）。
/// 字段声明顺序严格保证析构时先释放事件生成器/VideoProcessor/编解码器/MFT，再释放 D3D11 设备，最后执行 `MFShutdown`。
pub struct MfHardwareEncoder {
    pub(crate) events: AsyncMftEvents,
    pub(crate) vp_converter: Option<D3d11VideoColorConverter>,
    pub(crate) vp_scaler: Option<D3d11VideoScalingConverter>,
    pub(crate) codec_api: Option<ICodecAPI>,
    pub(crate) transform: IMFTransform,
    pub(crate) activate: IMFActivate,
    pub(crate) d3d11: Option<MfD3d11Context>,
    pub(crate) codec: VideoCodecKind,
    pub(crate) backend: CodecBackendKind,
    pub(crate) friendly_name: String,
    pub(crate) config: EncoderConfig,
    pub(crate) h264_profile_hint: H264ProfileHint,
    pub(crate) max_width: u32,
    pub(crate) max_height: u32,
    pub(crate) explicit_cap_set: bool,
    pub(crate) negotiated: NegotiatedInputFormat,
    pub(crate) vram_input_disabled: bool,
    pub(crate) provides_output_samples: bool,
    pub(crate) output_sample_size: u32,
    pub(crate) nv12_scratch: Vec<u8>,
    pub(crate) alt_format_scratch: Vec<u8>,
    pub(crate) scaled_cpu_scratch: Vec<u8>,
    pub(crate) fallback_pool: FrameBufferPool,
    pub(crate) force_next_keyframe: bool,
    pub(crate) next_sample_time_100ns: i64,
    pub(crate) param_cache: ParameterSetCache,
    _runtime: MfRuntimeGuard,
}

// SAFETY: `MfHardwareEncoder` 仅由单一编码线程独占持有并在多线程 COM 套间初始化。
unsafe impl Send for MfHardwareEncoder {}

impl MfHardwareEncoder {
    /// 按优先顺序尝试激活本机最高分硬件 MFT 编码器并完成超低延迟与格式协商配置。
    pub fn new(codec: VideoCodecKind, config: EncoderConfig) -> Result<Self, AppError> {
        Self::new_with_profile_hint(codec, config, H264ProfileHint::High)
    }

    /// 以指定 `H264ProfileHint` 激活硬件 MFT 编码器。
    pub fn new_with_profile_hint(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
    ) -> Result<Self, AppError> {
        Self::new_internal(codec, config, h264_profile_hint, None)
    }

    /// 内部构造入口：可选复用既有 `MfD3d11Context`，实现分辨率热切时零更换 `ID3D11Device`。
    fn new_internal(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        reused_d3d11: Option<MfD3d11Context>,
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
                reused_d3d11.clone(),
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

    /// 显式限定协商分辨率上限（如对端仅支持 1080P 软解时下发，超出该上限的采集帧将自动按比例缩降）。
    pub fn set_resolution_cap(&mut self, max_width: u32, max_height: u32) {
        self.max_width = max_width.max(2) & !1;
        self.max_height = max_height.max(2) & !1;
        self.explicit_cap_set = true;
    }

    /// 计算对当前输入尺寸生效的分辨率钳位上限：未显式收紧时放开至 4K（或超宽带鱼屏实测尺寸）。
    pub(crate) fn effective_resolution_cap(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        if self.explicit_cap_set {
            (self.max_width, self.max_height)
        } else {
            (
                self.max_width
                    .max(MF_HARDWARE_DEFAULT_MAX_WIDTH)
                    .max(src_w.min(4096))
                    & !1,
                self.max_height
                    .max(MF_HARDWARE_DEFAULT_MAX_HEIGHT)
                    .max(src_h.min(4096))
                    & !1,
            )
        }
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

    /// 针对新的输入目标尺寸平滑热重建底层 MFT：优先复用现有 `MfD3d11Context` 避免更换 `ID3D11Device`，
    /// 保留分辨率上限策略与单调时间戳并在首帧强制输出带新 SPS/PPS/VPS 的 IDR。
    pub(crate) fn reconfigure_preserving_cap(
        &mut self,
        target_w: u32,
        target_h: u32,
    ) -> Result<(), AppError> {
        let mut next_cfg = self.config.clone();
        next_cfg.width = target_w.max(2) & !1;
        next_cfg.height = target_h.max(2) & !1;
        self.rebuild_with_config(next_cfg)
    }

    /// 执行保持 `ID3D11Device`、分辨率上限策略与时间戳连续性的编码器热重建。
    pub(crate) fn rebuild_with_config(&mut self, next_cfg: EncoderConfig) -> Result<(), AppError> {
        let cap_w = self.max_width.max(next_cfg.width) & !1;
        let cap_h = self.max_height.max(next_cfg.height) & !1;
        let explicit_cap = self.explicit_cap_set;
        let hint = self.h264_profile_hint;
        let preserved_time = self.next_sample_time_100ns;
        let reused_d3d = self.d3d11.clone();

        let mut rebuilt = Self::new_internal(self.codec, next_cfg.clone(), hint, reused_d3d)
            .or_else(|_| Self::new_internal(self.codec, next_cfg, hint, None))?;
        if explicit_cap {
            rebuilt.max_width = self.max_width;
            rebuilt.max_height = self.max_height;
            rebuilt.explicit_cap_set = true;
        } else {
            rebuilt.max_width = cap_w.max(MF_HARDWARE_DEFAULT_MAX_WIDTH);
            rebuilt.max_height = cap_h.max(MF_HARDWARE_DEFAULT_MAX_HEIGHT);
            rebuilt.explicit_cap_set = false;
        }
        rebuilt.next_sample_time_100ns = preserved_time;
        rebuilt.force_next_keyframe = true;
        *self = rebuilt;
        Ok(())
    }

    /// 激活单个候选 `IMFActivate`，配置低延迟输出/输入媒体类型并启动流式会话。
    fn activate_candidate(
        activate: IMFActivate,
        codec: VideoCodecKind,
        backend: CodecBackendKind,
        friendly_name: String,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        reused_d3d11: Option<MfD3d11Context>,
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
        let d3d11 = try_attach_or_reuse_d3d11_manager(&transform, backend, reused_d3d11);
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

        // 根治原 L430-431 将 max_width/max_height 锁死在初始尺寸的 Bug：默认放开至 4K 真实硬件上限。
        let max_width = config.width.max(MF_HARDWARE_DEFAULT_MAX_WIDTH) & !1;
        let max_height = config.height.max(MF_HARDWARE_DEFAULT_MAX_HEIGHT) & !1;
        debug!(
            ?codec,
            ?backend,
            ?h264_profile_hint,
            name = %friendly_name,
            width = config.width,
            height = config.height,
            max_width,
            max_height,
            is_async,
            d3d11 = d3d11.is_some(),
            negotiated = ?negotiated,
            "MF 硬件编码器启动完成"
        );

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
            explicit_cap_set: false,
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
    pub(crate) fn peek_next_sample_timing(&self) -> (i64, i64) {
        let fps = u64::from(self.config.target_fps.max(1));
        let duration_100ns = (10_000_000 / fps) as i64;
        (self.next_sample_time_100ns, duration_100ns)
    }

    /// 若挂起强制 IDR 请求，在投喂前通过 `CODECAPI_AVEncVideoForceKeyFrame` 下发并清零标记。
    pub(crate) fn apply_pending_keyframe_request(&mut self) {
        if self.force_next_keyframe {
            if let Some(api) = &self.codec_api {
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }
            self.force_next_keyframe = false;
        }
    }

    /// 拉取硬件输出比特流、补全 IDR 内联参数集并封装 `EncodedPacketMeta`。
    pub(crate) fn finish_encoded_frame(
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

    /// 推送单个 `IMFSample` 进入硬件编码器，仅在 `ProcessInput` 成功后消耗异步 `need_input` 令牌。
    pub(crate) fn feed_input_sample(&mut self, sample: &IMFSample) -> Result<(), AppError> {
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

        // SAFETY: `sample` 含完整帧数据，提交到输入流 0。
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

    /// 拉取硬件编码器输出比特流。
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
            // SAFETY: 调用 `ProcessOutput` 后立即将 `ManuallyDrop` 字段移出释放。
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

impl Drop for MfHardwareEncoder {
    fn drop(&mut self) {
        // SAFETY: 退出前冲刷并关闭激活对象，确保 GPU 硬件编码会话槽位立即归还。
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}
