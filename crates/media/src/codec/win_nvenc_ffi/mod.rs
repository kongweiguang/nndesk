//! 运行时动态加载 `nvEncodeAPI64.dll` 的 NVIDIA NVENC v12.0 原生 C ABI 绑定层。
//!
//! 不静态链接闭源 SDK（保持 `GPL-3.0-or-later` 友好与零外置 DLL 依赖）；
//! 全部结构体尺寸、字段偏移与位域掩码均与 MSVC x64 `nvEncodeAPI.h` (v12.0) 逐字节一致。
//!
//! @author kongweiguang

mod abi;

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    sync::{Mutex, OnceLock},
};

use nndesk_session_core::AppError;
use windows::core::GUID;

pub use self::abi::*;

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
