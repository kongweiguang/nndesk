//! macOS CoreFoundation 引用计数 RAII 守卫（`CfRef` / `SendCvPixelBuffer`）、字典构造器
//! 与 VideoToolbox 会话属性写入辅助函数。
//!
//! @author kongweiguang

use std::ffi::c_void;

use nndesk_application::AppError;
use nndesk_domain::VideoCodecKind;

use super::{
    CfArrayRef, CfDictionaryRef, CfMutableDictionaryRef, CfStringRef, CfTypeRef, CvPixelBufferRef,
    K_CF_ALLOCATOR_DEFAULT, K_CF_BOOLEAN_FALSE, K_CF_BOOLEAN_TRUE, K_CF_NUMBER_FLOAT64_TYPE,
    K_CF_NUMBER_SINT32_TYPE, K_CF_NUMBER_SINT64_TYPE, K_CF_STRING_ENCODING_UTF8,
    K_CF_TYPE_ARRAY_CALL_BACKS, K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS,
    K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS, K_CM_VIDEO_CODEC_TYPE_H264, K_CM_VIDEO_CODEC_TYPE_HEVC,
    K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_709_2, K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_ITU_R_2020,
    K_CV_IMAGE_BUFFER_COLOR_PRIMARIES_SMPTE_C, K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_ITU_R_709_2,
    K_CV_IMAGE_BUFFER_TRANSFER_FUNCTION_SMPTE_ST_2084_PQ,
    K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_601_4, K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_709_2,
    K_CV_IMAGE_BUFFER_YCBCR_MATRIX_ITU_R_2020, K_VT_COMP_PROP_DATA_RATE_LIMITS, OsStatus,
    cf_array_create, cf_dictionary_create_mutable, cf_dictionary_set_value, cf_number_create,
    cf_release, cf_retain, cf_string_create_with_bytes, vt_session_set_property,
};
use crate::codec::mac_vt_policy::{
    VtColorPrimaries, VtColorimetry, VtDataRateLimit, VtTransferFunction, VtYCbCrMatrix,
};

/// CoreFoundation 引用计数对象 RAII 守卫：支持 `CFRetain` 克隆与析构时自动 `CFRelease`。
pub struct CfRef {
    ptr: CfTypeRef,
}

impl CfRef {
    /// 接管已拥有 `+1` 引用计数（Create/Copy 规则）的 CoreFoundation 指针。
    pub fn from_owned(ptr: CfTypeRef) -> Option<Self> {
        (!ptr.is_null()).then_some(Self { ptr })
    }

