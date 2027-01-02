//! macOS 原生 VideoToolbox 硬件低延迟视频解码器（H.264 / HEVC，支持 4:2:0 `NV12`、4:4:4 `444v` 与 10-bit `P010`）：
//! 动态提取 Annex-B 参数集构造 `CMVideoFormatDescription`、将 VCL NAL 转为 4 字节 AVCC/HVCC 送解、
//! 支持 HEVC 4:4:4 RExt 原生 `444v` 硬解（不支持时优雅回退 `32BGRA`/`420v`）并复用 `mac_vt_ffi_pixel` 转 `BGRA8`，
//! 集成 `kVTInvalidSessionErr (-12903)` 休眠恢复与 250ms IDR 节流状态机。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use objc2_core_foundation::CFRetained;
use objc2_core_video::CVPixelBuffer;

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::{info, warn};

use crate::codec::{
    annex_b::ParameterSetCache,
    mac_vt_ffi::{
        CfDictBuilder, CfRef, CfTypeRef, CmTime, CvPixelBufferRef, K_CF_ALLOCATOR_DEFAULT,
        K_CF_BOOLEAN_TRUE, K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY,
        K_CV_PIXEL_BUFFER_LOCK_READ_ONLY, K_CV_PIXEL_BUFFER_PIXEL_FORMAT_TYPE_KEY,
        K_CV_PIXEL_FORMAT_TYPE_32BGRA, K_CV_PIXEL_FORMAT_TYPE_420V, K_CV_PIXEL_FORMAT_TYPE_444V,
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO, K_VT_DEC_SPEC_ENABLE_HW, K_VT_DEC_SPEC_REQUIRE_HW,
        K_VT_DECOMP_PROP_REAL_TIME, OsStatus, VtDecodeScratchBuffers,
        VtDecompressionOutputCallbackRecord, VtDecompressionSessionRef, cf_release,
        convert_decoded_pixel_buffer_to_bgra, cv_pixel_buffer_lock_base_address,
        cv_pixel_buffer_unlock_base_address,
        mac_vt_sample::{build_avcc_sample_buffer, build_video_format_description},
        vt_codec_type, vt_decompression_session_create, vt_decompression_session_decode_frame,
        vt_decompression_session_invalidate, vt_decompression_session_wait_for_asynchronous_frames,
        vt_is_hardware_decode_supported, vt_set_property,
    },
    mac_vt_policy::VtDecodeRecoveryState,
};

/// `VTDecompressionSessionRef` RAII 守卫：严格先等待异步帧结束、再 `Invalidate`、最后 `CFRelease`。
struct VtDecompressionSessionGuard {
    raw: VtDecompressionSessionRef,
}

impl Drop for VtDecompressionSessionGuard {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: 遵循 Apple VideoToolbox 解码会话销毁顺序。
            unsafe {
                vt_decompression_session_wait_for_asynchronous_frames(self.raw);
                vt_decompression_session_invalidate(self.raw);
                cf_release(self.raw as CfTypeRef);
            }
            self.raw = ptr::null_mut();
        }
    }
}

/// 单帧同步解码回调结果槽（堆稳定分配并归 `MacVtDecoder` 独占持有，生命周期严格长于 `VTDecompressionSession`）。
///
/// 安全不变量：使用 `delivered: AtomicBool`（Release/Acquire）消除异步回退分支与主调用线程之间的数据竞争；
/// 零拷贝表面模式仅执行 `CFRetained<CVPixelBuffer>` 引用保留，零 CPU 锁定、零回读、零 `Vec<u8>` 分配。
struct DecodeCallbackSlot {
    status: OsStatus,
    width: u32,
    height: u32,
    zero_copy_mode: bool,
    retained_surface: Option<CFRetained<CVPixelBuffer>>,
    bgra_out: Vec<u8>,
    convert_error: Option<AppError>,
    scratch: VtDecodeScratchBuffers,
    delivered: AtomicBool,
}

impl DecodeCallbackSlot {
    /// 构造可复用的堆稳定解码结果槽。
    fn new() -> Self {
        Self {
            status: 0,
            width: 0,
            height: 0,
            zero_copy_mode: false,
            retained_surface: None,
            bgra_out: Vec::new(),
            convert_error: None,
            scratch: VtDecodeScratchBuffers::default(),
            delivered: AtomicBool::new(false),
        }
    }

