//! macOS CoreMedia `CMSampleBuffer` / `CMBlockBuffer` / `CMVideoFormatDescription` 双向编解码样本打包与解包辅助模块：
//! 封装解码输入（4 字节长度前缀 AVCC/HVCC -> `CMSampleBuffer`、`CMVideoFormatDescription` 构造）
//! 与编码输出（`CMSampleBuffer` -> Annex-B 参数集内联提取，兼容非连续 `CMBlockBuffer`），供编解码器共享。
//!
//! @author kongweiguang

use std::{ffi::c_void, ptr};

use nndesk_application::AppError;
use nndesk_domain::VideoCodecKind;

use crate::codec::{
    annex_b::{ParameterSetCache, append_vt_sample_to_annex_b},
    mac_vt_ffi::{
        CfRef, CfTypeRef, CmBlockBufferRef, CmFormatDescriptionRef, CmSampleBufferRef,
        K_CF_ALLOCATOR_DEFAULT, K_CM_SAMPLE_ATTACHMENT_KEY_NOT_SYNC, K_CM_VIDEO_CODEC_TYPE_HEVC,
        K_VT_ENCODE_INFO_FRAME_DROPPED, OsStatus, cf_array_get_count, cf_array_get_value_at_index,
        cf_boolean_get_value, cf_dictionary_get_value, cm_block_buffer_create_contiguous,
        cm_block_buffer_create_with_memory_block, cm_block_buffer_get_data_pointer,
        cm_block_buffer_replace_data_bytes, cm_format_description_get_media_sub_type,
        cm_sample_buffer_create_ready, cm_sample_buffer_get_data_buffer,
        cm_sample_buffer_get_format_description, cm_sample_buffer_get_sample_attachments_array,
        cm_video_format_description_create_from_h264_parameter_sets,
        cm_video_format_description_create_from_hevc_parameter_sets,
        cm_video_format_description_get_h264_parameter_set_at_index,
        cm_video_format_description_get_hevc_parameter_set_at_index,
    },
};

