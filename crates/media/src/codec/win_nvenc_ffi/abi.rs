//! NVIDIA NVENC v12.0 C ABI 常量、GUID 与 8 字节对齐缓冲容器。
//!
//! 设计原因：将纯 ABI 布局定义与动态库加载/函数表解析拆离，保持与 MSVC x64 `nvEncodeAPI.h` v12.0 逐字节一致且控制单文件体积。
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, ptr};

use windows::core::GUID;

/// NVENC API v12.0 版本号（`12 | (0 << 24)`）。
pub const NVENCAPI_VERSION: u32 = 12;
/// NVENC 无限 GOP 长度常量（按需通过 `FORCEIDR` 触发关键帧）。
pub const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;

/// NVENC 结构体版本宏输出常量（全部与 v12.0 头文件完全一致）。
pub const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = 0x7002_000C;
pub const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = 0x7001_000C;
pub const NV_ENC_CAPS_PARAM_VER: u32 = 0x7001_000C;
pub const NV_ENC_PRESET_CONFIG_VER: u32 = 0xF004_000C;
pub const NV_ENC_CONFIG_VER: u32 = 0xF008_000C;
pub const NV_ENC_INITIALIZE_PARAMS_VER: u32 = 0xF005_000C;
pub const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = 0xF001_000C;
pub const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = 0x7001_000C;
pub const NV_ENC_REGISTER_RESOURCE_VER: u32 = 0x7004_000C;
pub const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = 0x7004_000C;
pub const NV_ENC_PIC_PARAMS_VER: u32 = 0xF006_000C;
pub const NV_ENC_LOCK_BITSTREAM_VER: u32 = 0x7002_000C;

/// NVENC 状态码：`NV_ENC_SUCCESS`。
pub const NV_ENC_SUCCESS: u32 = 0;

/// NVENC 设备/资源/缓冲格式与控制枚举常量。
pub const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0;
pub const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
pub const NV_ENC_INPUT_IMAGE: u32 = 0;

pub const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x1;
pub const NV_ENC_BUFFER_FORMAT_YUV420_10BIT: u32 = 0x1_0000;
pub const NV_ENC_BUFFER_FORMAT_AYUV: u32 = 0x400_0000;

pub const NV_ENC_TUNING_INFO_LOW_LATENCY: u32 = 2;
pub const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;

pub const NV_ENC_PARAMS_RC_VBR: u32 = 1;
pub const NV_ENC_PARAMS_RC_CBR: u32 = 2;
pub const NV_ENC_MULTI_PASS_DISABLED: u32 = 0;
pub const NV_ENC_TWO_PASS_QUARTER_RESOLUTION: u32 = 1;
pub const NV_ENC_TWO_PASS_FULL_RESOLUTION: u32 = 2;

pub const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
pub const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
pub const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
pub const NV_ENC_PIC_TYPE_IDR: u32 = 3;
pub const NV_ENC_H264_ENTROPY_CODING_MODE_CABAC: u32 = 1;

/// NVENC 能力查询键值。
pub const NV_ENC_CAPS_SUPPORT_CABAC: u32 = 7;
pub const NV_ENC_CAPS_WIDTH_MAX: u32 = 16;
pub const NV_ENC_CAPS_HEIGHT_MAX: u32 = 17;
pub const NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE: u32 = 26;
pub const NV_ENC_CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
pub const NV_ENC_CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;

/// VUI 色彩空间常量（BT.709 / BT.2020 PQ）。
pub const NV_ENC_VUI_COLOR_PRIMARIES_BT709: u32 = 1;
pub const NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709: u32 = 1;
pub const NV_ENC_VUI_MATRIX_COEFFS_BT709: u32 = 1;

