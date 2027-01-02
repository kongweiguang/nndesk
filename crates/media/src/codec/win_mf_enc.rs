//! Windows 原生 Media Foundation 硬件低延迟视频编码器（H.264 / HEVC）：
//! 默认放开 4K 真实硬件分辨率上限，热重建时严格先排空并销毁旧 MFT 会话（释放 RTWorkQ 对
//! `IMFDXGIDeviceManager` 的占用），再在复用的同一 `ID3D11Device` 上建立新会话。
//!
//! @author kongweiguang

#[path = "win_mf_enc_session.rs"]
mod session;

use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint},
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
            ICodecAPI, IMFActivate, IMFSample, IMFTransform, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        },
    },
    core::Interface,
};

use crate::{
    codec::{
        annex_b::ParameterSetCache,
        probe::CodecBackendKind,
        win_d3d11_vp::{D3d11VideoColorConverter, ReadbackStagingCache},
        win_mf_common::{
            ActivatedMftGuard, AsyncMftEvents, MfRuntimeGuard, find_hardware_mfts,
            query_output_stream_requirements, unlock_and_query_async,
        },
        win_mf_d3d::{MfD3d11Context, try_attach_or_reuse_d3d11_manager},
        win_mf_tuning::{
            D3d11VideoScalingConverter, NegotiatedInputFormat,
            apply_low_latency_codec_api_with_hint, configure_encoder_types_with_hint,
        },
    },
    frame_pool::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool},
};
pub use session::mf_enc_teardown_before_rebuild_count;
use session::{ActiveMftEncoderSession, record_mf_enc_rebuild_teardown};

/// 硬件编码器默认允许的真实 4K 宽度上限。
pub const MF_HARDWARE_DEFAULT_MAX_WIDTH: u32 = 3840;
/// 硬件编码器默认允许的真实 4K 高度上限。
pub const MF_HARDWARE_DEFAULT_MAX_HEIGHT: u32 = 2160;

/// Windows Media Foundation 硬件视频编码器（支持 NVENC / AMF / QSV 的 H.264 与 HEVC）。
pub struct MfHardwareEncoder {
    pub(crate) session: Option<ActiveMftEncoderSession>,
    pub(crate) vp_converter: Option<D3d11VideoColorConverter>,
    pub(crate) vp_scaler: Option<D3d11VideoScalingConverter>,
    pub(crate) readback_staging: ReadbackStagingCache,
    pub(crate) codec_api: Option<ICodecAPI>,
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
    /// 按优先顺序激活本机最高分硬件 MFT 编码器并完成超低延迟配置。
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

    /// 枚举本机硬件编码 MFT 候选并按优先级激活，支持复用已有 `MfD3d11Context` 避免重复建设备。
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

    /// 显式限定协商分辨率上限。
    pub fn set_resolution_cap(&mut self, max_width: u32, max_height: u32) {
        self.max_width = max_width.max(2) & !1;
        self.max_height = max_height.max(2) & !1;
        self.explicit_cap_set = true;
    }

    /// 计算对当前输入尺寸生效的分辨率钳位上限。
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

    /// 返回绑定到当前硬件 MFT 的 `ID3D11Device`。
    pub fn d3d11_device(&self) -> Option<&ID3D11Device> {
        self.d3d11.as_ref().map(|ctx| &ctx.device)
    }

    /// 判断当前硬件编码器是否可接受同设备 VRAM 纹理零拷贝输入。
    pub fn supports_vram_input(&self) -> bool {
        self.d3d11.is_some()
            && !self.vram_input_disabled
            && matches!(
                self.negotiated.dxgi_format,
                DXGI_FORMAT_NV12 | DXGI_FORMAT_P010
            )
    }

    /// 返回当前硬件编码器最终协商落地的输入表面格式元信息。
    pub fn negotiated_format(&self) -> NegotiatedInputFormat {
        self.negotiated
    }

    /// 先排空并彻底关闭当前活动 MFT 会话、冲刷 D3D11 上下文，保证新会话绝不与旧会话争抢设备管理器。
    fn teardown_session_before_rebuild(&mut self, count_for_rebuild: bool) {
        self.codec_api = None;
        self.vp_converter = None;
        self.vp_scaler = None;
        if let Some(old_session) = self.session.take() {
            old_session.drain_and_shutdown(self.provides_output_samples, self.output_sample_size);
            if let Some(d3d) = &self.d3d11 {
                // SAFETY: 排空关闭旧 MFT 后冲刷 D3D11 即时上下文，确保旧表面引用彻底清零。
                unsafe {
                    d3d.context.ClearState();
                    d3d.context.Flush();
                }
            }
            if count_for_rebuild {
                record_mf_enc_rebuild_teardown();
            }
        }
    }

    /// 将重建出的编码器实例继承原有分辨率上限与单调时间戳并原子替换当前实例。
    fn apply_rebuilt_caps(
        &mut self,
        mut rebuilt: Self,
        cap_w: u32,
        cap_h: u32,
        explicit_cap: bool,
        preserved_time: i64,
    ) {
        if explicit_cap {
            (
                rebuilt.max_width,
                rebuilt.max_height,
                rebuilt.explicit_cap_set,
            ) = (cap_w, cap_h, true);
        } else {
            rebuilt.max_width = cap_w.max(MF_HARDWARE_DEFAULT_MAX_WIDTH);
            rebuilt.max_height = cap_h.max(MF_HARDWARE_DEFAULT_MAX_HEIGHT);
            rebuilt.explicit_cap_set = false;
        }
        rebuilt.next_sample_time_100ns = preserved_time;
        rebuilt.force_next_keyframe = true;
        *self = rebuilt;
    }