    /// 每帧送解前清零状态标记，释放上一帧残留表面引用并保留 `bgra_out` 与各平面转换暂存容量。
    fn prepare_for_frame(&mut self, zero_copy_mode: bool) {
        self.status = 0;
        self.width = 0;
        self.height = 0;
        self.zero_copy_mode = zero_copy_mode;
        self.retained_surface = None;
        self.convert_error = None;
        self.delivered.store(false, Ordering::Release);
    }
}

/// macOS VideoToolbox 硬件视频解码器（支持 H.264 / HEVC 的 4:2:0、4:4:4 与 10-bit P010 硬解）。
pub struct MacVtDecoder {
    /// 字段顺序不变量：`session` 必须在 `decode_slot` 之前析构，确保回调完全停止后才释放结果槽。
    session: Option<VtDecompressionSessionGuard>,
    format_desc: Option<CfRef>,
    codec: VideoCodecKind,
    current_hdr10: bool,
    current_chroma_444: bool,
    param_cache: ParameterSetCache,
    recovery: VtDecodeRecoveryState,
    pending_idr_request: bool,
    avcc_scratch: Vec<u8>,
    decode_slot: Box<DecodeCallbackSlot>,
}

// SAFETY: `MacVtDecoder` 由单一专用解码线程独占操作，输出回调在同一调用线程或排空屏障内完成。
unsafe impl Send for MacVtDecoder {}

impl MacVtDecoder {
    /// 创建 macOS VideoToolbox 硬件解码器，先校验本机硬件解码支持性。
    pub fn new(codec: VideoCodecKind) -> Result<Self, AppError> {
        let Some(codec_type) = vt_codec_type(codec) else {
            return Err(AppError::Media(format!(
                "macOS VideoToolbox 硬件解码器不支持 {codec:?}"
            )));
        };
        // SAFETY: `VTIsHardwareDecodeSupported` 为线程安全纯查询 C API。
        let supported = unsafe { vt_is_hardware_decode_supported(codec_type) != 0 };
        if !supported {
            return Err(AppError::Media(format!(
                "当前 macOS 设备不支持 {codec:?} VideoToolbox 硬件解码"
            )));
        }
        Ok(Self {
            session: None,
            format_desc: None,
            codec,
            current_hdr10: false,
            current_chroma_444: false,
            param_cache: ParameterSetCache::new(),
            recovery: VtDecodeRecoveryState::new(),
            pending_idr_request: false,
            avcc_scratch: Vec::with_capacity(256 * 1024),
            decode_slot: Box::new(DecodeCallbackSlot::new()),
        })
    }