    /// 对借用指针（Get 规则）执行 `CFRetain` 获取独立 `+1` 生命周期所有权。
    ///
    /// # Safety
    /// 调用方须保证非空的 `ptr` 指向有效的 CoreFoundation 对象。
    pub unsafe fn retain_borrowed(ptr: CfTypeRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            // SAFETY: `ptr` 非空且由调用方保证为有效 CoreFoundation 对象，`CFRetain` 原子递增引用计数。
            let retained = unsafe { cf_retain(ptr) };
            (!retained.is_null()).then_some(Self { ptr: retained })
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

impl Clone for CfRef {
    fn clone(&self) -> Self {
        // SAFETY: `self.ptr` 为本实例有效持有的 CoreFoundation 对象，`CFRetain` 线程安全。
        let retained = unsafe { cf_retain(self.ptr) };
        Self { ptr: retained }
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` 为本守卫独占持有的 `+1` 引用计数对象。
            unsafe { cf_release(self.ptr) };
        }
    }
}

/// 跨采集/编码线程安全传递的 `IOSurface` 支撑 `CVPixelBufferRef` RAII 句柄：
/// 新帧覆写或克隆释放时立即触发 `CFRelease`，严防耗尽 ScreenCaptureKit 缓冲池。
#[derive(Clone)]
pub struct SendCvPixelBuffer(CfRef);

// SAFETY: CoreVideo `CVPixelBufferRef`（尤其 `IOSurface` 支撑缓冲）的 `CFRetain`/`CFRelease` 为原子操作，
// 且采集产出后仅作只读硬件编码输入跨线程移交。
unsafe impl Send for SendCvPixelBuffer {}
unsafe impl Sync for SendCvPixelBuffer {}

impl SendCvPixelBuffer {
    /// 接管已拥有 `+1` 引用计数的 `CVPixelBufferRef`。
    pub fn from_owned(ptr: CvPixelBufferRef) -> Option<Self> {
        CfRef::from_owned(ptr as CfTypeRef).map(Self)
    }

    /// 零开销转移既有 `CfRef`（`CVPixelBuffer`）所有权，避免额外 `CFRetain`/`CFRelease` 或 `mem::forget`。
    pub fn from_cf_ref(cf: CfRef) -> Self {
        Self(cf)
    }

    /// 返回底层 `CVPixelBufferRef` 供 `VTCompressionSessionEncodeFrame` 或 Metal 缩小器消费。
    pub fn as_raw(&self) -> CvPixelBufferRef {
        self.0.as_mut_ptr()
    }
}

/// `CFMutableDictionary` 轻量构造器。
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

    /// 写入原始 `CFTypeRef` 键值（字典内部自动 `CFRetain`）。
    pub(crate) fn set_raw(&mut self, key: CfStringRef, value: CfTypeRef) {
        // SAFETY: `self.dict` 与键值均为有效 CoreFoundation 对象。
        unsafe { cf_dictionary_set_value(self.dict, key, value) };
    }

    /// 写入布尔键值。
    pub fn set_bool(&mut self, key: CfStringRef, value: bool) {
        // SAFETY: 系统只读布尔常量。
        let cf_bool = unsafe {
            if value {
                K_CF_BOOLEAN_TRUE
            } else {
                K_CF_BOOLEAN_FALSE
            }
        };
        self.set_raw(key, cf_bool);
    }

    /// 写入 32 位整型键值。
    pub fn set_i32(&mut self, key: CfStringRef, value: i32) -> Result<(), AppError> {
        let num = create_cf_i32(value)?;
        self.set_raw(key, num.as_ptr());
        Ok(())
    }

    /// 返回只读字典指针。
    pub fn as_dict(&self) -> CfDictionaryRef {
        self.dict as CfDictionaryRef
    }
}

impl Drop for CfDictBuilder {
    fn drop(&mut self) {
        if !self.dict.is_null() {
            // SAFETY: `self.dict` 由本实例独占创建。
            unsafe { cf_release(self.dict as CfTypeRef) };
        }
    }
}

/// 构造托管 `CFNumber`（`SInt32`）。
pub fn create_cf_i32(value: i32) -> Result<CfRef, AppError> {
    // SAFETY: 类型与指针宽度严格匹配。
    let ptr = unsafe {
        cf_number_create(
            K_CF_ALLOCATOR_DEFAULT,
            K_CF_NUMBER_SINT32_TYPE,
            (&raw const value).cast(),
        )
    };
    CfRef::from_owned(ptr).ok_or_else(|| AppError::Media("创建 CFNumber(i32) 失败".to_owned()))
}

/// 构造托管 `CFNumber`（`SInt64`）。
pub fn create_cf_i64(value: i64) -> Result<CfRef, AppError> {
    // SAFETY: 类型与指针宽度严格匹配。
    let ptr = unsafe {
        cf_number_create(
            K_CF_ALLOCATOR_DEFAULT,
            K_CF_NUMBER_SINT64_TYPE,
            (&raw const value).cast(),
        )
    };
    CfRef::from_owned(ptr).ok_or_else(|| AppError::Media("创建 CFNumber(i64) 失败".to_owned()))
}

/// 构造托管 `CFNumber`（`Float64` / `f64`，用于 `0.5s` `DataRateLimits` 窗口）。
pub fn create_cf_f64(value: f64) -> Result<CfRef, AppError> {
    // SAFETY: 类型与 IEEE-754 64 位浮点宽度严格匹配。
    let ptr = unsafe {
        cf_number_create(
            K_CF_ALLOCATOR_DEFAULT,
            K_CF_NUMBER_FLOAT64_TYPE,
            (&raw const value).cast(),
        )
    };
    CfRef::from_owned(ptr).ok_or_else(|| AppError::Media("创建 CFNumber(f64) 失败".to_owned()))
}

/// 从 UTF-8 字符串构造托管 `CFString`（用于跨 SDK 版本动态设置 `"HEVC_Main444_AutoLevel"` 与 `"ThroughputMode"`）。
pub fn create_cf_str(text: &str) -> Result<CfRef, AppError> {
    // SAFETY: `text.as_ptr()` 与 `text.len()` 为合法 UTF-8 字节序列。
    let ptr = unsafe {
        cf_string_create_with_bytes(
            K_CF_ALLOCATOR_DEFAULT,
            text.as_ptr(),
            text.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    CfRef::from_owned(ptr).ok_or_else(|| AppError::Media(format!("创建 CFString({text}) 失败")))
}

/// 将领域层 `VideoCodecKind` 映射为 CoreMedia FourCC。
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
    // SAFETY: 调用方保证会话与键值句柄有效。
    unsafe { vt_session_set_property(session, key, value) }
}

/// 为 VideoToolbox 会话写入 `i32` 属性。
pub fn vt_set_i32_property(session: *mut c_void, key: CfStringRef, value: i32) -> OsStatus {
    create_cf_i32(value).map_or(-1, |num| vt_set_property(session, key, num.as_ptr()))
}

/// 按动态字符串键名为 VideoToolbox 会话写入 `i32` 属性（如最佳努力 `"ThroughputMode" = 5`）。
pub fn vt_set_named_i32_property(session: *mut c_void, key_name: &str, value: i32) -> OsStatus {
    let (Ok(key), Ok(num)) = (create_cf_str(key_name), create_cf_i32(value)) else {
        return -1;
    };
    vt_set_property(session, key.as_ptr(), num.as_ptr())
}

/// 为编码会话配置滑动窗口突发上限 `DataRateLimits = [window_bytes, window_seconds]`（`0.5s` / `1.35x`）。
pub fn vt_set_data_rate_limit(session: *mut c_void, limit: VtDataRateLimit) -> OsStatus {
    let (Ok(bytes_num), Ok(secs_num)) = (
        create_cf_i64(limit.window_bytes),
        create_cf_f64(limit.window_seconds),
    ) else {
        return -1;
    };
    let values = [bytes_num.as_ptr(), secs_num.as_ptr()];
    // SAFETY: `values` 含 2 个有效 `CFNumberRef`，回调表为系统标准 `kCFTypeArrayCallBacks`。
    let arr_ptr: CfArrayRef = unsafe {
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
    // SAFETY: 系统静态属性键常量只读。
    let key = unsafe { K_VT_COMP_PROP_DATA_RATE_LIMITS };
    vt_set_property(session, key, array.as_ptr())
}

/// 将策略层 `VtColorimetry` 映射为 CoreVideo 三个 VUI 常量指针 `(primaries, transfer, matrix)`。
pub fn vt_colorimetry_refs(colorimetry: VtColorimetry) -> (CfStringRef, CfStringRef, CfStringRef) {
    // SAFETY: 只读系统框架静态常量。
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
