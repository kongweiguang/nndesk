//! macOS CoreAudio Process Tap 底层 C / CoreFoundation / ObjC / GCD FFI 绑定与动态符号探测。
//!
//! 设计原因：集中管理所有 `#[link]` 符号、`#[repr(C)]` ABI 结构体与 `dlsym` 运行时解析，
//! 避免在低于 macOS 14.2 的系统上因硬链接新符号导致 dyld 启动失败。
//!
//! @author kongweiguang

use std::{
    ffi::{c_char, c_void},
    mem, ptr,
    sync::atomic::AtomicU64,
};

use super::super::parse_macos_product_version;

pub(super) type OsStatus = i32;
pub(super) type AudioObjectId = u32;
pub(super) type AudioDeviceIoProcId = *mut c_void;
pub(super) type DispatchSemaphore = *mut c_void;
pub(super) type CfTypeRef = *const c_void;
pub(super) type CfStringRef = *const c_void;
pub(super) type CfDictionaryRef = *const c_void;
pub(super) type CfMutableDictionaryRef = *mut c_void;
pub(super) type CfArrayRef = *const c_void;

pub(super) const K_AUDIO_OBJECT_UNKNOWN: AudioObjectId = 0;
const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectId = 1;
pub(super) const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
pub(super) const K_AUDIO_DEVICE_PROPERTY_SCOPE_INPUT: u32 = u32::from_be_bytes(*b"inpt");
pub(super) const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
const K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_PID_TO_PROCESS_OBJECT: u32 = u32::from_be_bytes(*b"id2p");
pub(super) const K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE: u32 = u32::from_be_bytes(*b"nsrt");
pub(super) const K_AUDIO_DEVICE_PROPERTY_BUFFER_FRAME_SIZE: u32 = u32::from_be_bytes(*b"fsiz");
pub(super) const K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT: u32 = u32::from_be_bytes(*b"sfmt");
pub(super) const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;
pub(super) const NSEC_PER_MSEC: i64 = 1_000_000;
pub(super) const DISPATCH_TIME_NOW: u64 = 0;

/// 全局递增计数器，保证同一进程内多个聚合设备拥有唯一 UID。
pub(super) static TAP_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

#[repr(C)]
pub(super) struct AudioObjectPropertyAddress {
    pub(super) selector: u32,
    pub(super) scope: u32,
    pub(super) element: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct AudioBuffer {
    pub(super) number_channels: u32,
    pub(super) data_byte_size: u32,
    pub(super) data: *mut c_void,
}

#[repr(C)]
pub(super) struct AudioBufferList {
    pub(super) number_buffers: u32,
    pub(super) buffers: [AudioBuffer; 1],
}

#[repr(C)]
pub(super) struct AudioStreamBasicDescription {
    pub(super) sample_rate: f64,
    pub(super) format_id: u32,
    pub(super) format_flags: u32,
    pub(super) bytes_per_packet: u32,
    pub(super) frames_per_packet: u32,
    pub(super) bytes_per_frame: u32,
    pub(super) channels_per_frame: u32,
    pub(super) bits_per_channel: u32,
    pub(super) reserved: u32,
}

pub(super) type AudioDeviceIoProc = unsafe extern "C" fn(
    device: AudioObjectId,
    now: *const c_void,
    input_data: *const AudioBufferList,
    input_time: *const c_void,
    output_data: *mut AudioBufferList,
    output_time: *const c_void,
    client_data: *mut c_void,
) -> OsStatus;

pub(super) type FnCreateProcessTap =
    unsafe extern "C" fn(*mut c_void, *mut AudioObjectId) -> OsStatus;
pub(super) type FnDestroyProcessTap = unsafe extern "C" fn(AudioObjectId) -> OsStatus;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kCFAllocatorDefault"]
    pub(super) static K_CF_ALLOCATOR_DEFAULT: *const c_void;
    #[link_name = "kCFBooleanTrue"]
    pub(super) static K_CF_BOOLEAN_TRUE: CfTypeRef;
    #[link_name = "kCFTypeDictionaryKeyCallBacks"]
    pub(super) static K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS: u8;
    #[link_name = "kCFTypeDictionaryValueCallBacks"]
    pub(super) static K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS: u8;
    #[link_name = "kCFTypeArrayCallBacks"]
    pub(super) static K_CF_TYPE_ARRAY_CALL_BACKS: u8;

