//! Windows 原生 Media Foundation 硬件低延迟视频解码器（H.264 / HEVC）：
//! 支持同步与异步硬件 MFT、按真实位深与色度精确优选输出子类型（8-bit 4:2:0 必选 `NV12` 保住 GPU 快路径）、
//! `MF_E_TRANSFORM_STREAM_CHANGE` 动态重协商，以及遇到 HEVC 4:4:4 RExt（`chroma_format_idc == 3`）时
//! 无缝热切至原生 `WinD3d11vaHevcDecoder` 硬解。
//!
//! @author kongweiguang

mod io;

use std::time::Instant;

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::{debug, info, warn};
use windows::{
    Win32::Media::MediaFoundation::{
        CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFSample, IMFTransform, MF_LOW_LATENCY,
        MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    },
    core::Interface,
};

use crate::codec::{
    probe::CodecBackendKind,
    win_d3d11va_hevc::WinD3d11vaHevcDecoder,
    win_hevc_syntax::{NAL_PPS, NAL_SPS, NAL_VPS, hevc_nal_type, split_hevc_annex_b_nals},
    win_mf_common::{
        ActivatedMftGuard, AsyncMftEvents, MfRuntimeGuard, find_hardware_mfts,
        query_output_stream_requirements, unlock_and_query_async,
    },
    win_mf_d3d::{
        MfD3d11Context, StagingTextureCache, codec_api_set_bool, try_attach_d3d11_manager,
    },
    win_mf_dec_format::{
        DecoderPixelFormat, DecoderScratchBuffers, OutputFormatInfo, StreamFormatHint,
        configure_decoder_input_type, preferred_decoder_output_order, select_decoder_output_type,
        sniff_packet_stream_format,
    },
    win_shared_surface::SharedD3d11SurfaceExporter,
};

/// Windows Media Foundation 硬件视频解码器（H.264 / HEVC，支持 HEVC 4:4:4 原生 D3D11VA 热切）。
/// 字段声明顺序严格保证先释放事件生成器/MFT/激活对象/staging/D3D11，最后再调用 `MFShutdown`。
pub struct MfHardwareDecoder {
    hevc_d3d11va_444: Option<WinD3d11vaHevcDecoder>,
    hevc_cached_param_nals: [Option<Vec<u8>>; 3],
    events: AsyncMftEvents,
    transform: IMFTransform,
    activate: IMFActivate,
    staging: StagingTextureCache,
    shared_exporter: SharedD3d11SurfaceExporter,
    d3d11: Option<MfD3d11Context>,
    codec: VideoCodecKind,
    backend: CodecBackendKind,
    friendly_name: String,
    provides_output_samples: bool,
    output_sample_size: u32,
    output_format: OutputFormatInfo,
    stream_hint: StreamFormatHint,
    packets_fed_to_mft: u64,
    pending_output_sample: Option<IMFSample>,
    scratch: DecoderScratchBuffers,
    _runtime: MfRuntimeGuard,
}

// SAFETY: `MfHardwareDecoder` 仅在单一专用解码 OS 线程中独占使用，且 COM/D3D11 已启用多线程保护。
unsafe impl Send for MfHardwareDecoder {}

impl MfHardwareDecoder {
    /// 激活并初始化本机优先级最高的硬件 MFT 解码器（NVDEC / AMF / QSV / D3D11VA 等）。
    pub fn new(codec: VideoCodecKind) -> Result<Self, AppError> {
        let _probe_rt = MfRuntimeGuard::acquire()?;
        let candidates = find_hardware_mfts(codec, false)?;
        if candidates.is_empty() {
            return Err(AppError::Media(format!(
                "本机未检测到支持 {codec:?} 的 Media Foundation 硬件解码器"
            )));
        }
        let mut last_error = String::new();
        for cand in candidates {
            match Self::activate_candidate(
                cand.activate,
                codec,
                cand.descriptor.backend,
                cand.descriptor.friendly_name,
            ) {
                Ok(decoder) => return Ok(decoder),
                Err(err) => {
                    warn!("尝试激活硬件解码器候选失败：{err}");
                    last_error = err.to_string();
                }
            }
        }
        Err(AppError::Media(format!(
            "所有 {codec:?} 硬件解码器候选均初始化失败：{last_error}"
        )))
    }