/// 编解码器、Profile 与低延迟预设 GUID 常量。
pub const NV_ENC_CODEC_H264_GUID: GUID = GUID::from_values(
    0x6bc8_2762,
    0x4e63,
    0x4ca4,
    [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
);
pub const NV_ENC_CODEC_HEVC_GUID: GUID = GUID::from_values(
    0x790c_dc88,
    0x4522,
    0x4d7b,
    [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
);
pub const NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID: GUID = GUID::from_values(
    0xbfd6_f8e7,
    0x233c,
    0x4341,
    [0x8b, 0x3e, 0x48, 0x18, 0x52, 0x38, 0x03, 0xf4],
);
pub const NV_ENC_H264_PROFILE_HIGH_GUID: GUID = GUID::from_values(
    0xe7cb_c309,
    0x4f7a,
    0x4b89,
    [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
);
pub const NV_ENC_H264_PROFILE_HIGH_444_GUID: GUID = GUID::from_values(
    0x7ac6_63cb,
    0xa598,
    0x4960,
    [0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52],
);
pub const NV_ENC_HEVC_PROFILE_MAIN_GUID: GUID = GUID::from_values(
    0xb514_c39a,
    0xb55b,
    0x40fa,
    [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
);
pub const NV_ENC_HEVC_PROFILE_MAIN10_GUID: GUID = GUID::from_values(
    0xfa4d_2b6c,
    0x3a5b,
    0x411a,
    [0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5],
);
pub const NV_ENC_HEVC_PROFILE_FREXT_GUID: GUID = GUID::from_values(
    0x51ec_32b5,
    0x1b4c,
    0x453c,
    [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
);
pub const NV_ENC_PRESET_P1_GUID: GUID = GUID::from_values(
    0xfc0a_8d3e,
    0x45f8,
    0x4cf8,
    [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
);
pub const NV_ENC_PRESET_P3_GUID: GUID = GUID::from_values(
    0x3685_0110,
    0x3a07,
    0x441f,
    [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
);
pub const NV_ENC_PRESET_P4_GUID: GUID = GUID::from_values(
    0x90a7_b826,
    0xdf06,
    0x4862,
    [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
);

/// 按 8 字节对齐的零初始化 NVENC C ABI 结构体容器，提供边界受检的精确偏移读写。
#[repr(C, align(8))]
#[derive(Clone)]
pub struct NvEncBuf<const N: usize> {
    bytes: [u8; N],
}

impl<const N: usize> NvEncBuf<N> {
    /// 创建带指定结构体版本号（位于偏移 0）的零初始化 ABI 缓冲。
    pub fn with_version(version: u32) -> Self {
        let mut buf = Self { bytes: [0u8; N] };
        buf.write_u32(0, version);
        buf
    }

    /// 返回不可变原始字节指针供 FFI 调用读取。
    pub fn as_ptr(&self) -> *const c_void {
        self.bytes.as_ptr().cast()
    }
    /// 返回可变原始字节指针供 FFI 调用写入。
    pub fn as_mut_ptr(&mut self) -> *mut c_void {
        self.bytes.as_mut_ptr().cast()
    }
    /// 返回内部字节切片引用（供嵌套结构体拷贝，如 `presetCfg`）。
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
    /// 返回内部可变字节切片引用。
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
    /// 在字节偏移 `offset` 写入 `u32`（小端）。
    pub fn write_u32(&mut self, offset: usize, val: u32) {
        self.bytes[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }
    /// 在字节偏移 `offset` 读取 `u32`（小端）。
    pub fn read_u32(&self, offset: usize) -> u32 {
        let mut raw = [0u8; 4];
        raw.copy_from_slice(&self.bytes[offset..offset + 4]);
        u32::from_le_bytes(raw)
    }
    /// 在字节偏移 `offset` 写入 `i32`（小端）。
    pub fn write_i32(&mut self, offset: usize, val: i32) {
        self.bytes[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }

    /// 在字节偏移 `offset` 写入单字节 `u8`。
    pub fn write_u8(&mut self, offset: usize, val: u8) {
        self.bytes[offset] = val;
    }

    /// 在字节偏移 `offset` 写入 `u64`（小端）。
    pub fn write_u64(&mut self, offset: usize, val: u64) {
        self.bytes[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
    }

    /// 在字节偏移 `offset` 写入指针值（x64 下占 8 字节）。
    pub fn write_ptr(&mut self, offset: usize, val: *const c_void) {
        let addr = val as usize;
        let bytes = addr.to_ne_bytes();
        self.bytes[offset..offset + size_of::<usize>()].copy_from_slice(&bytes);
    }

    /// 在字节偏移 `offset` 读取指针值。
    pub fn read_ptr(&self, offset: usize) -> *mut c_void {
        let mut raw = [0u8; size_of::<usize>()];
        raw.copy_from_slice(&self.bytes[offset..offset + size_of::<usize>()]);
        usize::from_ne_bytes(raw) as *mut c_void
    }

    /// 在字节偏移 `offset` 写入 Windows `GUID`（16 字节）。
    pub fn write_guid(&mut self, offset: usize, guid: GUID) {
        // SAFETY: `GUID` 为 16 字节纯数据 POD 结构，按字节写入 `bytes[offset..offset+16]` 安全。
        unsafe {
            ptr::copy_nonoverlapping(
                (&guid as *const GUID).cast::<u8>(),
                self.bytes.as_mut_ptr().add(offset),
                size_of::<GUID>(),
            );
        }
    }

    /// 按位掩码更新位于 `offset` 的 32 位位域字：先清零 `mask` 位再按位或入 `bits`。
    pub fn update_bits_u32(&mut self, offset: usize, mask: u32, bits: u32) {
        let cur = self.read_u32(offset);
        self.write_u32(offset, (cur & !mask) | (bits & mask));
    }
}
