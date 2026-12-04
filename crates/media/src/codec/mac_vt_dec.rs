//! macOS 原生 VideoToolbox 硬件低延迟视频解码器（H.264 / HEVC）：
//! 动态提取 Annex-B 参数集构造 `CMVideoFormatDescription`、将 VCL NAL 转为 4 字节 AVCC/HVCC 送解、
//! 支持 8-bit NV12 与 10-bit P010（HDR10）硬件解码并复用 `color` 模块转 BGRA8、
//! 集成 `kVTInvalidSessionErr (-12903)` 休眠恢复与 250ms IDR 节流状态机。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

use std::{ffi::c_void, ptr, time::Instant};

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::{info, warn};

use crate::{
    codec::{
        annex_b::ParameterSetCache,
        mac_vt_ffi::{
            CfDictBuilder, CfRef, CfTypeRef, CmBlockBufferRef, CmFormatDescriptionRef,
            CmSampleBufferRef, CmTime, CvPixelBufferRef, K_CF_ALLOCATOR_DEFAULT, K_CF_BOOLEAN_TRUE,
            K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY,
            K_CV_PIXEL_BUFFER_PIXEL_FORMAT_TYPE_KEY, K_CV_PIXEL_FORMAT_TYPE_32BGRA,
            K_CV_PIXEL_FORMAT_TYPE_420F, K_CV_PIXEL_FORMAT_TYPE_420V,
            K_CV_PIXEL_FORMAT_TYPE_P010_FULL, K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO,
            K_VT_DEC_SPEC_ENABLE_HW, K_VT_DEC_SPEC_REQUIRE_HW, K_VT_DECOMP_PROP_REAL_TIME,
            OsStatus, VtDecompressionOutputCallbackRecord, VtDecompressionSessionRef, cf_release,
            cm_block_buffer_create_with_memory_block, cm_block_buffer_replace_data_bytes,
            cm_sample_buffer_create_ready,
            cm_video_format_description_create_from_h264_parameter_sets,
            cm_video_format_description_create_from_hevc_parameter_sets,
            cv_pixel_buffer_get_base_address, cv_pixel_buffer_get_base_address_of_plane,
            cv_pixel_buffer_get_bytes_per_row, cv_pixel_buffer_get_bytes_per_row_of_plane,
            cv_pixel_buffer_get_height, cv_pixel_buffer_get_height_of_plane,
            cv_pixel_buffer_get_pixel_format_type, cv_pixel_buffer_get_width,
            cv_pixel_buffer_lock_base_address, cv_pixel_buffer_unlock_base_address, vt_codec_type,
            vt_decompression_session_create, vt_decompression_session_decode_frame,
            vt_decompression_session_invalidate,
            vt_decompression_session_wait_for_asynchronous_frames, vt_is_hardware_decode_supported,
            vt_set_property,
        },
        mac_vt_policy::VtDecodeRecoveryState,
    },
    color::{ColorSpace, Nv12Layout, P010Layout, nv12_planes_to_bgra_into, p010_to_bgra_into},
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

/// 单帧同步解码回调结果槽（通过 `source_frame_ref_con` 在调用栈上传递，零锁零堆分配）。
struct SyncDecodeSlot<'a> {
    status: OsStatus,
    width: u32,
    height: u32,
    bgra_out: Vec<u8>,
    convert_error: Option<AppError>,
    p010_scratch: &'a mut Vec<u8>,
    p010_u16_scratch: &'a mut Vec<u16>,
    delivered: bool,
}

/// macOS VideoToolbox 硬件视频解码器（H.264 / HEVC，支持 8-bit NV12 与 10-bit P010 → BGRA8）。
pub struct MacVtDecoder {
    session: Option<VtDecompressionSessionGuard>,
    format_desc: Option<CfRef>,
    codec: VideoCodecKind,
    current_hdr10: bool,
    param_cache: ParameterSetCache,
    recovery: VtDecodeRecoveryState,
    pending_idr_request: bool,
    avcc_scratch: Vec<u8>,
    p010_scratch: Vec<u8>,
    p010_u16_scratch: Vec<u16>,
}

// SAFETY: `MacVtDecoder` 由单一专用解码线程独占，回调以同步模式在调用线程直接返回。
unsafe impl Send for MacVtDecoder {}