    /// 返回当前解码器硬件后端标识。
    pub fn backend(&self) -> CodecBackendKind {
        self.backend
    }

    /// 返回当前解码器 MFT 友好名称。
    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    /// 返回当前 MFT 协商生效的输出像素格式（供格式精确优选测试核验）。
    pub fn negotiated_pixel_format(&self) -> DecoderPixelFormat {
        self.output_format.pixel_format
    }

    /// 激活单个候选硬件解码 MFT，挂接 D3D11 管理器并按初始格式提示协商输出子类型。
    fn activate_candidate(
        activate: IMFActivate,
        codec: VideoCodecKind,
        backend: CodecBackendKind,
        friendly_name: String,
    ) -> Result<Self, AppError> {
        let runtime = MfRuntimeGuard::acquire()?;
        // SAFETY: 激活硬件解码 MFT，并立即由 `ActivatedMftGuard` 保护防泄漏。
        let transform: IMFTransform = unsafe {
            activate.ActivateObject().map_err(|err| {
                AppError::Media(format!("ActivateObject({friendly_name}) 失败：{err}"))
            })?
        };
        let guard = ActivatedMftGuard::new(activate);
        let is_async = unlock_and_query_async(&transform)?;
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
        let d3d11 = try_attach_d3d11_manager(&transform, backend);
        if let Ok(api) = transform.cast::<ICodecAPI>() {
            let _ = codec_api_set_bool(&api, &CODECAPI_AVLowLatencyMode, true);
        }

        let initial_hint = StreamFormatHint::default();
        configure_decoder_input_type(&transform, codec)?;
        let output_format = select_decoder_output_type(&transform, initial_hint)?;
        let (provides_output_samples, output_sample_size) =
            query_output_stream_requirements(&transform)?;
        let events = AsyncMftEvents::new(&transform, is_async)?;

        // SAFETY: 启动解码流。
        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        debug!(?codec, ?backend, name = %friendly_name, pixel_format = ?output_format.pixel_format, "MF 硬件解码器启动完成");

        Ok(Self {
            hevc_d3d11va_444: None,
            hevc_cached_param_nals: [None, None, None],
            events,
            transform,
            activate: guard.into_inner()?,
            staging: StagingTextureCache::new(),
            shared_exporter: SharedD3d11SurfaceExporter::default(),
            d3d11,
            codec,
            backend,
            friendly_name,
            provides_output_samples,
            output_sample_size,
            output_format,
            stream_hint: initial_hint,
            packets_fed_to_mft: 0,
            pending_output_sample: None,
            scratch: DecoderScratchBuffers::default(),
            _runtime: runtime,
        })
    }

    /// 嗅探入站 SPS 位深与色度，缓存 HEVC 参数集并按需无缝热切至 HEVC 4:4:4 原生硬解或校正输出子类型。
    fn update_stream_format_routing(&mut self, annex_b: &[u8]) -> Result<(), AppError> {
        if self.codec == VideoCodecKind::Hevc {
            for nal in split_hevc_annex_b_nals(annex_b) {
                if let Some(idx) = match hevc_nal_type(nal) {
                    Some(NAL_VPS) => Some(0),
                    Some(NAL_SPS) => Some(1),
                    Some(NAL_PPS) => Some(2),
                    _ => None,
                } {
                    self.hevc_cached_param_nals[idx] = Some(nal.to_vec());
                }
            }
        }
        let Some(new_hint) = sniff_packet_stream_format(self.codec, annex_b) else {
            return Ok(());
        };
        let was_444 = self.codec == VideoCodecKind::Hevc && self.stream_hint.chroma_format_idc == 3;
        let now_444 = self.codec == VideoCodecKind::Hevc && new_hint.chroma_format_idc == 3;
        self.stream_hint = new_hint;
        if now_444 {
            if self.hevc_d3d11va_444.is_none() {
                info!("检测到 HEVC 4:4:4 RExt SPS，无缝切换至原生 WinD3d11vaHevcDecoder 硬解");
                let mut va_dec = WinD3d11vaHevcDecoder::new_444()?;
                for nal in self.hevc_cached_param_nals.iter().flatten() {
                    let _ = va_dec.ingest_parameter_set_nal(nal);
                }
                self.hevc_d3d11va_444 = Some(va_dec);
            }
            return Ok(());
        }
        if was_444 {
            self.hevc_d3d11va_444 = None;
            self.flush_mft_only();
            // 冲刷后允许按最新 SPS 重新协商输出格式（如 10-bit P010），避免沿用旧 8-bit 协商。
            self.packets_fed_to_mft = 0;
        }
        let wanted = preferred_decoder_output_order(self.stream_hint)[0];
        if self.packets_fed_to_mft == 0
            && self.output_format.pixel_format != wanted
            && let Ok(fmt) = select_decoder_output_type(&self.transform, self.stream_hint)
        {
            self.output_format = fmt;
            if let Ok((provides, size)) = query_output_stream_requirements(&self.transform) {
                (self.provides_output_samples, self.output_sample_size) = (provides, size);
            }
        }
        Ok(())
    }

