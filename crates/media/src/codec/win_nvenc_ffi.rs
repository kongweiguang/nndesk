//! 运行时动态加载 `nvEncodeAPI64.dll` 的 NVIDIA NVENC v12.0 原生 C ABI 绑定层。
//!
//! 不静态链接闭源 SDK（保持 `GPL-3.0-or-later` 友好与零外置 DLL 依赖）；
//! 全部结构体尺寸、字段偏移与位域掩码均与 MSVC x64 `nvEncodeAPI.h` (v12.0) 逐字节一致。
//!
//! @author kongweiguang

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    mem::size_of,
    ptr,
    sync::{Mutex, OnceLock},
};

use nndesk_application::AppError;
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

/// NVENC 函数指针签名定义。
pub type FnCreateInstance = unsafe extern "system" fn(*mut c_void) -> u32;
pub type FnOpenEncodeSessionEx = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> u32;
pub type FnGetEncodeGuidCount = unsafe extern "system" fn(*mut c_void, *mut u32) -> u32;
pub type FnGetEncodeGuids = unsafe extern "system" fn(*mut c_void, *mut GUID, u32, *mut u32) -> u32;
pub type FnGetEncodeCaps =
    unsafe extern "system" fn(*mut c_void, GUID, *mut c_void, *mut c_int) -> u32;
pub type FnGetEncodePresetConfigEx =
    unsafe extern "system" fn(*mut c_void, GUID, GUID, u32, *mut c_void) -> u32;
pub type FnInitializeEncoder = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnReconfigureEncoder = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnCreateBitstreamBuffer = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnDestroyBitstreamBuffer = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnRegisterResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnUnregisterResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnMapInputResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnUnmapInputResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnEncodePicture = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnLockBitstream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnUnlockBitstream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type FnDestroyEncoder = unsafe extern "system" fn(*mut c_void) -> u32;
pub type FnGetLastErrorString = unsafe extern "system" fn(*mut c_void) -> *const c_char;

/// 已动态解析的 `nvEncodeAPI64.dll` 进程级函数表（单例只加载一次，零额外外部依赖）。
pub struct NvEncodeApi {
    pub driver_max_version: u32,
    create_instance: FnCreateInstance,
    instance_lock: Mutex<()>,
    pub open_encode_session_ex: FnOpenEncodeSessionEx,
    pub get_encode_guid_count: FnGetEncodeGuidCount,
    pub get_encode_guids: FnGetEncodeGuids,
    pub get_encode_caps: FnGetEncodeCaps,
    pub get_encode_preset_config_ex: FnGetEncodePresetConfigEx,
    pub initialize_encoder: FnInitializeEncoder,
    pub reconfigure_encoder: FnReconfigureEncoder,
    pub create_bitstream_buffer: FnCreateBitstreamBuffer,
    pub destroy_bitstream_buffer: FnDestroyBitstreamBuffer,
    pub register_resource: FnRegisterResource,
    pub unregister_resource: FnUnregisterResource,
    pub map_input_resource: FnMapInputResource,
    pub unmap_input_resource: FnUnmapInputResource,
    pub encode_picture: FnEncodePicture,
    pub lock_bitstream: FnLockBitstream,
    pub unlock_bitstream: FnUnlockBitstream,
    pub destroy_encoder: FnDestroyEncoder,
    pub get_last_error_string: Option<FnGetLastErrorString>,
}

// SAFETY: `NvEncodeApi` 仅保存进程生命周期常驻的 DLL 导出函数指针，跨线程只读安全。
unsafe impl Send for NvEncodeApi {}
// SAFETY: 同上，全部函数指针为只读值，可安全在多线程共享。
unsafe impl Sync for NvEncodeApi {}

static NVENC_API: OnceLock<Result<NvEncodeApi, String>> = OnceLock::new();