impl MacVtDecoder {
    /// 创建 macOS VideoToolbox 硬件解码器，先探测本机是否支持对应编解码器的硬件解码。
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
            param_cache: ParameterSetCache::new(),
            recovery: VtDecodeRecoveryState::new(),
            pending_idr_request: false,
            avcc_scratch: Vec::with_capacity(256 * 1024),
            p010_scratch: Vec::new(),
            p010_u16_scratch: Vec::new(),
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

    /// 消费一次受 250ms 节流保护的上游 IDR 请求标记（供外层管线通知发送端补发关键帧）。
    pub fn take_idr_request(&mut self) -> bool {
        std::mem::take(&mut self.pending_idr_request)
    }

    /// 使用当前缓存的裸参数集与 HDR10 标志重建 `CMVideoFormatDescription` 和 `VTDecompressionSession`。
    fn recreate_session(&mut self, is_hdr10: bool) -> Result<(), AppError> {
        self.session = None;
        self.format_desc = None;

        let fmt = self.build_format_description()?;
        let use_p010 = is_hdr10 && self.codec == VideoCodecKind::Hevc;
        let pixel_format = if use_p010 {
            K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO
        } else {
            K_CV_PIXEL_FORMAT_TYPE_420V
        };

        let io_surface = CfDictBuilder::new(0)?;
        let mut dest_attrs = CfDictBuilder::new(2)?;
        let mut decoder_spec = CfDictBuilder::new(2)?;
        // SAFETY: 只读系统静态字符串常量。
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
        // SAFETY: 所有字典与格式描述在调用期间有效，输出会话立即交给 RAII 守卫。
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
        if status != 0 || raw_session.is_null() {
            return Err(AppError::Media(format!(
                "VTDecompressionSessionCreate 失败：OSStatus={status}, hdr10={is_hdr10}"
            )));
        }

        // SAFETY: 系统静态键只读。
        unsafe {
            let rt_st = vt_set_property(raw_session, K_VT_DECOMP_PROP_REAL_TIME, K_CF_BOOLEAN_TRUE);
            if rt_st != 0 {
                warn!(status = rt_st, "VideoToolbox 解码会话拒绝 RealTime 属性");
            }
        }

        self.format_desc = Some(fmt);
        self.session = Some(VtDecompressionSessionGuard { raw: raw_session });
        self.current_hdr10 = is_hdr10;
        info!(
            codec = ?self.codec,
            hdr10 = is_hdr10,
            "Apple VideoToolbox 硬件解码会话就绪"
        );
        Ok(())
    }