    /// 返回人类可读的硬件解码后端展示名称。
    pub fn friendly_name(&self) -> &'static str {
        match self.codec {
            VideoCodecKind::H264 => "Apple VideoToolbox H.264 Hardware Decoder",
            VideoCodecKind::Hevc => "Apple VideoToolbox HEVC Hardware Decoder",
            VideoCodecKind::Av1 => "Apple VideoToolbox AV1",
        }
    }

    /// 消费一次受 250ms 节流保护的上游 IDR 请求标记。
    pub fn take_idr_request(&mut self) -> bool {
        std::mem::take(&mut self.pending_idr_request)
    }

    /// 按当前参数集、HDR10 与 4:4:4 色度标志重建 `VTDecompressionSession`（4:4:4 优先请求 `444v`，不支持时回退 `32BGRA`/`420v`）。
    fn recreate_session(&mut self, is_hdr10: bool, is_chroma_444: bool) -> Result<(), AppError> {
        self.session = None;
        self.format_desc = None;

        let fmt = build_video_format_description(self.codec, &self.param_cache)?;
        let use_p010 = is_hdr10 && self.codec == VideoCodecKind::Hevc;
        let candidates: &[u32] = if use_p010 {
            &[K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO]
        } else if is_chroma_444 {
            &[
                K_CV_PIXEL_FORMAT_TYPE_444V,
                K_CV_PIXEL_FORMAT_TYPE_32BGRA,
                K_CV_PIXEL_FORMAT_TYPE_420V,
            ]
        } else {
            &[K_CV_PIXEL_FORMAT_TYPE_420V]
        };
        let (mut last_status, mut created_session, mut selected_format): (
            OsStatus,
            VtDecompressionSessionRef,
            u32,
        ) = (-1, ptr::null_mut(), K_CV_PIXEL_FORMAT_TYPE_420V);
        for &pixel_format in candidates {
            let io_surface = CfDictBuilder::new(0)?;
            let mut dest_attrs = CfDictBuilder::new(2)?;
            let mut decoder_spec = CfDictBuilder::new(2)?;
            unsafe {
                dest_attrs.set_i32(K_CV_PIXEL_BUFFER_PIXEL_FORMAT_TYPE_KEY, pixel_format as i32)?;
                dest_attrs.set_raw(
                    K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY,
                    io_surface.as_dict(),
                );
                decoder_spec.set_bool(K_VT_DEC_SPEC_ENABLE_HW, true);
                decoder_spec.set_bool(K_VT_DEC_SPEC_REQUIRE_HW, true);
            }
            drop(io_surface);
            let callback_record = VtDecompressionOutputCallbackRecord {
                decompression_output_callback: Some(vt_decode_output_callback),
                decompression_output_ref_con: ptr::null_mut(),
            };
            let mut raw_session: VtDecompressionSessionRef = ptr::null_mut();
            let status = unsafe {
                vt_decompression_session_create(
                    K_CF_ALLOCATOR_DEFAULT,
                    fmt.as_ptr(),
                    decoder_spec.as_dict(),
                    dest_attrs.as_dict(),
                    &callback_record,
                    &mut raw_session,
                )
            };
            if status == 0 && !raw_session.is_null() {
                (created_session, selected_format) = (raw_session, pixel_format);
                break;
            }
            last_status = status;
        }
        if created_session.is_null() {
            return Err(AppError::Media(format!(
                "VTDecompressionSessionCreate 失败：OSStatus={last_status}, hdr10={is_hdr10}, 444={is_chroma_444}"
            )));
        }
        unsafe {
            let rt_st = vt_set_property(
                created_session,
                K_VT_DECOMP_PROP_REAL_TIME,
                K_CF_BOOLEAN_TRUE,
            );
            if rt_st != 0 {
                warn!(status = rt_st, "VideoToolbox 解码会话拒绝 RealTime 属性");
            }
        }
        self.format_desc = Some(fmt);
        self.session = Some(VtDecompressionSessionGuard {
            raw: created_session,
        });
        (self.current_hdr10, self.current_chroma_444) = (is_hdr10, is_chroma_444);
        info!(codec = ?self.codec, hdr10 = is_hdr10, chroma_444 = is_chroma_444, out_fourcc = format_args!("0x{selected_format:08X}"), "Apple VideoToolbox 硬件解码会话就绪");
        Ok(())
    }

    /// 统一处理解码失败（含 `-12903` 休眠失效与连续错误超阈值重建会话 + 250ms IDR 节流）。
    fn handle_decode_failure(&mut self, os_status: OsStatus, now: Instant) {
        let action = self.recovery.on_decode_error(os_status, now);
        if action.should_recreate_session {
            warn!(
                codec = ?self.codec,
                os_status,
                recreates = self.recovery.session_recreate_count(),
                "VideoToolbox 解码会话触发重建（含 kVTInvalidSessionErr -12903 休眠恢复）"
            );
            if self.param_cache.has_complete_sets(self.codec) {
                if let Err(err) = self.recreate_session(self.current_hdr10, self.current_chroma_444)
                {
                    warn!("重建 VideoToolbox 解码会话失败：{err}");
                }
            } else {
                self.session = None;
                self.format_desc = None;
            }
        }
        if action.should_request_idr {
            self.pending_idr_request = true;
        }
    }

    /// 统一解码内核：复用参数集提取、会话重建、同步等待屏障与错误恢复逻辑；
    /// `zero_copy_mode == true` 时直接交付 `CFRetained<CVPixelBuffer>`，否则转换到调用方 `dst_bgra`。
    fn decode_inner(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: Option<&mut Vec<u8>>,
    ) -> Result<Option<crate::frame_pool::DecodedSurface>, AppError> {
        use crate::frame_pool::{DecodedSurface, MacPixelBufferSurface};

        let zero_copy_mode = dst_bgra.is_none();
        let now = Instant::now();
        let flags = packet.header.frame_flags().unwrap_or_default();
        let is_hdr10 = flags.is_hdr10();
        let is_chroma_444 = !is_hdr10 && flags.is_chroma_444();

        self.avcc_scratch.clear();
        let update = self.param_cache.extract_and_strip_to_avcc(
            self.codec,
            &packet.payload,
            &mut self.avcc_scratch,
        )?;
        if (update.changed
            || self.session.is_none()
            || self.current_hdr10 != is_hdr10
            || self.current_chroma_444 != is_chroma_444)
            && update.complete
            && let Err(err) = self.recreate_session(is_hdr10, is_chroma_444)
        {
            warn!("创建/重建 VideoToolbox 解码会话失败，等待下一个 IDR：{err}");
            self.handle_decode_failure(-1, now);
            return Ok(None);
        }
        let is_idr = flags.is_key_frame() || update.summary.has_idr;
        if self.session.is_none() || self.format_desc.is_none() {
            if self.recovery.try_request_idr(now) {
                self.pending_idr_request = true;
            }
            return Ok(None);
        }
        if update.vcl_nal_count == 0 || self.avcc_scratch.is_empty() {
            return Ok(None);
        }
        let (accept, req_idr) = self.recovery.gate_incoming_frame(is_idr, now);
        if !accept {
            if req_idr {
                self.pending_idr_request = true;
            }
            return Ok(None);
        }
        let sample_buffer = build_avcc_sample_buffer(
            &self.avcc_scratch,
            self.format_desc
                .as_ref()
                .ok_or_else(|| AppError::Media("缺少 CMVideoFormatDescription".to_owned()))?
                .as_ptr(),
        )?;
        let session_raw = self
            .session
            .as_ref()
            .ok_or_else(|| AppError::Media("缺少 VTDecompressionSession".to_owned()))?
            .raw;

        let mut dst_bgra = dst_bgra;
        if let Some(bgra) = dst_bgra.as_deref_mut() {
            std::mem::swap(&mut self.decode_slot.bgra_out, bgra);
        }
        self.decode_slot.prepare_for_frame(zero_copy_mode);
        let slot_ptr = (&raw mut *self.decode_slot).cast::<c_void>();
        let mut info_flags: u32 = 0;
        // SAFETY: `decode_slot` 堆稳定且生命周期长于 `session`；未同步交付时无论 `st` 如何均强制等待回调收束。
        let decode_status = unsafe {
            let st = vt_decompression_session_decode_frame(
                session_raw,
                sample_buffer.as_mut_ptr(),
                0,
                slot_ptr,
                &mut info_flags,
            );
            if !self.decode_slot.delivered.load(Ordering::Acquire) {
                let _ = vt_decompression_session_wait_for_asynchronous_frames(session_raw);
            }
            st
        };
        drop(sample_buffer);

        let (slot_status, slot_width, slot_height) = (
            self.decode_slot.status,
            self.decode_slot.width,
            self.decode_slot.height,
        );
        let slot_convert_error = self.decode_slot.convert_error.take();
        let slot_delivered = self.decode_slot.delivered.load(Ordering::Acquire);
        let retained_surface = self.decode_slot.retained_surface.take();

        if decode_status != 0
            || slot_status != 0
            || slot_convert_error.is_some()
            || !slot_delivered
            || slot_width == 0
            || slot_height == 0
        {
            if let Some(bgra) = dst_bgra {
                std::mem::swap(&mut self.decode_slot.bgra_out, bgra);
            }
            if decode_status != 0 || slot_status != 0 {
                self.handle_decode_failure(
                    if decode_status != 0 {
                        decode_status
                    } else {
                        slot_status
                    },
                    Instant::now(),
                );
                return Ok(None);
            }
            return match slot_convert_error {
                Some(err) => Err(err),
                None => Ok(None),
            };
        }
        let decode_time_us = now.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
        self.recovery.on_decode_success();
        if zero_copy_mode {
            let Some(pixel_buffer) = retained_surface else {
                return Ok(None);
            };
            return Ok(Some(DecodedSurface::GpuMac(MacPixelBufferSurface {
                pixel_buffer,
                frame_seq: packet.header.frame_seq,
                capture_timestamp_us: packet.header.capture_timestamp_us,
                decode_time_us,
                width: slot_width,
                height: slot_height,
                is_hdr10,
                is_chroma_444,
            })));
        }
        let slot_bgra_out = std::mem::take(&mut self.decode_slot.bgra_out);
        Ok(Some(DecodedSurface::CpuBgra(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us,
            width: slot_width,
            height: slot_height,
            stride: slot_width.saturating_mul(4),
            pixel_format: PixelFormat::Bgra8,
            data: slot_bgra_out,
        })))
    }

    /// 解码单帧并复用调用方传入的 `dst_bgra` 缓冲区与内部平面暂存区。
    fn decode_with_bgra_buffer(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        match self.decode_inner(packet, Some(dst_bgra))? {
            Some(crate::frame_pool::DecodedSurface::CpuBgra(frame)) => Ok(Some(frame)),
            _ => Ok(None),
        }
    }

    /// 零拷贝硬件解码：直接保留 VideoToolbox 输出的 `IOSurface`-backed `CFRetained<CVPixelBuffer>`。
    pub fn decode_surface(
        &mut self,
        packet: &EncodedFrame,
    ) -> Result<Option<crate::frame_pool::DecodedSurface>, AppError> {
        self.decode_inner(packet, None)
    }
}

