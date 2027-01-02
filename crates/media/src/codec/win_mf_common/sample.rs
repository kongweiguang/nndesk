//! Media Foundation 属性读取、`IMFMediaType` 构造与编码样本字节提取辅助（拆离自 `win_mf_common.rs`）。
//!
//! @author kongweiguang

use std::{mem::size_of, ptr};

use nndesk_session_core::AppError;
use windows::{
    Win32::Media::MediaFoundation::{
        IMFAttributes, IMFMediaType, IMFSample, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
        MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO,
        MF_MT_SUBTYPE, MFCreateMediaType, MFMediaType_Video, MFSampleExtension_CleanPoint,
        MFVideoInterlace_Progressive,
    },
    core::GUID,
};

use super::pack_u64;

/// 辅助读取 `IMFAttributes` 中的 `UINT32` 键值，缺失时返回 `None`。
pub fn get_attr_u32(attrs: &IMFAttributes, key: &GUID) -> Option<u32> {
    // SAFETY: 只读属性查询。
    unsafe { attrs.GetUINT32(key).ok() }
}

/// 辅助读取 `IMFAttributes` 中的 `UINT64` 键值，缺失时返回 `None`。
pub fn get_attr_u64(attrs: &IMFAttributes, key: &GUID) -> Option<u64> {
    // SAFETY: 只读属性查询。
    unsafe { attrs.GetUINT64(key).ok() }
}

/// 辅助安全读取固定大小结构体属性（如 `MFVideoArea`）。
pub fn get_attr_struct<T: Default>(attrs: &IMFAttributes, key: &GUID) -> Option<T> {
    let mut val = T::default();
    let len = size_of::<T>();
    // SAFETY: 将 `T` 按字节切片写入后返回。
    let bytes = unsafe { std::slice::from_raw_parts_mut((&mut val as *mut T).cast::<u8>(), len) };
    let mut written = 0u32;
    let res = unsafe { attrs.GetBlob(key, bytes, Some(&mut written)) };
    if res.is_ok() && written as usize == len {
        Some(val)
    } else {
        None
    }
}

/// 构造标准视频 `IMFMediaType`（公共几何/帧率/逐行属性，按需附加平均码率）。
pub fn build_video_media_type(
    subtype: &GUID,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: Option<u32>,
) -> Result<IMFMediaType, AppError> {
    // SAFETY: 构造并填充标准 `IMFMediaType` 字段。
    unsafe {
        let mt: IMFMediaType = MFCreateMediaType()
            .map_err(|err| AppError::Media(format!("MFCreateMediaType 失败：{err}")))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| AppError::Media(format!("设置主媒体类型失败：{err}")))?;
        mt.SetGUID(&MF_MT_SUBTYPE, subtype)
            .map_err(|err| AppError::Media(format!("设置子媒体类型失败：{err}")))?;
        if let Some(bps) = bitrate_bps {
            mt.SetUINT32(&MF_MT_AVG_BITRATE, bps)
                .map_err(|err| AppError::Media(format!("设置目标码率失败：{err}")))?;
        }
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|err| AppError::Media(format!("设置逐行扫描失败：{err}")))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|err| AppError::Media(format!("设置帧尺寸失败：{err}")))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|err| AppError::Media(format!("设置帧率失败：{err}")))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
            .map_err(|err| AppError::Media(format!("设置像素纵横比失败：{err}")))?;
        Ok(mt)
    }
}

/// 将编码产出的 `IMFSample` 拷贝进调用方复用的 `out` 缓冲，并返回其 `CleanPoint` 标记。
pub fn read_encoded_sample_into_vec(
    sample: &IMFSample,
    out: &mut Vec<u8>,
) -> Result<bool, AppError> {
    // SAFETY: 转换为连续缓冲后读取当前有效字节并配对解锁。
    unsafe {
        let clean_point = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|err| AppError::Media(format!("ConvertToContiguousBuffer 失败：{err}")))?;
        let mut src_ptr = ptr::null_mut();
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut src_ptr, None, Some(&mut cur_len))
            .map_err(|err| AppError::Media(format!("锁定编码输出缓冲失败：{err}")))?;
        out.clear();
        if !src_ptr.is_null() && cur_len > 0 {
            let slice = std::slice::from_raw_parts(src_ptr, cur_len as usize);
            out.extend_from_slice(slice);
        }
        buffer
            .Unlock()
            .map_err(|err| AppError::Media(format!("解锁编码输出缓冲失败：{err}")))?;
        Ok(clean_point)
    }
}