/// 从缓存的 H.264（SPS/PPS）或 HEVC（VPS/SPS/PPS）裸 NAL 载荷构建 `CMVideoFormatDescription`。
pub(crate) fn build_video_format_description(
    codec: VideoCodecKind,
    param_cache: &ParameterSetCache,
) -> Result<CfRef, AppError> {
    let mut fmt_out: CmFormatDescriptionRef = ptr::null();
    let status = match codec {
        VideoCodecKind::H264 => {
            let (Some(sps), Some(pps)) = (param_cache.raw_sps(), param_cache.raw_pps()) else {
                return Err(AppError::Media("缺少 H.264 SPS/PPS 参数集".to_owned()));
            };
            let ptrs = [sps.as_ptr(), pps.as_ptr()];
            let sizes = [sps.len(), pps.len()];
            // SAFETY: `ptrs` 与 `sizes` 长度一致且切片有效。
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
                param_cache.raw_vps(),
                param_cache.raw_sps(),
                param_cache.raw_pps(),
            ) else {
                return Err(AppError::Media("缺少 HEVC VPS/SPS/PPS 参数集".to_owned()));
            };
            let ptrs = [vps.as_ptr(), sps.as_ptr(), pps.as_ptr()];
            let sizes = [vps.len(), sps.len(), pps.len()];
            // SAFETY: `ptrs` 与 `sizes` 长度一致且切片有效。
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

/// 将 4 字节长度前缀 AVCC/HVCC 字节切片包装为就绪 `CMSampleBuffer`（内含托管 `CMBlockBuffer`）。
pub(crate) fn build_avcc_sample_buffer(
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

    // SAFETY: 源与目标长度均为 `total_size`。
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
    // SAFETY: 参数均有效，`sample_raw` 由 `CfRef` 接管释放。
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

/// 检查 `CMSampleBuffer` 附件中的 `kCMSampleAttachmentKey_NotSync` 判断该帧是否为同步关键帧。
pub(crate) fn is_sample_buffer_sync(sample_buffer: CmSampleBufferRef) -> bool {
    // SAFETY: `sample_buffer` 为回调中有效的 `CMSampleBufferRef`。
    unsafe {
        let attachments = cm_sample_buffer_get_sample_attachments_array(sample_buffer, 0);
        if attachments.is_null() || cf_array_get_count(attachments) <= 0 {
            return true;
        }
        let dict = cf_array_get_value_at_index(attachments, 0);
        if dict.is_null() {
            return true;
        }
        let not_sync = cf_dictionary_get_value(dict, K_CM_SAMPLE_ATTACHMENT_KEY_NOT_SYNC);
        not_sync.is_null() || cf_boolean_get_value(not_sync) == 0
    }
}

/// 校验编码回调状态与丢帧标志，将样本提取为 Annex-B 并返回 `(is_sync, format_ptr_addr)`。
pub(crate) fn decode_vt_encoded_sample_to_annex_b(
    status: OsStatus,
    info_flags: u32,
    sample_buffer: CmSampleBufferRef,
    out: &mut Vec<u8>,
) -> Result<(bool, usize), AppError> {
    if status != 0 {
        return Err(AppError::Media(format!(
            "VideoToolbox 异步编码回调失败：OSStatus={status}"
        )));
    }
    if (info_flags & K_VT_ENCODE_INFO_FRAME_DROPPED) != 0 {
        return Err(AppError::Media(
            "VideoToolbox 编码器丢弃了当前帧（kVTEncodeInfo_FrameDropped）".to_owned(),
        ));
    }
    if sample_buffer.is_null() {
        return Err(AppError::Media(
            "VideoToolbox 无丢帧标志且未提供编码样本".to_owned(),
        ));
    }
    let is_sync = is_sample_buffer_sync(sample_buffer);
    // SAFETY: `sample_buffer` 已校验非空。
    let format = unsafe { cm_sample_buffer_get_format_description(sample_buffer) };
    if format.is_null() {
        return Err(AppError::Media(
            "VideoToolbox 输出 CMSampleBuffer 缺少 CMFormatDescription".to_owned(),
        ));
    }
    extract_sample_to_annex_b(sample_buffer, format, is_sync, out)?;
    Ok((is_sync, format as usize))
}

/// 从 `CMSampleBuffer` 提取 H.264/HEVC 参数集与（兼容非连续块的）AVCC/HVCC 字节流并写入标准 Annex-B 帧。
pub(crate) fn extract_sample_to_annex_b(
    sample_buffer: CmSampleBufferRef,
    format: CmFormatDescriptionRef,
    is_idr: bool,
    out: &mut Vec<u8>,
) -> Result<(), AppError> {
    // SAFETY: 调用方已校验 `sample_buffer` 与 `format` 非空。
    unsafe {
        let is_hevc =
            cm_format_description_get_media_sub_type(format) == K_CM_VIDEO_CODEC_TYPE_HEVC;
        let mut ps_count: usize = 0;
        let mut nal_len_size: i32 = 4;
        let mut dummy_ptr: *const u8 = ptr::null();
        let mut dummy_size: usize = 0;

        let count_st = if is_hevc {
            cm_video_format_description_get_hevc_parameter_set_at_index(
                format,
                0,
                &mut dummy_ptr,
                &mut dummy_size,
                &mut ps_count,
                &mut nal_len_size,
            )
        } else {
            cm_video_format_description_get_h264_parameter_set_at_index(
                format,
                0,
                &mut dummy_ptr,
                &mut dummy_size,
                &mut ps_count,
                &mut nal_len_size,
            )
        };
        if count_st != 0 {
            return Err(AppError::Media(format!(
                "读取 VideoToolbox 参数集数量失败：OSStatus={count_st}"
            )));
        }

        let mut param_slices: Vec<&[u8]> = Vec::new();
        if is_idr {
            param_slices.reserve(ps_count);
            for idx in 0..ps_count {
                let mut ps_ptr: *const u8 = ptr::null();
                let mut ps_size: usize = 0;
                let ps_st = if is_hevc {
                    cm_video_format_description_get_hevc_parameter_set_at_index(
                        format,
                        idx,
                        &mut ps_ptr,
                        &mut ps_size,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                } else {
                    cm_video_format_description_get_h264_parameter_set_at_index(
                        format,
                        idx,
                        &mut ps_ptr,
                        &mut ps_size,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                };
                if ps_st != 0 || ps_ptr.is_null() || ps_size == 0 {
                    return Err(AppError::Media(format!(
                        "读取 VideoToolbox 第 {idx} 项参数集失败：OSStatus={ps_st}"
                    )));
                }
                param_slices.push(std::slice::from_raw_parts(ps_ptr, ps_size));
            }
        }

        let block = cm_sample_buffer_get_data_buffer(sample_buffer);
        if block.is_null() {
            return Err(AppError::Media(
                "VideoToolbox 输出 CMSampleBuffer 缺少 CMBlockBuffer".to_owned(),
            ));
        }

        let mut data_ptr: *mut u8 = ptr::null_mut();
        let mut contiguous_len: usize = 0;
        let mut total_len: usize = 0;
        let mut contiguous_guard: Option<CfRef> = None;

        let mut st = cm_block_buffer_get_data_pointer(
            block,
            0,
            &mut contiguous_len,
            &mut total_len,
            &mut data_ptr,
        );
        if st != 0 || contiguous_len < total_len || data_ptr.is_null() {
            let mut contiguous_raw: CmBlockBufferRef = ptr::null_mut();
            let cont_st = cm_block_buffer_create_contiguous(
                K_CF_ALLOCATOR_DEFAULT,
                block,
                ptr::null(),
                ptr::null(),
                0,
                0,
                0,
                &mut contiguous_raw,
            );
            if cont_st != 0 || contiguous_raw.is_null() {
                return Err(AppError::Media(format!(
                    "CMBlockBufferCreateContiguous 失败：OSStatus={cont_st}"
                )));
            }
            let guard = CfRef::from_owned(contiguous_raw as CfTypeRef)
                .ok_or_else(|| AppError::Media("连续 CMBlockBuffer 为空".to_owned()))?;
            st = cm_block_buffer_get_data_pointer(
                guard.as_mut_ptr(),
                0,
                &mut contiguous_len,
                &mut total_len,
                &mut data_ptr,
            );
            if st != 0 || contiguous_len < total_len || data_ptr.is_null() {
                return Err(AppError::Media(format!(
                    "读取连续 CMBlockBuffer 数据指针失败：OSStatus={st}"
                )));
            }
            contiguous_guard = Some(guard);
        }

        let avcc_slice = std::slice::from_raw_parts(data_ptr, total_len);
        let nal_len_usize = usize::try_from(nal_len_size)
            .map_err(|_| AppError::Media(format!("非法 NAL 长度字段宽度：{nal_len_size}")))?;
        append_vt_sample_to_annex_b(&param_slices, avcc_slice, nal_len_usize, is_idr, out)?;
        drop(contiguous_guard);
        Ok(())
    }
}