impl VideoDecoder for MacVtDecoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let mut bgra = Vec::new();
        self.decode_with_bgra_buffer(packet, &mut bgra)
    }

    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        self.decode_with_bgra_buffer(packet, dst_bgra)
    }

    fn flush(&mut self) {
        self.session = None;
        self.format_desc = None;
        self.param_cache.clear();
        self.recovery.reset();
        self.pending_idr_request = false;
    }

    fn take_idr_request(&mut self) -> bool {
        Self::take_idr_request(self)
    }
}

/// VideoToolbox 解码输出回调：只读锁定 `CVPixelBuffer` 并转换为 `BGRA8`。
unsafe extern "C" fn vt_decode_output_callback(
    _decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    _info_flags: u32,
    image_buffer: CvPixelBufferRef,
    _presentation_timestamp: CmTime,
    _presentation_duration: CmTime,
) {
    if source_frame_ref_con.is_null() {
        return;
    }
    // SAFETY: `source_frame_ref_con` 指向 `MacVtDecoder::decode_slot` 堆稳定地址。
    let slot = unsafe { &mut *source_frame_ref_con.cast::<DecodeCallbackSlot>() };
    slot.status = status;
    if status != 0 || image_buffer.is_null() {
        slot.retained_surface = None;
        slot.delivered.store(true, Ordering::Release);
        return;
    }

    if slot.zero_copy_mode {
        // SAFETY: `image_buffer` 在回调期间由 VideoToolbox 保证有效，经 `CFRetained::retain`
        // 原子增加引用计数后直接交付给 GPUI `window.paint_surface`（0 CPU 读回、0 色彩转换）。
        let Some(nn) = NonNull::new(image_buffer.cast::<CVPixelBuffer>()) else {
            slot.convert_error = Some(AppError::Media("CVPixelBuffer 指针为空".to_owned()));
            slot.delivered.store(true, Ordering::Release);
            return;
        };
        let retained = unsafe { CFRetained::retain(nn) };
        let width =
            objc2_core_video::CVPixelBufferGetWidth(&retained).min(u32::MAX as usize) as u32;
        let height =
            objc2_core_video::CVPixelBufferGetHeight(&retained).min(u32::MAX as usize) as u32;
        if width == 0 || height == 0 {
            slot.convert_error = Some(AppError::Media("零拷贝 CVPixelBuffer 尺寸为 0".to_owned()));
        } else {
            slot.width = width;
            slot.height = height;
            slot.retained_surface = Some(retained);
        }
        slot.delivered.store(true, Ordering::Release);
        return;
    }

    // SAFETY: 只读锁定并在转换后配对解锁。
    let lock_st = unsafe {
        cv_pixel_buffer_lock_base_address(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY)
    };
    if lock_st != 0 {
        slot.convert_error = Some(AppError::Media(format!(
            "锁定解码 CVPixelBuffer 失败：status={lock_st}"
        )));
        slot.delivered.store(true, Ordering::Release);
        return;
    }

    // SAFETY: 上方已成功对有效 `image_buffer` 完成只读锁定。
    let conv = unsafe {
        convert_decoded_pixel_buffer_to_bgra(image_buffer, &mut slot.scratch, &mut slot.bgra_out)
    };

    // SAFETY: 与上方 `cv_pixel_buffer_lock_base_address` 配对解锁。
    unsafe { cv_pixel_buffer_unlock_base_address(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };

    match conv {
        Ok((w, h)) => {
            slot.width = w;
            slot.height = h;
        }
        Err(err) => slot.convert_error = Some(err),
    }
    slot.delivered.store(true, Ordering::Release);
}