impl NvEncodeApi {
    /// 重新向 `nvEncodeAPI64.dll` 声明 v12.0 函数表版本。
    ///
    /// 根因说明：同进程内若曾激活过 Windows Media Foundation 的 NVIDIA MFT（`nvEncMFTEncoder.dll`），
    /// 该 MFT 会以驱动最高版本（如 v13.1）调用 `NvEncodeAPICreateInstance` 覆写 DLL 全局版本状态，
    /// 导致后续原生 v12.0 `nvEncOpenEncodeSessionEx` 报 `NV_ENC_ERR_INVALID_VERSION (15)`；
    /// 在建会话前加锁刷新一次 v12.0 实例即可彻底免疫 MFT 混合调用干扰。
    pub(crate) fn refresh_v12_instance(&self) {
        let _guard = self
            .instance_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut fn_list = NvEncBuf::<2552>::with_version(NV_ENCODE_API_FUNCTION_LIST_VER);
        // SAFETY: `fn_list` 尺寸与版本号严格匹配 v12.0 ABI。
        let _ = unsafe { (self.create_instance)(fn_list.as_mut_ptr()) };
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
}

/// 动态加载本机 `nvEncodeAPI64.dll` 并初始化 NVENC v12.0 函数表（进程级缓存）。
pub fn load_nvenc_api() -> Result<&'static NvEncodeApi, AppError> {
    let cached = NVENC_API.get_or_init(load_nvenc_api_once);
    cached.as_ref().map_err(|msg| AppError::Media(msg.clone()))
}

/// 仅探测 `nvEncodeAPI64.dll` 是否存在且支持 NVENC v12.0+（不创建硬件会话）。
pub fn is_native_nvenc_dll_available() -> bool {
    load_nvenc_api().is_ok()
}

/// 将 NVENC 错误码及可选驱动诊断字符串格式化为清晰 `AppError`（仅 crate 内部 FFI 层调用）。
pub(crate) fn nvenc_err(
    api: &NvEncodeApi,
    session: *mut c_void,
    op: &str,
    status: u32,
) -> AppError {
    let detail = if !session.is_null()
        && let Some(get_err) = api.get_last_error_string
    {
        // SAFETY: `session` 非空且由 `nvEncOpenEncodeSessionEx` 创建，返回指针指向驱动内部 C 字符串。
        let ptr = unsafe { get_err(session) };
        if ptr.is_null() {
            String::new()
        } else {
            // SAFETY: 非空以 NUL 结尾的驱动错误串。
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .trim_start_matches(':')
                .trim()
                .to_owned()
        }
    } else {
        String::new()
    };
    let name = nvenc_status_name(status);
    if detail.is_empty() {
        AppError::Media(format!("NVENC {op} 失败：{name} ({status})"))
    } else {
        AppError::Media(format!("NVENC {op} 失败：{name} ({status}) - {detail}"))
    }
}

/// 将常见 NVENC 状态码翻译为可读符号名称。
pub fn nvenc_status_name(status: u32) -> &'static str {
    match status {
        0 => "NV_ENC_SUCCESS",
        1 => "NV_ENC_ERR_NO_ENCODE_DEVICE",
        2 => "NV_ENC_ERR_UNSUPPORTED_DEVICE",
        3 => "NV_ENC_ERR_INVALID_ENCODERDEVICE",
        4 => "NV_ENC_ERR_INVALID_DEVICE",
        5 => "NV_ENC_ERR_DEVICE_NOT_EXIST",
        6 => "NV_ENC_ERR_INVALID_PTR",
        7 => "NV_ENC_ERR_INVALID_EVENT",
        8 => "NV_ENC_ERR_INVALID_PARAM",
        9 => "NV_ENC_ERR_INVALID_CALL",
        10 => "NV_ENC_ERR_OUT_OF_MEMORY",
        11 => "NV_ENC_ERR_ENCODER_NOT_INITIALIZED",
        12 => "NV_ENC_ERR_UNSUPPORTED_PARAM",
        15 => "NV_ENC_ERR_INVALID_VERSION",
        16 => "NV_ENC_ERR_MAP_FAILED",
        17 => "NV_ENC_ERR_NEED_MORE_INPUT",
        18 => "NV_ENC_ERR_ENCODER_BUSY",
        20 => "NV_ENC_ERR_GENERIC",
        23 => "NV_ENC_ERR_RESOURCE_REGISTER_FAILED",
        24 => "NV_ENC_ERR_RESOURCE_NOT_REGISTERED",
        25 => "NV_ENC_ERR_RESOURCE_NOT_MAPPED",
        _ => "NV_ENC_ERR_UNKNOWN",
    }
}

