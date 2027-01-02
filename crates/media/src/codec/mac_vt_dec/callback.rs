//! VideoToolbox 硬件解码输出回调与堆稳定结果槽实现。
//!
//! 设计原因：将 C ABI 回调、`CVPixelBuffer` 只读锁定回读及零拷贝 `CFRetained` 引用保留隔离为独立子模块，
//! 维持主模块专注会话生命周期与错误恢复状态机。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};

use nndesk_session_core::AppError;
use objc2_core_foundation::CFRetained;
use objc2_core_video::CVPixelBuffer;

use crate::codec::mac_vt_ffi::{
    CmTime, CvPixelBufferRef, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY, OsStatus, VtDecodeScratchBuffers,
    convert_decoded_pixel_buffer_to_bgra, cv_pixel_buffer_lock_base_address,
    cv_pixel_buffer_unlock_base_address,
};

/// 单帧同步解码回调结果槽（堆稳定分配并归 `MacVtDecoder` 独占持有，生命周期严格长于 `VTDecompressionSession`）。
///
/// 安全不变量：使用 `delivered: AtomicBool`（Release/Acquire）消除异步回退分支与主调用线程之间的数据竞争；
/// 零拷贝表面模式仅执行 `CFRetained<CVPixelBuffer>` 引用保留，零 CPU 锁定、零回读、零 `Vec<u8>` 分配。
pub(super) struct DecodeCallbackSlot {
    pub(super) status: OsStatus,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) zero_copy_mode: bool,
    pub(super) retained_surface: Option<CFRetained<CVPixelBuffer>>,
    pub(super) bgra_out: Vec<u8>,
    pub(super) convert_error: Option<AppError>,
    pub(super) scratch: VtDecodeScratchBuffers,
    pub(super) delivered: AtomicBool,
}

impl DecodeCallbackSlot {
    /// 构造可复用的堆稳定解码结果槽。
    pub(super) fn new() -> Self {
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
    pub(super) fn prepare_for_frame(&mut self, zero_copy_mode: bool) {
        self.status = 0;
        self.width = 0;
        self.height = 0;
        self.zero_copy_mode = zero_copy_mode;
        self.retained_surface = None;
        self.convert_error = None;
        self.delivered.store(false, Ordering::Release);
    }
}

/// VideoToolbox 解码输出回调：只读锁定 `CVPixelBuffer` 并转换为 `BGRA8`。
pub(super) unsafe extern "C" fn vt_decode_output_callback(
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
