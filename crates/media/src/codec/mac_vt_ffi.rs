//! macOS VideoToolbox / CoreMedia / CoreVideo / CoreFoundation 纯 Rust 薄 FFI 绑定与两阶段硬件探测：
//! 零新增第三方 crate，直接链接系统 Framework，提供 RAII CoreFoundation 句柄、字典构造器、
//! 像素缓冲填充工具及 `probe_macos_vt_codecs()` 硬件编解码探测入口。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

use std::{ffi::c_void, ptr};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, PixelFormat},
};
use nndesk_domain::VideoCodecKind;

use crate::{
    codec::mac_vt_policy::{VtColorPrimaries, VtColorimetry, VtTransferFunction, VtYCbCrMatrix},
    color::{ColorSpace, I420Layout, Nv12Layout, bgra_to_nv12_into, i420_to_nv12_into},
};

pub type OsStatus = i32;
pub type CfTypeRef = *const c_void;
pub type CfAllocatorRef = *const c_void;
pub type CfStringRef = *const c_void;
pub type CfBooleanRef = *const c_void;
pub type CfNumberRef = *const c_void;
pub type CfArrayRef = *const c_void;
pub type CfDictionaryRef = *const c_void;
pub type CfMutableDictionaryRef = *mut c_void;
pub type CvPixelBufferRef = *mut c_void;
pub type CmFormatDescriptionRef = *const c_void;
pub type CmBlockBufferRef = *mut c_void;
pub type CmSampleBufferRef = *mut c_void;
pub type VtCompressionSessionRef = *mut c_void;
pub type VtDecompressionSessionRef = *mut c_void;

/// `CFNumberType::kCFNumberSInt32Type`。
pub const K_CF_NUMBER_SINT32_TYPE: isize = 3;
/// `CFNumberType::kCFNumberSInt64Type`。
pub const K_CF_NUMBER_SINT64_TYPE: isize = 4;

/// CoreMedia H.264 编解码 FourCC（`avc1`）。
pub const K_CM_VIDEO_CODEC_TYPE_H264: u32 = u32::from_be_bytes(*b"avc1");
/// CoreMedia HEVC 编解码 FourCC（`hvc1`）。
pub const K_CM_VIDEO_CODEC_TYPE_HEVC: u32 = u32::from_be_bytes(*b"hvc1");

/// CoreVideo 像素格式 FourCC：32-bit BGRA（`BGRA`）。
pub const K_CV_PIXEL_FORMAT_TYPE_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");
/// CoreVideo 像素格式 FourCC：8-bit NV12 Video Range（`420v`）。
pub const K_CV_PIXEL_FORMAT_TYPE_420V: u32 = u32::from_be_bytes(*b"420v");
/// CoreVideo 像素格式 FourCC：8-bit NV12 Full Range（`420f`）。
pub const K_CV_PIXEL_FORMAT_TYPE_420F: u32 = u32::from_be_bytes(*b"420f");
/// CoreVideo 像素格式 FourCC：10-bit P010 Video Range（`x420`）。
pub const K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO: u32 = u32::from_be_bytes(*b"x420");
/// CoreVideo 像素格式 FourCC：10-bit P010 Full Range（`xf20`）。
pub const K_CV_PIXEL_FORMAT_TYPE_P010_FULL: u32 = u32::from_be_bytes(*b"xf20");

/// `kCVPixelBufferLock_ReadOnly`。
pub const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
/// `kVTEncodeInfo_FrameDropped`。
pub const K_VT_ENCODE_INFO_FRAME_DROPPED: u32 = 1 << 1;

/// CoreMedia `CMTime` ABI 布局（24 字节）。
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CmTime {
    pub value: i64,
    pub timescale: i32,
    pub flags: u32,
    pub epoch: i64,
}

/// CoreMedia 无效时间戳常量（与 `kCMTimeInvalid` 位表示完全一致）。
pub const CM_TIME_INVALID: CmTime = CmTime {
    value: 0,
    timescale: 0,
    flags: 0,
    epoch: 0,
};

/// CoreMedia `CMVideoDimensions` ABI 布局。
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CmVideoDimensions {
    pub width: i32,
    pub height: i32,
}

/// VideoToolbox 编码输出回调签名。
pub type VtCompressionOutputCallback = unsafe extern "C" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    sample_buffer: CmSampleBufferRef,
);

/// VideoToolbox 解码输出回调签名。
pub type VtDecompressionOutputCallback = unsafe extern "C" fn(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    image_buffer: CvPixelBufferRef,
    presentation_timestamp: CmTime,
    presentation_duration: CmTime,
);