    #[link_name = "CFRelease"]
    pub(super) fn cf_release(cf: CfTypeRef);
    #[link_name = "CFStringCreateWithCString"]
    pub(super) fn cf_string_create_with_c_string(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> CfStringRef;
    #[link_name = "CFDictionaryCreateMutable"]
    pub(super) fn cf_dictionary_create_mutable(
        allocator: *const c_void,
        capacity: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CfMutableDictionaryRef;
    #[link_name = "CFDictionarySetValue"]
    pub(super) fn cf_dictionary_set_value(
        dict: CfMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    #[link_name = "CFArrayCreate"]
    pub(super) fn cf_array_create(
        allocator: *const c_void,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const c_void,
    ) -> CfArrayRef;
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    #[link_name = "AudioHardwareCreateAggregateDevice"]
    pub(super) fn audio_hardware_create_aggregate_device(
        description: CfDictionaryRef,
        out_device_id: *mut AudioObjectId,
    ) -> OsStatus;
    #[link_name = "AudioHardwareDestroyAggregateDevice"]
    pub(super) fn audio_hardware_destroy_aggregate_device(device_id: AudioObjectId) -> OsStatus;
    #[link_name = "AudioObjectGetPropertyData"]
    pub(super) fn audio_object_get_property_data(
        object_id: AudioObjectId,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> OsStatus;
    #[link_name = "AudioObjectSetPropertyData"]
    pub(super) fn audio_object_set_property_data(
        object_id: AudioObjectId,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        in_data_size: u32,
        in_data: *const c_void,
    ) -> OsStatus;
    #[link_name = "AudioDeviceCreateIOProcID"]
    pub(super) fn audio_device_create_io_proc_id(
        device: AudioObjectId,
        proc_fn: AudioDeviceIoProc,
        client_data: *mut c_void,
        out_io_proc_id: *mut AudioDeviceIoProcId,
    ) -> OsStatus;
    #[link_name = "AudioDeviceDestroyIOProcID"]
    pub(super) fn audio_device_destroy_io_proc_id(
        device: AudioObjectId,
        io_proc_id: AudioDeviceIoProcId,
    ) -> OsStatus;
    #[link_name = "AudioDeviceStart"]
    pub(super) fn audio_device_start(
        device: AudioObjectId,
        proc_id: AudioDeviceIoProcId,
    ) -> OsStatus;
    #[link_name = "AudioDeviceStop"]
    pub(super) fn audio_device_stop(
        device: AudioObjectId,
        proc_id: AudioDeviceIoProcId,
    ) -> OsStatus;
}

#[link(name = "objc")]
unsafe extern "C" {
    #[link_name = "objc_getClass"]
    pub(super) fn objc_get_class(name: *const c_char) -> *mut c_void;
    #[link_name = "sel_registerName"]
    pub(super) fn sel_register_name(name: *const c_char) -> *mut c_void;
    #[link_name = "objc_msgSend"]
    pub(super) fn objc_msg_send();
    #[link_name = "objc_autoreleasePoolPush"]
    pub(super) fn objc_autorelease_pool_push() -> *mut c_void;
    #[link_name = "objc_autoreleasePoolPop"]
    pub(super) fn objc_autorelease_pool_pop(pool: *mut c_void);
}

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *mut c_void,
        newlen: usize,
    ) -> i32;
    pub(super) fn dispatch_semaphore_create(value: isize) -> DispatchSemaphore;
    pub(super) fn dispatch_semaphore_signal(dsema: DispatchSemaphore) -> isize;
    pub(super) fn dispatch_semaphore_wait(dsema: DispatchSemaphore, timeout: u64) -> isize;
    pub(super) fn dispatch_time(when: u64, delta: i64) -> u64;
    pub(super) fn dispatch_release(object: *mut c_void);
}

/// 动态解析 macOS 14.2+ `AudioHardwareCreateProcessTap` / `DestroyProcessTap` 函数指针。
pub(super) struct ProcessTapApi {
    pub(super) create: FnCreateProcessTap,
    pub(super) destroy: FnDestroyProcessTap,
}

/// 通过 `sysctlbyname("kern.osproductversion")` 纯 C 读取当前 macOS 版本号，避开 ObjC 结构体返回值 ABI 差异。
pub(super) fn query_macos_product_version() -> Option<(u32, u32)> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `buf` 有效且 `len` 准确给出缓冲上限。
    let rc = unsafe {
        sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    let end = buf[..len.min(buf.len())]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(len.min(buf.len()));
    let text = std::str::from_utf8(&buf[..end]).ok()?;
    parse_macos_product_version(text)
}

/// 通过 `dlsym` 动态查找 macOS 14.2+ Process Tap 导出符号，避免在低版本 macOS 启动期 dyld 报错。
pub(super) fn resolve_process_tap_api() -> Option<ProcessTapApi> {
    // SAFETY: `dlsym(RTLD_DEFAULT, ...)` 为标准 POSIX 符号查询；符号类型与 Apple CoreAudio 头文件精确匹配。
    unsafe {
        let create_sym = dlsym(RTLD_DEFAULT, c"AudioHardwareCreateProcessTap".as_ptr());
        let destroy_sym = dlsym(RTLD_DEFAULT, c"AudioHardwareDestroyProcessTap".as_ptr());
        if create_sym.is_null() || destroy_sym.is_null() {
            return None;
        }
        Some(ProcessTapApi {
            create: mem::transmute::<*mut c_void, FnCreateProcessTap>(create_sym),
            destroy: mem::transmute::<*mut c_void, FnDestroyProcessTap>(destroy_sym),
        })
    }
}

/// 查询当前进程在 CoreAudio HAL 中的 `AudioObjectID`，用于从全局系统声音 Tap 排除自身进程防双向语音回声。
pub(super) fn lookup_current_process_audio_object() -> Option<AudioObjectId> {
    let pid = std::process::id() as i32;
    let addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_PID_TO_PROCESS_OBJECT,
        scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut proc_obj: AudioObjectId = K_AUDIO_OBJECT_UNKNOWN;
    let mut size = mem::size_of::<AudioObjectId>() as u32;
    // SAFETY: `pid` 与 `proc_obj` 均为栈上有效标量，符合 CoreAudio `id2p` 属性查询契约。
    let status = unsafe {
        audio_object_get_property_data(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            mem::size_of::<i32>() as u32,
            (&raw const pid).cast::<c_void>(),
            &mut size,
            (&raw mut proc_obj).cast::<c_void>(),
        )
    };
    if status == 0 && proc_obj != K_AUDIO_OBJECT_UNKNOWN {
        Some(proc_obj)
    } else {
        None
    }
}