/// 执行单次 DLL 加载与 `NvEncodeAPICreateInstance` 函数表提取。
fn load_nvenc_api_once() -> Result<NvEncodeApi, String> {
    if !cfg!(target_arch = "x86_64") {
        return Err("原生 NVENC FFI 仅支持 Windows x86_64 架构".to_owned());
    }
    let dll_name: Vec<u16> = "nvEncodeAPI64.dll\0".encode_utf16().collect();
    // SAFETY: 加载系统目录下 NVIDIA 驱动随附的 `nvEncodeAPI64.dll`（进程退出前常驻不卸载）。
    let module = unsafe { LoadLibraryW(dll_name.as_ptr()) };
    if module.is_null() {
        return Err("未检测到 nvEncodeAPI64.dll（非 NVIDIA GPU 或未安装驱动）".to_owned());
    }

    type FnGetMaxSupportedVersion = unsafe extern "system" fn(*mut u32) -> u32;

    let max_ver_ptr = load_symbol(module, c"NvEncodeAPIGetMaxSupportedVersion")?;
    let create_ptr = load_symbol(module, c"NvEncodeAPICreateInstance")?;
    // SAFETY: 符号名称严格匹配 NVIDIA NVENC DLL 官方导出函数原型。
    let get_max_ver: FnGetMaxSupportedVersion = unsafe { std::mem::transmute(max_ver_ptr) };
    let create_instance: FnCreateInstance = unsafe { std::mem::transmute(create_ptr) };

    let mut max_ver = 0u32;
    // SAFETY: 查询驱动支持的最高 NVENC API 版本（编码为 `(major << 4) | minor`）。
    let ver_status = unsafe { get_max_ver(&mut max_ver) };
    if ver_status != NV_ENC_SUCCESS {
        return Err(format!(
            "NvEncodeAPIGetMaxSupportedVersion 失败：{ver_status}"
        ));
    }
    let major = max_ver >> 4;
    if major < 12 {
        return Err(format!(
            "NVIDIA 驱动 NVENC 最高版本 {major}.{} 低于所需 12.0，将自动回退 MF 硬件编码器",
            max_ver & 0x0F
        ));
    }

    // `NV_ENCODE_API_FUNCTION_LIST` 精确尺寸 2552 字节（MSVC x64）。
    let mut fn_list = NvEncBuf::<2552>::with_version(NV_ENCODE_API_FUNCTION_LIST_VER);
    // SAFETY: 传入精确版本与尺寸的 `NV_ENCODE_API_FUNCTION_LIST` 由驱动填充函数指针表。
    let status = unsafe { create_instance(fn_list.as_mut_ptr()) };
    if status != NV_ENC_SUCCESS {
        return Err(format!("NvEncodeAPICreateInstance 失败：{status}"));
    }

    let load_fn = |off: usize, name: &str| -> Result<*const c_void, String> {
        let p = fn_list.read_ptr(off) as *const c_void;
        if p.is_null() {
            Err(format!("NVENC 函数表缺少必要入口：{name}"))
        } else {
            Ok(p)
        }
    };

    // SAFETY: 全部偏移均由 MSVC x64 `nvEncodeAPI.h` v12.0 实测核对，非空指针转对应 `extern "system"` 函数指针。
    unsafe {
        let get_err_ptr = fn_list.read_ptr(304) as *const c_void;
        Ok(NvEncodeApi {
            driver_max_version: max_ver,
            create_instance,
            instance_lock: Mutex::new(()),
            get_encode_guid_count: std::mem::transmute::<*const c_void, FnGetEncodeGuidCount>(
                load_fn(16, "nvEncGetEncodeGUIDCount")?,
            ),
            get_encode_guids: std::mem::transmute::<*const c_void, FnGetEncodeGuids>(load_fn(
                40,
                "nvEncGetEncodeGUIDs",
            )?),
            get_encode_caps: std::mem::transmute::<*const c_void, FnGetEncodeCaps>(load_fn(
                64,
                "nvEncGetEncodeCaps",
            )?),
            initialize_encoder: std::mem::transmute::<*const c_void, FnInitializeEncoder>(load_fn(
                96,
                "nvEncInitializeEncoder",
            )?),
            create_bitstream_buffer: std::mem::transmute::<*const c_void, FnCreateBitstreamBuffer>(
                load_fn(120, "nvEncCreateBitstreamBuffer")?,
            ),
            destroy_bitstream_buffer: std::mem::transmute::<*const c_void, FnDestroyBitstreamBuffer>(
                load_fn(128, "nvEncDestroyBitstreamBuffer")?,
            ),
            encode_picture: std::mem::transmute::<*const c_void, FnEncodePicture>(load_fn(
                136,
                "nvEncEncodePicture",
            )?),
            lock_bitstream: std::mem::transmute::<*const c_void, FnLockBitstream>(load_fn(
                144,
                "nvEncLockBitstream",
            )?),
            unlock_bitstream: std::mem::transmute::<*const c_void, FnUnlockBitstream>(load_fn(
                152,
                "nvEncUnlockBitstream",
            )?),
            map_input_resource: std::mem::transmute::<*const c_void, FnMapInputResource>(load_fn(
                208,
                "nvEncMapInputResource",
            )?),
            unmap_input_resource: std::mem::transmute::<*const c_void, FnUnmapInputResource>(
                load_fn(216, "nvEncUnmapInputResource")?,
            ),
            destroy_encoder: std::mem::transmute::<*const c_void, FnDestroyEncoder>(load_fn(
                224,
                "nvEncDestroyEncoder",
            )?),
            open_encode_session_ex: std::mem::transmute::<*const c_void, FnOpenEncodeSessionEx>(
                load_fn(240, "nvEncOpenEncodeSessionEx")?,
            ),
            register_resource: std::mem::transmute::<*const c_void, FnRegisterResource>(load_fn(
                248,
                "nvEncRegisterResource",
            )?),
            unregister_resource: std::mem::transmute::<*const c_void, FnUnregisterResource>(
                load_fn(256, "nvEncUnregisterResource")?,
            ),
            reconfigure_encoder: std::mem::transmute::<*const c_void, FnReconfigureEncoder>(
                load_fn(264, "nvEncReconfigureEncoder")?,
            ),
            get_last_error_string: if get_err_ptr.is_null() {
                None
            } else {
                Some(std::mem::transmute::<*const c_void, FnGetLastErrorString>(
                    get_err_ptr,
                ))
            },
            get_encode_preset_config_ex: std::mem::transmute::<
                *const c_void,
                FnGetEncodePresetConfigEx,
            >(load_fn(
                320,
                "nvEncGetEncodePresetConfigEx",
            )?),
        })
    }
}

/// 从已加载 DLL 模块中解析指定 ASCII 导出符号地址。
fn load_symbol(module: *mut c_void, name: &CStr) -> Result<*const c_void, String> {
    // SAFETY: `module` 由 `LoadLibraryW` 成功返回，`name` 为 NUL 结尾有效 C 字符串。
    let ptr = unsafe { GetProcAddress(module, name.as_ptr()) };
    if ptr.is_null() {
        Err(format!(
            "nvEncodeAPI64.dll 缺少导出符号 {:?}",
            name.to_string_lossy()
        ))
    } else {
        Ok(ptr)
    }
}