    /// 从缓存的 H.264（SPS/PPS）或 HEVC（VPS/SPS/PPS）裸 NAL 载荷构建 `CMVideoFormatDescription`。
    fn build_format_description(&self) -> Result<CfRef, AppError> {
        let mut fmt_out: CmFormatDescriptionRef = ptr::null();
        let status = match self.codec {
            VideoCodecKind::H264 => {
                let (Some(sps), Some(pps)) =
                    (self.param_cache.raw_sps(), self.param_cache.raw_pps())
                else {
                    return Err(AppError::Media("缺少 H.264 SPS/PPS 参数集".to_owned()));
                };
                let ptrs = [sps.as_ptr(), pps.as_ptr()];
                let sizes = [sps.len(), pps.len()];
                // SAFETY: `ptrs` 与 `sizes` 长度一致且切片有效，4 字节 NAL 长度头与 AVCC 一致。
                unsafe {
                    cm_video_format_description_create_from_h264_parameter_sets(
                        K_CF_ALLOCATOR_DEFAULT,
                        2,
                        ptrs.as_ptr(),
                        sizes.as_ptr(),
                        4,
                        &mut fmt_out,
                    )
                }
            }
            VideoCodecKind::Hevc => {
                let (Some(vps), Some(sps), Some(pps)) = (
                    self.param_cache.raw_vps(),
                    self.param_cache.raw_sps(),
                    self.param_cache.raw_pps(),
                ) else {
                    return Err(AppError::Media("缺少 HEVC VPS/SPS/PPS 参数集".to_owned()));
                };
                let ptrs = [vps.as_ptr(), sps.as_ptr(), pps.as_ptr()];
                let sizes = [vps.len(), sps.len(), pps.len()];
                // SAFETY: `ptrs` 与 `sizes` 长度一致且切片有效，4 字节 NAL 长度头与 HVCC 一致。
                unsafe {
                    cm_video_format_description_create_from_hevc_parameter_sets(
                        K_CF_ALLOCATOR_DEFAULT,
                        3,
                        ptrs.as_ptr(),
                        sizes.as_ptr(),
                        4,
                        ptr::null(),
                        &mut fmt_out,
                    )
                }
            }
            VideoCodecKind::Av1 => {
                return Err(AppError::Media("VideoToolbox 不支持 AV1 解码".to_owned()));
            }
        };

        if status != 0 || fmt_out.is_null() {
            return Err(AppError::Media(format!(
                "创建 CMVideoFormatDescription 失败：OSStatus={status}"
            )));
        }
        CfRef::from_owned(fmt_out)
            .ok_or_else(|| AppError::Media("CMVideoFormatDescription 返回空句柄".to_owned()))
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
                if let Err(err) = self.recreate_session(self.current_hdr10) {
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
}

impl VideoDecoder for MacVtDecoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let now = Instant::now();
        let flags = packet.header.frame_flags().unwrap_or_default();
        let is_hdr10 = flags.is_hdr10();

        self.avcc_scratch.clear();
        let update = self.param_cache.extract_and_strip_to_avcc(
            self.codec,
            &packet.payload,
            &mut self.avcc_scratch,
        )?;

        if (update.changed || self.session.is_none() || self.current_hdr10 != is_hdr10)
            && update.complete
            && let Err(err) = self.recreate_session(is_hdr10)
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

        let mut slot = SyncDecodeSlot {
            status: 0,
            width: 0,
            height: 0,
            bgra_out: Vec::new(),
            convert_error: None,
            p010_scratch: &mut self.p010_scratch,
            p010_u16_scratch: &mut self.p010_u16_scratch,
            delivered: false,
        };

        let mut info_flags: u32 = 0;
        // SAFETY: `decode_flags = 0` 采用同步回调模式，`slot` 栈引用在调用返回前始终有效。
        let decode_status = unsafe {
            vt_decompression_session_decode_frame(
                session_raw,
                sample_buffer.as_mut_ptr(),
                0,
                (&raw mut slot).cast::<c_void>(),
                &mut info_flags,
            )
        };
        drop(sample_buffer);
        // 同步回调已结束，先拆出槽位结果释放对 `self.p010_scratch` / `self.p010_u16_scratch` 的可变借用，
        // 避免后续调用 `self.handle_decode_failure` 触发重复可变借用冲突。
        let SyncDecodeSlot {
            status: slot_status,
            width: slot_width,
            height: slot_height,
            bgra_out: slot_bgra_out,
            convert_error: slot_convert_error,
            delivered: slot_delivered,
            ..
        } = slot;

        if decode_status != 0 {
            self.handle_decode_failure(decode_status, Instant::now());
            return Ok(None);
        }
        if slot_status != 0 {
            self.handle_decode_failure(slot_status, Instant::now());
            return Ok(None);
        }
        if let Some(err) = slot_convert_error {
            return Err(err);
        }
        if !slot_delivered || slot_width == 0 || slot_height == 0 {
            return Ok(None);
        }

        self.recovery.on_decode_success();
        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: now.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width: slot_width,
            height: slot_height,
            stride: slot_width.saturating_mul(4),
            pixel_format: PixelFormat::Bgra8,
            data: slot_bgra_out,
        }))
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