    /// 仅冲刷底层 MF MFT 内部参考帧并清空异步事件计数与暂存输出样本。
    fn flush_mft_only(&mut self) {
        self.pending_output_sample = None;
        self.shared_exporter.clear();
        // SAFETY: 冲刷 MFT 并同步异步事件令牌。
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        if self.events.is_async() {
            let _ = self.events.drain_nonblocking();
        }
        self.events.need_input = 0;
        self.events.have_output = 0;
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        if self.events.is_async() {
            let _ = self.events.drain_nonblocking();
        }
    }
}

impl VideoDecoder for MfHardwareDecoder {
    /// 返回当前解码器对应的视频编码协议类型。
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    /// 标识当前解码器使用硬件加速路径。
    fn is_hardware(&self) -> bool {
        true
    }

    /// 解码单帧压缩包并返回新分配的 `BGRA8` 帧。
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let mut bgra = Vec::new();
        self.decode_into(packet, &mut bgra)
    }

    /// 解码单帧压缩包并复用 `dst_bgra` 输出像素缓冲；遇 HEVC 4:4:4 自动分派至原生 D3D11VA。
    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        if packet.payload.is_empty() {
            return Ok(None);
        }
        self.update_stream_format_routing(&packet.payload)?;
        if let Some(va_dec) = self.hevc_d3d11va_444.as_mut() {
            return va_dec.decode_into(packet, dst_bgra);
        }
        if self.codec == VideoCodecKind::Hevc && self.stream_hint.chroma_format_idc == 3 {
            return Err(AppError::Media(
                "HEVC 4:4:4 原生 D3D11VA 热切未就绪，已拦截异构 4:4:4 帧送入 4:2:0 MFT".to_owned(),
            ));
        }
        let started = Instant::now();
        let Some(sample) = self.feed_and_poll(packet)? else {
            return Ok(None);
        };
        let frame = self.sample_to_bgra_frame(&sample, packet, started, dst_bgra)?;
        Ok(Some(frame))
    }

    /// 冲刷活动中的 4:4:4 原生 D3D11VA（如有）与底层 MF MFT。
    fn flush(&mut self) {
        if let Some(va_dec) = self.hevc_d3d11va_444.as_mut() {
            va_dec.flush();
        }
        self.flush_mft_only();
    }

    /// 转发内部原生 D3D11VA 在设备丢失重建后上报的 IDR 恢复请求。
    fn take_idr_request(&mut self) -> bool {
        self.hevc_d3d11va_444
            .as_mut()
            .is_some_and(VideoDecoder::take_idr_request)
    }
}

impl MfHardwareDecoder {
    /// 送帧并轮询输出样本（供 `decode_into` 与 `decode_surface` 共享）。
    fn feed_and_poll(&mut self, packet: &EncodedFrame) -> Result<Option<IMFSample>, AppError> {
        self.feed_packet(packet)?;
        self.poll_decoded_sample()
    }