    /// 针对新的输入目标尺寸平滑热重建底层 MFT。
    pub(crate) fn reconfigure_preserving_cap(
        &mut self,
        target_w: u32,
        target_h: u32,
    ) -> Result<(), AppError> {
        let mut next_cfg = self.config.clone();
        (next_cfg.width, next_cfg.height) = (target_w.max(2) & !1, target_h.max(2) & !1);
        self.rebuild_with_config(next_cfg)
    }

    /// 严格先排空并销毁旧 MFT 会话，再在复用的同一 `MfD3d11Context`（`ID3D11Device`）上建立新会话。
    pub(crate) fn rebuild_with_config(&mut self, next_cfg: EncoderConfig) -> Result<(), AppError> {
        let (cap_w, cap_h) = (
            self.max_width.max(next_cfg.width) & !1,
            self.max_height.max(next_cfg.height) & !1,
        );
        let (explicit_cap, hint, preserved_time) = (
            self.explicit_cap_set,
            self.h264_profile_hint,
            self.next_sample_time_100ns,
        );
        let (prev_cfg, reused_d3d) = (self.config.clone(), self.d3d11.clone());

        self.teardown_session_before_rebuild(true);
        let created = Self::new_internal(self.codec, next_cfg.clone(), hint, reused_d3d.clone())
            .or_else(|_| Self::new_internal(self.codec, next_cfg, hint, None));
        match created {
            Ok(rebuilt) => {
                self.apply_rebuilt_caps(rebuilt, cap_w, cap_h, explicit_cap, preserved_time);
                Ok(())
            }
            Err(err) => {
                if let Ok(restored) = Self::new_internal(self.codec, prev_cfg, hint, reused_d3d) {
                    self.apply_rebuilt_caps(restored, cap_w, cap_h, explicit_cap, preserved_time);
                }
                Err(err)
            }
        }
    }

    /// 连续编码异常或 GPU 设备丢失后，先销毁旧 MFT 会话再重建全新 D3D11 上下文与会话。
    pub(crate) fn reset_hardware_session(&mut self) -> Result<(), AppError> {
        let (cap_w, cap_h) = (
            self.max_width.max(self.config.width) & !1,
            self.max_height.max(self.config.height) & !1,
        );
        let (explicit_cap, hint, preserved_time, cfg) = (
            self.explicit_cap_set,
            self.h264_profile_hint,
            self.next_sample_time_100ns,
            self.config.clone(),
        );
        // 先借助旧 D3D11 上下文显式清空并冲刷 MFT/GPU 管线，再释放旧设备重建全新会话。
        self.teardown_session_before_rebuild(true);
        self.d3d11 = None;
        let rebuilt = Self::new_internal(self.codec, cfg, hint, None)?;
        self.apply_rebuilt_caps(rebuilt, cap_w, cap_h, explicit_cap, preserved_time);
        Ok(())
    }

    /// 激活单个候选硬件编码 MFT，挂接或复用 D3D11 管理器并配置低延迟参数与输入输出媒体类型。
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
        // SAFETY: 激活 COM 硬件 MFT，并立即交由 `ActivatedMftGuard` 保护防泄漏。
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
        let max_width = config.width.max(MF_HARDWARE_DEFAULT_MAX_WIDTH) & !1;
        let max_height = config.height.max(MF_HARDWARE_DEFAULT_MAX_HEIGHT) & !1;
        debug!(?codec, ?backend, name = %friendly_name, width = config.width, height = config.height, "MF 硬件编码器启动完成");

        Ok(Self {
            session: Some(ActiveMftEncoderSession {
                events,
                transform,
                activate: guard.into_inner()?,
            }),
            vp_converter: None,
            vp_scaler: None,
            readback_staging: ReadbackStagingCache::new(),
            codec_api,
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

    /// 推送单个 `IMFSample` 进入硬件编码器。
    pub(crate) fn feed_input_sample(&mut self, sample: &IMFSample) -> Result<(), AppError> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| AppError::Media("MF 编码会话未就绪".to_owned()))?;
        session.feed_input_sample(
            sample,
            &mut self.provides_output_samples,
            &mut self.output_sample_size,
        )
    }

    /// 拉取硬件编码器输出比特流。
    pub(crate) fn pull_encoded_output(
        &mut self,
        out: &mut Vec<u8>,
    ) -> Result<(bool, bool), AppError> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| AppError::Media("MF 编码会话未就绪".to_owned()))?;
        session.pull_encoded_output(
            &mut self.provides_output_samples,
            &mut self.output_sample_size,
            out,
        )
    }
}

impl Drop for MfHardwareEncoder {
    /// 析构前先排空并关闭底层 MFT 会话，彻底释放 RTWorkQ 对 D3D11 设备管理器的占用。
    fn drop(&mut self) {
        self.teardown_session_before_rebuild(false);
    }
}