/// 将 4 字节长度前缀 AVCC/HVCC 字节切片包装为 `CMSampleBuffer`（内含托管 `CMBlockBuffer`）。
fn build_avcc_sample_buffer(
    avcc: &[u8],
    format_desc: CmFormatDescriptionRef,
) -> Result<CfRef, AppError> {
    let total_size = avcc.len();
    let mut block_raw: CmBlockBufferRef = ptr::null_mut();
    // SAFETY: 分配 CoreMedia 托管内存块并拷贝 AVCC 数据。
    let s1 = unsafe {
        cm_block_buffer_create_with_memory_block(
            K_CF_ALLOCATOR_DEFAULT,
            ptr::null_mut(),
            total_size,
            K_CF_ALLOCATOR_DEFAULT,
            ptr::null(),
            0,
            total_size,
            0,
            &mut block_raw,
        )
    };
    if s1 != 0 || block_raw.is_null() {
        return Err(AppError::Media(format!(
            "CMBlockBufferCreateWithMemoryBlock 失败：OSStatus={s1}"
        )));
    }
    let block = CfRef::from_owned(block_raw as CfTypeRef)
        .ok_or_else(|| AppError::Media("CMBlockBuffer 为空".to_owned()))?;

    // SAFETY: `avcc.as_ptr()` 具有 `total_size` 可读字节，目标块长度同样为 `total_size`。
    let s2 = unsafe {
        cm_block_buffer_replace_data_bytes(
            avcc.as_ptr().cast::<c_void>(),
            block.as_mut_ptr(),
            0,
            total_size,
        )
    };
    if s2 != 0 {
        return Err(AppError::Media(format!(
            "CMBlockBufferReplaceDataBytes 失败：OSStatus={s2}"
        )));
    }

    let mut sample_raw: CmSampleBufferRef = ptr::null_mut();
    // SAFETY: `block`、`format_desc` 与 `total_size` 均有效，`sample_raw` 由 `CfRef` 接管释放。
    let s3 = unsafe {
        cm_sample_buffer_create_ready(
            K_CF_ALLOCATOR_DEFAULT,
            block.as_mut_ptr(),
            format_desc,
            1,
            0,
            ptr::null(),
            1,
            &total_size,
            &mut sample_raw,
        )
    };
    if s3 != 0 || sample_raw.is_null() {
        return Err(AppError::Media(format!(
            "CMSampleBufferCreateReady 失败：OSStatus={s3}"
        )));
    }
    CfRef::from_owned(sample_raw as CfTypeRef)
        .ok_or_else(|| AppError::Media("CMSampleBuffer 为空".to_owned()))
}