/// VideoToolbox 解码回调注册结构（`VTDecompressionOutputCallbackRecord`）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VtDecompressionOutputCallbackRecord {
    pub decompression_output_callback: Option<VtDecompressionOutputCallback>,
    pub decompression_output_ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kCFAllocatorDefault"]
    pub static K_CF_ALLOCATOR_DEFAULT: CfAllocatorRef;
    #[link_name = "kCFBooleanTrue"]
    pub static K_CF_BOOLEAN_TRUE: CfBooleanRef;
    #[link_name = "kCFBooleanFalse"]
    pub static K_CF_BOOLEAN_FALSE: CfBooleanRef;
    #[link_name = "kCFTypeDictionaryKeyCallBacks"]
    pub static K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS: u8;
    #[link_name = "kCFTypeDictionaryValueCallBacks"]
    pub static K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS: u8;
    #[link_name = "kCFTypeArrayCallBacks"]
    pub static K_CF_TYPE_ARRAY_CALL_BACKS: u8;

    #[link_name = "CFRelease"]
    pub fn cf_release(cf: CfTypeRef);
    #[link_name = "CFBooleanGetValue"]
    pub fn cf_boolean_get_value(boolean: CfBooleanRef) -> u8;
    #[link_name = "CFNumberCreate"]
    pub fn cf_number_create(
        allocator: CfAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CfNumberRef;
    #[link_name = "CFDictionaryCreateMutable"]
    pub fn cf_dictionary_create_mutable(
        allocator: CfAllocatorRef,
        capacity: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CfMutableDictionaryRef;
    #[link_name = "CFDictionarySetValue"]
    pub fn cf_dictionary_set_value(
        the_dict: CfMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    #[link_name = "CFDictionaryGetValue"]
    pub fn cf_dictionary_get_value(the_dict: CfDictionaryRef, key: *const c_void) -> *const c_void;
    #[link_name = "CFArrayCreate"]
    pub fn cf_array_create(
        allocator: CfAllocatorRef,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const c_void,
    ) -> CfArrayRef;
    #[link_name = "CFArrayGetCount"]
    pub fn cf_array_get_count(the_array: CfArrayRef) -> isize;
    #[link_name = "CFArrayGetValueAtIndex"]
    pub fn cf_array_get_value_at_index(the_array: CfArrayRef, idx: isize) -> *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kCVPixelBufferPixelFormatTypeKey"]
    pub static K_CV_PIXEL_BUFFER_PIXEL_FORMAT_TYPE_KEY: CfStringRef;
    #[link_name = "kCVPixelBufferIOSurfacePropertiesKey"]
    pub static K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY: CfStringRef;
    #[link_name = "kCVImageBufferColorPrimaries_ITU_R_709_2"]
    pub static K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_709_2: CfStringRef;
    #[link_name = "kCVImageBufferColorPrimaries_SMPTE_C"]
    pub static K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_SMPTE_C: CfStringRef;
    #[link_name = "kCVImageBufferColorPrimaries_ITU_R_2020"]
    pub static K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_2020: CfStringRef;
    #[link_name = "kCVImageBufferTransferFunction_ITU_R_709_2"]
    pub static K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_ITU_R_709_2: CfStringRef;
    #[link_name = "kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ"]
    pub static K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_SMPTE_ST_2084_PQ: CfStringRef;
    #[link_name = "kCVImageBufferYCbCrMatrix_ITU_R_709_2"]
    pub static K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_709_2: CfStringRef;
    #[link_name = "kCVImageBufferYCbCrMatrix_ITU_R_601_4"]
    pub static K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_601_4: CfStringRef;
    #[link_name = "kCVImageBufferYCbCrMatrix_ITU_R_2020"]
    pub static K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_2020: CfStringRef;

    #[link_name = "CVPixelBufferCreate"]
    pub fn cv_pixel_buffer_create(
        allocator: CfAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CfDictionaryRef,
        pixel_buffer_out: *mut CvPixelBufferRef,
    ) -> i32;
    #[link_name = "CVPixelBufferLockBaseAddress"]
    pub fn cv_pixel_buffer_lock_base_address(
        pixel_buffer: CvPixelBufferRef,
        lock_flags: u64,
    ) -> i32;
    #[link_name = "CVPixelBufferUnlockBaseAddress"]
    pub fn cv_pixel_buffer_unlock_base_address(
        pixel_buffer: CvPixelBufferRef,
        unlock_flags: u64,
    ) -> i32;
    #[link_name = "CVPixelBufferGetWidth"]
    pub fn cv_pixel_buffer_get_width(pixel_buffer: CvPixelBufferRef) -> usize;
    #[link_name = "CVPixelBufferGetHeight"]
    pub fn cv_pixel_buffer_get_height(pixel_buffer: CvPixelBufferRef) -> usize;
    #[link_name = "CVPixelBufferGetPixelFormatType"]
    pub fn cv_pixel_buffer_get_pixel_format_type(pixel_buffer: CvPixelBufferRef) -> u32;
    #[link_name = "CVPixelBufferGetBaseAddress"]
    pub fn cv_pixel_buffer_get_base_address(pixel_buffer: CvPixelBufferRef) -> *mut c_void;
    #[link_name = "CVPixelBufferGetBytesPerRow"]
    pub fn cv_pixel_buffer_get_bytes_per_row(pixel_buffer: CvPixelBufferRef) -> usize;
    #[link_name = "CVPixelBufferGetBaseAddressOfPlane"]
    pub fn cv_pixel_buffer_get_base_address_of_plane(
        pixel_buffer: CvPixelBufferRef,
        plane_index: usize,
    ) -> *mut c_void;
    #[link_name = "CVPixelBufferGetBytesPerRowOfPlane"]
    pub fn cv_pixel_buffer_get_bytes_per_row_of_plane(
        pixel_buffer: CvPixelBufferRef,
        plane_index: usize,
    ) -> usize;
    #[link_name = "CVPixelBufferGetHeightOfPlane"]
    pub fn cv_pixel_buffer_get_height_of_plane(
        pixel_buffer: CvPixelBufferRef,
        plane_index: usize,
    ) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kCMSampleAttachmentKey_NotSync"]
    pub static K_CM_SAMPLE_ATTACHMENT_KEY_NOT_SYNC: CfStringRef;

    #[link_name = "CMTimeMake"]
    pub fn cm_time_make(value: i64, timescale: i32) -> CmTime;
    #[link_name = "CMSampleBufferGetFormatDescription"]
    pub fn cm_sample_buffer_get_format_description(
        sbuf: CmSampleBufferRef,
    ) -> CmFormatDescriptionRef;
    #[link_name = "CMSampleBufferGetDataBuffer"]
    pub fn cm_sample_buffer_get_data_buffer(sbuf: CmSampleBufferRef) -> CmBlockBufferRef;
    #[link_name = "CMSampleBufferGetSampleAttachmentsArray"]
    pub fn cm_sample_buffer_get_sample_attachments_array(
        sbuf: CmSampleBufferRef,
        create_if_necessary: u8,
    ) -> CfArrayRef;
    #[link_name = "CMSampleBufferCreateReady"]
    pub fn cm_sample_buffer_create_ready(
        allocator: CfAllocatorRef,
        data_buffer: CmBlockBufferRef,
        format_description: CmFormatDescriptionRef,
        sample_count: isize,
        sample_timing_entry_count: isize,
        sample_timing_array: *const c_void,
        sample_size_entry_count: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CmSampleBufferRef,
    ) -> OsStatus;
    #[link_name = "CMFormatDescriptionGetMediaSubType"]
    pub fn cm_format_description_get_media_sub_type(desc: CmFormatDescriptionRef) -> u32;
    #[link_name = "CMVideoFormatDescriptionGetH264ParameterSetAtIndex"]
    pub fn cm_video_format_description_get_h264_parameter_set_at_index(
        video_desc: CmFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OsStatus;
    #[link_name = "CMVideoFormatDescriptionGetHEVCParameterSetAtIndex"]
    pub fn cm_video_format_description_get_hevc_parameter_set_at_index(
        video_desc: CmFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OsStatus;
    #[link_name = "CMVideoFormatDescriptionCreateFromH264ParameterSets"]
    pub fn cm_video_format_description_create_from_h264_parameter_sets(
        allocator: CfAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CmFormatDescriptionRef,
    ) -> OsStatus;
    #[link_name = "CMVideoFormatDescriptionCreateFromHEVCParameterSets"]
    pub fn cm_video_format_description_create_from_hevc_parameter_sets(
        allocator: CfAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        extensions: CfDictionaryRef,
        format_description_out: *mut CmFormatDescriptionRef,
    ) -> OsStatus;
    #[link_name = "CMBlockBufferGetDataPointer"]
    pub fn cm_block_buffer_get_data_pointer(
        the_buffer: CmBlockBufferRef,
        offset: usize,
        length_at_offset_out: *mut usize,
        total_length_out: *mut usize,
        data_pointer_out: *mut *mut u8,
    ) -> OsStatus;
    #[link_name = "CMBlockBufferCreateContiguous"]
    pub fn cm_block_buffer_create_contiguous(
        structure_allocator: CfAllocatorRef,
        source_buffer: CmBlockBufferRef,
        block_allocator: CfAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CmBlockBufferRef,
    ) -> OsStatus;
    #[link_name = "CMBlockBufferCreateWithMemoryBlock"]
    pub fn cm_block_buffer_create_with_memory_block(
        structure_allocator: CfAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CfAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CmBlockBufferRef,
    ) -> OsStatus;
    #[link_name = "CMBlockBufferReplaceDataBytes"]
    pub fn cm_block_buffer_replace_data_bytes(
        source_bytes: *const c_void,
        destination_buffer: CmBlockBufferRef,
        offset_into_destination: usize,
        data_length: usize,
    ) -> OsStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder"]
    pub static K_VT_ENC_SPEC_ENABLE_HW: CfStringRef;
    #[link_name = "kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder"]
    pub static K_VT_ENC_SPEC_REQUIRE_HW: CfStringRef;
    #[link_name = "kVTVideoEncoderSpecification_EnableLowLatencyRateControl"]
    pub static K_VT_ENC_SPEC_ENABLE_LOW_LATENCY: CfStringRef;

    #[link_name = "kVTCompressionPropertyKey_RealTime"]
    pub static K_VT_COMP_PROP_REAL_TIME: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_AllowFrameReordering"]
    pub static K_VT_COMP_PROP_ALLOW_FRAME_REORDERING: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_EnableLTR"]
    pub static K_VT_COMP_PROP_ENABLE_LTR: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_ProfileLevel"]
    pub static K_VT_COMP_PROP_PROFILE_LEVEL: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_AverageBitRate"]
    pub static K_VT_COMP_PROP_AVERAGE_BIT_RATE: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_DataRateLimits"]
    pub static K_VT_COMP_PROP_DATA_RATE_LIMITS: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_ExpectedFrameRate"]
    pub static K_VT_COMP_PROP_EXPECTED_FRAME_RATE: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_MaxKeyFrameInterval"]
    pub static K_VT_COMP_PROP_MAX_KEY_FRAME_INTERVAL: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_ColorPrimaries"]
    pub static K_VT_COMP_PROP_COLOR_PRIMARIES: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_TransferFunction"]
    pub static K_VT_COMP_PROP_TRANSFER_FUNCTION: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_YCbCrMatrix"]
    pub static K_VT_COMP_PROP_YCBCR_MATRIX: CfStringRef;
    #[link_name = "kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder"]
    pub static K_VT_COMP_PROP_USING_HW_ENCODER: CfStringRef;
    #[link_name = "kVTEncodeFrameOptionKey_ForceKeyFrame"]
    pub static K_VT_ENCODE_FRAME_OPTION_FORCE_KEY_FRAME: CfStringRef;

    #[link_name = "kVTProfileLevel_H264_High_AutoLevel"]
    pub static K_VT_PROFILE_H264_HIGH_AUTO: CfStringRef;
    #[link_name = "kVTProfileLevel_H264_Baseline_AutoLevel"]
    pub static K_VT_PROFILE_H264_BASELINE_AUTO: CfStringRef;
    #[link_name = "kVTProfileLevel_HEVC_Main_AutoLevel"]
    pub static K_VT_PROFILE_HEVC_MAIN_AUTO: CfStringRef;
    #[link_name = "kVTProfileLevel_HEVC_Main10_AutoLevel"]
    pub static K_VT_PROFILE_HEVC_MAIN10_AUTO: CfStringRef;

    #[link_name = "kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder"]
    pub static K_VT_DEC_SPEC_ENABLE_HW: CfStringRef;
    #[link_name = "kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder"]
    pub static K_VT_DEC_SPEC_REQUIRE_HW: CfStringRef;
    #[link_name = "kVTDecompressionPropertyKey_RealTime"]
    pub static K_VT_DECOMP_PROP_REAL_TIME: CfStringRef;

    #[link_name = "VTCompressionSessionCreate"]
    pub fn vt_compression_session_create(
        allocator: CfAllocatorRef,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CfDictionaryRef,
        source_image_buffer_attributes: CfDictionaryRef,
        compressed_data_allocator: CfAllocatorRef,
        output_callback: Option<VtCompressionOutputCallback>,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VtCompressionSessionRef,
    ) -> OsStatus;
    #[link_name = "VTCompressionSessionPrepareToEncodeFrames"]
    pub fn vt_compression_session_prepare_to_encode_frames(
        session: VtCompressionSessionRef,
    ) -> OsStatus;
    #[link_name = "VTCompressionSessionEncodeFrame"]
    pub fn vt_compression_session_encode_frame(
        session: VtCompressionSessionRef,
        image_buffer: CvPixelBufferRef,
        presentation_timestamp: CmTime,
        duration: CmTime,
        frame_properties: CfDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OsStatus;
    #[link_name = "VTCompressionSessionCompleteFrames"]
    pub fn vt_compression_session_complete_frames(
        session: VtCompressionSessionRef,
        complete_until_presentation_timestamp: CmTime,
    ) -> OsStatus;
    #[link_name = "VTCompressionSessionInvalidate"]
    pub fn vt_compression_session_invalidate(session: VtCompressionSessionRef);
    #[link_name = "VTCopySupportedPropertyDictionaryForEncoder"]
    pub fn vt_copy_supported_property_dictionary_for_encoder(
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CfDictionaryRef,
        encoder_id_out: *mut CfStringRef,
        supported_properties_out: *mut CfDictionaryRef,
    ) -> OsStatus;
    #[link_name = "VTSessionSetProperty"]
    pub fn vt_session_set_property(
        session: *mut c_void,
        property_key: CfStringRef,
        property_value: CfTypeRef,
    ) -> OsStatus;
    #[link_name = "VTSessionCopyProperty"]
    pub fn vt_session_copy_property(
        session: *mut c_void,
        property_key: CfStringRef,
        allocator: CfAllocatorRef,
        property_value_out: *mut CfTypeRef,
    ) -> OsStatus;
    #[link_name = "VTIsHardwareDecodeSupported"]
    pub fn vt_is_hardware_decode_supported(codec_type: u32) -> u8;
    #[link_name = "VTDecompressionSessionCreate"]
    pub fn vt_decompression_session_create(
        allocator: CfAllocatorRef,
        video_format_description: CmFormatDescriptionRef,
        video_decoder_specification: CfDictionaryRef,
        destination_image_buffer_attributes: CfDictionaryRef,
        output_callback: *const VtDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VtDecompressionSessionRef,
    ) -> OsStatus;
    #[link_name = "VTDecompressionSessionDecodeFrame"]
    pub fn vt_decompression_session_decode_frame(
        session: VtDecompressionSessionRef,
        sample_buffer: CmSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OsStatus;
    #[link_name = "VTDecompressionSessionWaitForAsynchronousFrames"]
    pub fn vt_decompression_session_wait_for_asynchronous_frames(
        session: VtDecompressionSessionRef,
    ) -> OsStatus;
    #[link_name = "VTDecompressionSessionInvalidate"]
    pub fn vt_decompression_session_invalidate(session: VtDecompressionSessionRef);
}

/// CoreFoundation 引用计数对象 RAII 守卫：析构时自动调用 `CFRelease`，杜绝任意早退路径泄漏。
pub struct CfRef {
    ptr: CfTypeRef,
}

impl CfRef {
    /// 接管已拥有引用计数（Create/Copy 规则）的 CoreFoundation 指针；空指针返回 `None`。
    pub fn from_owned(ptr: CfTypeRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self { ptr })
        }
    }

    /// 返回底层只读指针。
    pub fn as_ptr(&self) -> CfTypeRef {
        self.ptr
    }

    /// 返回底层可变指针（用于 `CVPixelBufferRef` / `CMBlockBufferRef` / `CMSampleBufferRef`）。
    pub fn as_mut_ptr(&self) -> *mut c_void {
        self.ptr as *mut c_void
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` 为本守卫独占持有的有效 CoreFoundation 对象。
            unsafe { cf_release(self.ptr) };
        }
    }
}

/// `CFMutableDictionary` 轻量构造器，自动释放所有临时 `CFNumber` 值与字典本身。
pub struct CfDictBuilder {
    dict: CfMutableDictionaryRef,
}

impl CfDictBuilder {
    /// 创建带标准 `kCFTypeDictionary*CallBacks` 的可变字典。
    pub fn new(capacity: isize) -> Result<Self, AppError> {
        // SAFETY: 传入标准系统分配器与回调函数表地址。
        let dict = unsafe {
            cf_dictionary_create_mutable(
                K_CF_ALLOCATOR_DEFAULT,
                capacity,
                (&raw const K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS).cast::<c_void>(),
                (&raw const K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS).cast::<c_void>(),
            )
        };
        if dict.is_null() {
            return Err(AppError::Media("创建 CFMutableDictionary 失败".to_owned()));
        }
        Ok(Self { dict })
    }

    /// 写入原始 `CFTypeRef` 键值（字典内部会自动 `CFRetain`）。
    pub(crate) fn set_raw(&mut self, key: CfStringRef, value: CfTypeRef) {
        // SAFETY: `self.dict` 有效且键值均为有效 CoreFoundation 对象。
        unsafe { cf_dictionary_set_value(self.dict, key, value) };
    }

    /// 写入布尔键值。
    pub fn set_bool(&mut self, key: CfStringRef, value: bool) {
        // SAFETY: `K_CF_BOOLEAN_TRUE/FALSE` 为只读系统静态常量。
        let cf_bool = unsafe {
            if value {
                K_CF_BOOLEAN_TRUE
            } else {
                K_CF_BOOLEAN_FALSE
            }
        };
        self.set_raw(key, cf_bool);
    }

    /// 写入 32 位整型键值（以 `kCFNumberSInt32Type` 封装并在写入字典后释放临时引用）。
    pub fn set_i32(&mut self, key: CfStringRef, value: i32) -> Result<(), AppError> {
        let num = create_cf_i32(value)?;
        self.set_raw(key, num.as_ptr());
        Ok(())
    }

    /// 返回只读字典指针供 VideoToolbox / CoreVideo API 消费。
    pub fn as_dict(&self) -> CfDictionaryRef {
        self.dict as CfDictionaryRef
    }
}

impl Drop for CfDictBuilder {
    fn drop(&mut self) {
        if !self.dict.is_null() {
            // SAFETY: `self.dict` 由 `CFDictionaryCreateMutable` 创建且归本实例独占。
            unsafe { cf_release(self.dict as CfTypeRef) };
        }
    }
}

/// 构造托管 `CFNumber`（`SInt32`）。
pub fn create_cf_i32(value: i32) -> Result<CfRef, AppError> {
    // SAFETY: `&value` 指向有效 `i32`，类型与 `K_CF_NUMBER_SINT32_TYPE` 精确匹配。
    let ptr = unsafe {
        cf_number_create(
            K_CF_ALLOCATOR_DEFAULT,
            K_CF_NUMBER_SINT32_TYPE,
            (&raw const value).cast::<c_void>(),
        )
    };
    CfRef::from_owned(ptr).ok_or_else(|| AppError::Media("创建 CFNumber(i32) 失败".to_owned()))
}

/// 构造托管 `CFNumber`（`SInt64`）。
pub fn create_cf_i64(value: i64) -> Result<CfRef, AppError> {
    // SAFETY: `&value` 指向有效 `i64`，类型与 `K_CF_NUMBER_SINT64_TYPE` 精确匹配。
    let ptr = unsafe {
        cf_number_create(
            K_CF_ALLOCATOR_DEFAULT,
            K_CF_NUMBER_SINT64_TYPE,
            (&raw const value).cast::<c_void>(),
        )
    };
    CfRef::from_owned(ptr).ok_or_else(|| AppError::Media("创建 CFNumber(i64) 失败".to_owned()))
}

/// 将领域层 `VideoCodecKind` 映射为 CoreMedia FourCC（AV1 在 VideoToolbox 编码侧不支持）。
pub const fn vt_codec_type(codec: VideoCodecKind) -> Option<u32> {
    match codec {
        VideoCodecKind::H264 => Some(K_CM_VIDEO_CODEC_TYPE_H264),
        VideoCodecKind::Hevc => Some(K_CM_VIDEO_CODEC_TYPE_HEVC),
        VideoCodecKind::Av1 => None,
    }
}

/// 为 VideoToolbox 会话写入 `CFTypeRef` 属性。
pub(crate) fn vt_set_property(
    session: *mut c_void,
    key: CfStringRef,
    value: CfTypeRef,
) -> OsStatus {
    // SAFETY: 调用方保证 `session`、`key`、`value` 为有效 CoreFoundation / VT 句柄。
    unsafe { vt_session_set_property(session, key, value) }
}

/// 为 VideoToolbox 会话写入 `i32` 属性。
pub fn vt_set_i32_property(session: *mut c_void, key: CfStringRef, value: i32) -> OsStatus {
    match create_cf_i32(value) {
        Ok(num) => vt_set_property(session, key, num.as_ptr()),
        Err(_) => -1,
    }
}

/// 为标准速率控制会话配置 1 秒滑动字节上限 `DataRateLimits = [bytes_per_sec, 1]`。
pub fn vt_set_data_rate_limit(session: *mut c_void, bytes_per_sec: i64) -> OsStatus {
    let Ok(bytes_num) = create_cf_i64(bytes_per_sec) else {
        return -1;
    };
    let Ok(seconds_num) = create_cf_i64(1) else {
        return -1;
    };
    let values = [bytes_num.as_ptr(), seconds_num.as_ptr()];
    // SAFETY: `values` 含 2 个有效 `CFNumberRef`，回调表为系统标准 `kCFTypeArrayCallBacks`。
    let arr_ptr = unsafe {
        cf_array_create(
            K_CF_ALLOCATOR_DEFAULT,
            values.as_ptr(),
            2,
            (&raw const K_CF_TYPE_ARRAY_CALL_BACKS).cast::<c_void>(),
        )
    };
    let Some(array) = CfRef::from_owned(arr_ptr) else {
        return -1;
    };
    // SAFETY: `K_VT_COMP_PROP_DATA_RATE_LIMITS` 为系统静态字符串常量。
    let key = unsafe { K_VT_COMP_PROP_DATA_RATE_LIMITS };
    vt_set_property(session, key, array.as_ptr())
}

/// 将策略层 `VtColorimetry` 映射为 CoreVideo 三个 VUI 常量指针 `(primaries, transfer, matrix)`。
pub fn vt_colorimetry_refs(colorimetry: VtColorimetry) -> (CfStringRef, CfStringRef, CfStringRef) {
    // SAFETY: 所有 `kCVImageBuffer*` 均为只读系统框架静态常量。
    unsafe {
        let primaries = match colorimetry.primaries {
            VtColorPrimaries::ItuR709 => K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_709_2,
            VtColorPrimaries::SmpteC => K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_SMPTE_C,
            VtColorPrimaries::ItuR2020 => K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_2020,
        };
        let transfer = match colorimetry.transfer {
            VtTransferFunction::ItuR709 => K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_ITU_R_709_2,
            VtTransferFunction::SmpteSt2084Pq => {
                K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_SMPTE_ST_2084_PQ
            }
        };
        let matrix = match colorimetry.matrix {
            VtYCbCrMatrix::ItuR709 => K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_709_2,
            VtYCbCrMatrix::ItuR601 => K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_601_4,
            VtYCbCrMatrix::ItuR2020 => K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_2020,
        };
        (primaries, transfer, matrix)
    }
}

/// 将采集帧（BGRA / NV12 / I420 / P010）封装到 `CVPixelBuffer` 中供 VideoToolbox 硬件编码消费，
/// 自动复用外部 `nv12_scratch` 避免每帧堆分配，并严格按 CoreVideo 每平面 `BytesPerRow` 逐行拷贝。
pub fn create_pixel_buffer_from_frame(
    frame: &CapturedFrame,
    expect_10bit: bool,
    nv12_scratch: &mut Vec<u8>,
) -> Result<CfRef, AppError> {
    let width = frame.width;
    let height = frame.height;
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "VideoToolbox 输入帧要求正偶数分辨率，实际为 {width}x{height}"
        )));
    }

    let use_p010 = expect_10bit && frame.pixel_format == PixelFormat::P010;
    let cv_format = if use_p010 {
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO
    } else {
        K_CV_PIXEL_FORMAT_TYPE_420V
    };

    let io_surface = CfDictBuilder::new(0)?;
    let mut attrs = CfDictBuilder::new(1)?;
    // SAFETY: 系统静态键常量只读访问。
    let io_key = unsafe { K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY };
    attrs.set_raw(io_key, io_surface.as_dict());
    drop(io_surface);

    let mut pb_raw: CvPixelBufferRef = ptr::null_mut();
    // SAFETY: 所有指针均有效，返回的 `pb_raw` 由 `CfRef` 独占接管释放。
    let status = unsafe {
        cv_pixel_buffer_create(
            K_CF_ALLOCATOR_DEFAULT,
            width as usize,
            height as usize,
            cv_format,
            attrs.as_dict(),
            &mut pb_raw,
        )
    };
    if status != 0 || pb_raw.is_null() {
        return Err(AppError::Media(format!(
            "CVPixelBufferCreate 失败：status={status}, {width}x{height}"
        )));
    }
    let pb = CfRef::from_owned(pb_raw as CfTypeRef)
        .ok_or_else(|| AppError::Media("CVPixelBufferCreate 返回空句柄".to_owned()))?;

    let src_bytes: &[u8] = if use_p010 {
        &frame.data
    } else {
        match frame.pixel_format {
            PixelFormat::Nv12 => &frame.data,
            PixelFormat::Bgra8 => {
                let layout = Nv12Layout::packed(width, height)?;
                bgra_to_nv12_into(
                    &frame.data,
                    frame.stride,
                    layout,
                    ColorSpace::Bt709Limited,
                    nv12_scratch,
                )?;
                nv12_scratch.as_slice()
            }
            PixelFormat::I420 => {
                let src_layout = I420Layout::packed(width, height)?;
                let dst_layout = Nv12Layout::packed(width, height)?;
                i420_to_nv12_into(&frame.data, src_layout, dst_layout, nv12_scratch)?;
                nv12_scratch.as_slice()
            }
            other => {
                return Err(AppError::Media(format!(
                    "VideoToolbox 编码器暂不支持直接输入 {other:?} 像素格式"
                )));
            }
        }
    };

    let row_bytes = if use_p010 {
        (width as usize) * 2
    } else {
        width as usize
    };
    let src_stride = match frame.pixel_format {
        PixelFormat::Nv12 | PixelFormat::P010 => (frame.stride as usize).max(row_bytes),
        _ => row_bytes,
    };
    let y_rows = height as usize;
    let uv_rows = y_rows / 2;
    let src_y_len = src_stride
        .checked_mul(y_rows)
        .ok_or_else(|| AppError::Media("源帧 Y 平面尺寸溢出".to_owned()))?;
    let src_uv_len = src_stride
        .checked_mul(uv_rows)
        .ok_or_else(|| AppError::Media("源帧 UV 平面尺寸溢出".to_owned()))?;
    if src_bytes.len() < src_y_len.saturating_add(src_uv_len) {
        return Err(AppError::Media(format!(
            "源帧双平面数据不足：actual={}, need={}",
            src_bytes.len(),
            src_y_len + src_uv_len
        )));
    }

    // SAFETY: 锁定 `CVPixelBuffer` 后按每平面真实 `BytesPerRow` 边界拷贝，结束后必配对解锁。
    let lock_st = unsafe { cv_pixel_buffer_lock_base_address(pb.as_mut_ptr(), 0) };
    if lock_st != 0 {
        return Err(AppError::Media(format!(
            "CVPixelBufferLockBaseAddress 失败：status={lock_st}"
        )));
    }

    let copy_result = copy_locked_biplanar_planes(
        pb.as_mut_ptr(),
        src_bytes,
        src_stride,
        src_y_len,
        row_bytes,
        y_rows,
        uv_rows,
    );

    // SAFETY: 与上方成功 `cv_pixel_buffer_lock_base_address` 配对解锁。
    unsafe { cv_pixel_buffer_unlock_base_address(pb.as_mut_ptr(), 0) };
    copy_result?;
    Ok(pb)
}

/// 将源帧双平面（NV12 或 P010）逐行写入已锁定的 `CVPixelBuffer` 两个平面。
fn copy_locked_biplanar_planes(
    pb: CvPixelBufferRef,
    src_bytes: &[u8],
    src_stride: usize,
    src_y_len: usize,
    row_bytes: usize,
    y_rows: usize,
    uv_rows: usize,
) -> Result<(), AppError> {
    // SAFETY: 调用方已完成 `CVPixelBufferLockBaseAddress` 且校验了源切片边界。
    unsafe {
        let dst_y_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 0);
        let dst_y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 0);
        let dst_uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 1);
        let dst_uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 1);
        if dst_y_ptr.is_null()
            || dst_uv_ptr.is_null()
            || dst_y_stride < row_bytes
            || dst_uv_stride < row_bytes
        {
            return Err(AppError::Media(
                "CVPixelBuffer 双平面指针或步长异常".to_owned(),
            ));
        }

        let (src_y, src_uv) = src_bytes.split_at(src_y_len);
        let dst_y = std::slice::from_raw_parts_mut(dst_y_ptr.cast::<u8>(), dst_y_stride * y_rows);
        for row in 0..y_rows {
            dst_y[row * dst_y_stride..row * dst_y_stride + row_bytes]
                .copy_from_slice(&src_y[row * src_stride..row * src_stride + row_bytes]);
        }

        let dst_uv =
            std::slice::from_raw_parts_mut(dst_uv_ptr.cast::<u8>(), dst_uv_stride * uv_rows);
        for row in 0..uv_rows {
            dst_uv[row * dst_uv_stride..row * dst_uv_stride + row_bytes]
                .copy_from_slice(&src_uv[row * src_stride..row * src_stride + row_bytes]);
        }
    }
    Ok(())
}

/// macOS VideoToolbox 硬件编解码探测结果摘要。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MacVtCodecSupport {
    pub h264_encoder: bool,
    pub hevc_encoder: bool,
    pub h264_decoder: bool,
    pub hevc_decoder: bool,
}

/// 两阶段探测本机 macOS VideoToolbox 硬件编解码可用性：
/// - 编码端先走 Path A（`VTCopySupportedPropertyDictionaryForEncoder` + `Enable`/`Require`），
///   失败时再走 Path B（以 1280×720 建立会话 + `PrepareToEncodeFrames` + 读取只读属性
///   `UsingHardwareAcceleratedVideoEncoder`）防止部分机型误判；
/// - 解码端调用 `VTIsHardwareDecodeSupported` 真实探测 H.264 与 HEVC 硬件解码。
pub fn probe_macos_vt_codecs() -> MacVtCodecSupport {
    MacVtCodecSupport {
        h264_encoder: probe_hardware_encoder_two_stage(K_CM_VIDEO_CODEC_TYPE_H264),
        hevc_encoder: probe_hardware_encoder_two_stage(K_CM_VIDEO_CODEC_TYPE_HEVC),
        // SAFETY: `VTIsHardwareDecodeSupported` 为线程安全纯查询 C API。
        h264_decoder: unsafe { vt_is_hardware_decode_supported(K_CM_VIDEO_CODEC_TYPE_H264) != 0 },
        hevc_decoder: unsafe { vt_is_hardware_decode_supported(K_CM_VIDEO_CODEC_TYPE_HEVC) != 0 },
    }
}

/// 按 Path A（属性表直查）→ Path B（会话级实测）两阶段确认指定编解码器是否存在硬件编码器。
fn probe_hardware_encoder_two_stage(codec_type: u32) -> bool {
    const PROBE_W: i32 = 1280;
    const PROBE_H: i32 = 720;

    // Path A: Enable + Require 快速属性字典查询
    if let Ok(mut spec) = CfDictBuilder::new(2) {
        // SAFETY: 静态字符串常量只读。
        unsafe {
            spec.set_bool(K_VT_ENC_SPEC_ENABLE_HW, true);
            spec.set_bool(K_VT_ENC_SPEC_REQUIRE_HW, true);
        }
        let mut out_id: CfStringRef = ptr::null();
        let mut out_props: CfDictionaryRef = ptr::null();
        // SAFETY: 所有输出指针有效，返回对象立即交给 `CfRef` 释放。
        let status = unsafe {
            vt_copy_supported_property_dictionary_for_encoder(
                PROBE_W,
                PROBE_H,
                codec_type,
                spec.as_dict(),
                &mut out_id,
                &mut out_props,
            )
        };
        let _id_guard = CfRef::from_owned(out_id);
        let _props_guard = CfRef::from_owned(out_props);
        if status == 0 {
            return true;
        }
    }

    // Path B: Enable-only 建会话 + PrepareToEncodeFrames + 读取 UsingHardwareAcceleratedVideoEncoder
    let Ok(mut enable_only) = CfDictBuilder::new(1) else {
        return false;
    };
    // SAFETY: 静态字符串常量只读。
    unsafe { enable_only.set_bool(K_VT_ENC_SPEC_ENABLE_HW, true) };

    let mut session: VtCompressionSessionRef = ptr::null_mut();
    // SAFETY: 无回调纯探测会话，结束前严格执行 `Invalidate -> CFRelease`。
    let create_st = unsafe {
        vt_compression_session_create(
            K_CF_ALLOCATOR_DEFAULT,
            PROBE_W,
            PROBE_H,
            codec_type,
            enable_only.as_dict(),
            ptr::null(),
            ptr::null(),
            None,
            ptr::null_mut(),
            &mut session,
        )
    };
    if create_st != 0 || session.is_null() {
        return false;
    }

    // SAFETY: `session` 为本函数独占创建的有效 `VTCompressionSessionRef`。
    unsafe {
        let prep_st = vt_compression_session_prepare_to_encode_frames(session);
        let mut hw = false;
        if prep_st == 0 {
            let mut using_hw: CfTypeRef = ptr::null();
            let copy_st = vt_session_copy_property(
                session,
                K_VT_COMP_PROP_USING_HW_ENCODER,
                K_CF_ALLOCATOR_DEFAULT,
                &mut using_hw,
            );
            if copy_st == 0
                && let Some(val) = CfRef::from_owned(using_hw)
            {
                hw = cf_boolean_get_value(val.as_ptr()) != 0;
            }
        }
        vt_compression_session_invalidate(session);
        cf_release(session as CfTypeRef);
        hw
    }
}