    /// 零拷贝硬件解码：优先直接从 `IMFSample` 提取 `IMFDXGIBuffer` 背后的 `ID3D11Texture2D`。
    pub fn decode_surface(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<crate::frame_pool::DecodedSurface>, AppError> {
        use crate::codec::win_mf_d3d::try_extract_dxgi_texture;
        use crate::frame_pool::{D3d11SharedVideoSurface, DecodedSurface};

        if packet.payload.is_empty() {
            return Ok(None);
        }
        self.update_stream_format_routing(&packet.payload)?;
        if let Some(va_dec) = self.hevc_d3d11va_444.as_mut() {
            return va_dec.decode_surface(packet);
        }
        if self.codec == VideoCodecKind::Hevc && self.stream_hint.chroma_format_idc == 3 {
            return Err(AppError::Media(
                "HEVC 4:4:4 原生 D3D11VA 热切未就绪，已拦截异构 4:4:4 帧送入 4:2:0 MFT".to_owned(),
            ));
        }
        let started = Instant::now();
        let Some(sample) = self.feed_and_poll(packet)? else {
            return Ok(None);
        };
        let (width, height) = (
            self.output_format.display_width & !1,
            self.output_format.display_height & !1,
        );
        if width >= 2
            && height >= 2
            && let Ok(buffer) = unsafe { sample.GetBufferByIndex(0) }
            && let Some((texture, array_slice, dxgi_format)) = try_extract_dxgi_texture(&buffer)
        {
            let flags = packet.header.frame_flags().unwrap_or_default();
            let exported = self.d3d11.as_ref().and_then(|d3d| {
                self.shared_exporter.export_slice(
                    &d3d.context,
                    &texture,
                    array_slice,
                    width,
                    height,
                    dxgi_format,
                )
            });
            let (out_tex, out_slice, shared_handle, adapter_luid, acquire_key, release_key) =
                match exported {
                    Some(exp) => (
                        exp.texture,
                        0,
                        Some(exp.shared_handle),
                        Some(exp.adapter_luid),
                        Some(exp.acquire_key),
                        Some(exp.release_key),
                    ),
                    None => (
                        texture,
                        array_slice,
                        None,
                        self.d3d11.as_ref().and_then(|d| {
                            crate::codec::win_shared_surface::query_device_adapter_luid(&d.device)
                        }),
                        None,
                        None,
                    ),
                };
            return Ok(Some(DecodedSurface::GpuWin(D3d11SharedVideoSurface {
                texture: out_tex,
                array_slice: out_slice,
                dxgi_format,
                frame_seq: packet.header.frame_seq,
                capture_timestamp_us: packet.header.capture_timestamp_us,
                decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
                width,
                height,
                is_hdr10: flags.is_hdr10() || self.stream_hint.bit_depth > 8,
                is_chroma_444: flags.is_chroma_444() || self.stream_hint.chroma_format_idc == 3,
                shared_handle,
                adapter_luid,
                keyed_mutex_acquire_key: acquire_key,
                keyed_mutex_release_key: release_key,
            })));
        }
        Ok(Some(DecodedSurface::CpuBgra(self.sample_to_bgra_frame(
            &sample, packet, started, dst_bgra,
        )?)))
    }
}

impl crate::codec::SurfaceVideoDecoder for MfHardwareDecoder {
    /// MF 硬件解码器在挂载 D3D11 设备时可直出 GPU 共享纹理表面。
    fn supports_zero_copy_surface(&self) -> bool {
        self.d3d11.is_some()
    }

    /// 零拷贝解码单帧并优先产出 `DecodedSurface::GpuWin`。
    fn decode_surface(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<crate::frame_pool::DecodedSurface>, AppError> {
        Self::decode_surface(self, packet, dst_bgra)
    }
}

impl Drop for MfHardwareDecoder {
    /// 退出前冲刷并关闭 MFT 激活对象，确保底层硬件实例立即释放。
    fn drop(&mut self) {
        // SAFETY: 退出前冲刷并关闭激活对象以立即释放解码器硬件实例。
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}