/// VideoToolbox 同步解码输出回调：锁定 `CVPixelBuffer` 并复用 `crate::color` 将 NV12 / P010 转为 BGRA8。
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
    // SAFETY: 同步解码模式下 `source_frame_ref_con` 指向调用方栈上的 `SyncDecodeSlot`。
    let slot = unsafe { &mut *source_frame_ref_con.cast::<SyncDecodeSlot<'_>>() };
    slot.status = status;
    if status != 0 || image_buffer.is_null() {
        return;
    }

    // SAFETY: 锁定 `image_buffer` 只读基址并在转换后配对解锁。
    let lock_st = unsafe {
        cv_pixel_buffer_lock_base_address(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY)
    };
    if lock_st != 0 {
        slot.convert_error = Some(AppError::Media(format!(
            "锁定解码 CVPixelBuffer 失败：status={lock_st}"
        )));
        return;
    }

    let conv = convert_decoded_pixel_buffer_to_bgra(
        image_buffer,
        slot.p010_scratch,
        slot.p010_u16_scratch,
        &mut slot.bgra_out,
    );

    // SAFETY: 与上方 `cv_pixel_buffer_lock_base_address` 配对解锁。
    unsafe { cv_pixel_buffer_unlock_base_address(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };

    match conv {
        Ok((w, h)) => {
            slot.width = w;
            slot.height = h;
            slot.delivered = true;
        }
        Err(err) => {
            slot.convert_error = Some(err);
        }
    }
}

/// 将已锁定的 VideoToolbox 输出 `CVPixelBuffer`（NV12 `420v`/`420f`、10-bit P010 `x420`/`xf20` 或 BGRA）
/// 转换为紧凑 BGRA8 缓冲并返回 `(width, height)`。
fn convert_decoded_pixel_buffer_to_bgra(
    pixel_buffer: CvPixelBufferRef,
    p010_scratch: &mut Vec<u8>,
    p010_u16_scratch: &mut Vec<u16>,
    dst_bgra: &mut Vec<u8>,
) -> Result<(u32, u32), AppError> {
    // SAFETY: 调用方已成功锁定 `pixel_buffer`。
    unsafe {
        let width = cv_pixel_buffer_get_width(pixel_buffer) as u32;
        let height = cv_pixel_buffer_get_height(pixel_buffer) as u32;
        let format = cv_pixel_buffer_get_pixel_format_type(pixel_buffer);
        let bgra_stride = width
            .checked_mul(4)
            .ok_or_else(|| AppError::Media("BGRA 步长溢出".to_owned()))?;

        match format {
            K_CV_PIXEL_FORMAT_TYPE_420V | K_CV_PIXEL_FORMAT_TYPE_420F => {
                let y_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 0);
                let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 1);
                let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 0) as u32;
                let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 1) as u32;
                let y_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 0);
                let uv_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 1);
                if y_ptr.is_null() || uv_ptr.is_null() {
                    return Err(AppError::Media(
                        "NV12 CVPixelBuffer 平面指针为空".to_owned(),
                    ));
                }
                let layout = Nv12Layout::with_strides(width, height, y_stride, uv_stride)?;
                let y_slice = std::slice::from_raw_parts(
                    y_ptr.cast::<u8>(),
                    (y_stride as usize).saturating_mul(y_rows),
                );
                let uv_slice = std::slice::from_raw_parts(
                    uv_ptr.cast::<u8>(),
                    (uv_stride as usize).saturating_mul(uv_rows),
                );
                let cs = if format == K_CV_PIXEL_FORMAT_TYPE_420F {
                    ColorSpace::Bt709Full
                } else {
                    ColorSpace::Bt709Limited
                };
                nv12_planes_to_bgra_into(y_slice, uv_slice, layout, cs, bgra_stride, dst_bgra)?;
                Ok((width, height))
            }
            K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO | K_CV_PIXEL_FORMAT_TYPE_P010_FULL => {
                let y_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 0);
                let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 1);
                let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 0) as u32;
                let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 1) as u32;
                let y_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 0);
                let uv_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 1);
                if y_ptr.is_null() || uv_ptr.is_null() {
                    return Err(AppError::Media(
                        "P010 CVPixelBuffer 平面指针为空".to_owned(),
                    ));
                }
                let layout = P010Layout::with_byte_strides(width, height, y_stride, uv_stride)?;
                let y_available = (y_stride as usize).saturating_mul(y_rows);
                let uv_available = (uv_stride as usize).saturating_mul(uv_rows);
                if y_available < layout.y_len || uv_available < layout.uv_len {
                    return Err(AppError::Media(
                        "P010 CVPixelBuffer 平面长度不足".to_owned(),
                    ));
                }
                p010_scratch.clear();
                p010_scratch.reserve(layout.total_len);
                p010_scratch.extend_from_slice(std::slice::from_raw_parts(
                    y_ptr.cast::<u8>(),
                    layout.y_len,
                ));
                p010_scratch.extend_from_slice(std::slice::from_raw_parts(
                    uv_ptr.cast::<u8>(),
                    layout.uv_len,
                ));
                let cs = if format == K_CV_PIXEL_FORMAT_TYPE_P010_FULL {
                    ColorSpace::Bt709Full
                } else {
                    ColorSpace::Bt709Limited
                };
                p010_to_bgra_into(
                    p010_scratch,
                    layout,
                    cs,
                    bgra_stride,
                    p010_u16_scratch,
                    dst_bgra,
                )?;
                Ok((width, height))
            }
            K_CV_PIXEL_FORMAT_TYPE_32BGRA => {
                let base = cv_pixel_buffer_get_base_address(pixel_buffer);
                let src_stride = cv_pixel_buffer_get_bytes_per_row(pixel_buffer);
                let row_bytes = bgra_stride as usize;
                if base.is_null() || src_stride < row_bytes {
                    return Err(AppError::Media(
                        "BGRA CVPixelBuffer 指针或步长异常".to_owned(),
                    ));
                }
                let src = std::slice::from_raw_parts(
                    base.cast::<u8>(),
                    src_stride.saturating_mul(height as usize),
                );
                dst_bgra.resize(row_bytes.saturating_mul(height as usize), 0);
                for row in 0..height as usize {
                    dst_bgra[row * row_bytes..(row + 1) * row_bytes]
                        .copy_from_slice(&src[row * src_stride..row * src_stride + row_bytes]);
                }
                Ok((width, height))
            }
            other => Err(AppError::Media(format!(
                "VideoToolbox 解码输出了未支持的像素格式 FourCC=0x{other:08X}"
            ))),
        }
    }
}
