//! PipeWire 0.3 / SPA 稳定 ABI 常量、不透明句柄定义与 `libloading` 动态符号表缓存子模块。
//!
//! 拆离自 `linux_pipewire_dl.rs` 以隔离 C ABI 细节与安全流生命周期，零构建期 C 头文件依赖。
//!
//! @author kongweiguang

use std::{
    ffi::{c_char, c_int, c_void},
    ptr,
    sync::OnceLock,
};

use libloading::Library;
use nndesk_session_core::AppError;

// === PipeWire / SPA 稳定 ABI 常量 ===

pub(super) const PW_ID_ANY: u32 = u32::MAX;
pub(super) const PW_DIRECTION_INPUT: u32 = 0;
pub(super) const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
pub(super) const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
pub(super) const PW_VERSION_STREAM_EVENTS: u32 = 0;

pub(super) const PW_STREAM_STATE_ERROR: c_int = -1;
pub(super) const PW_STREAM_STATE_UNCONNECTED: c_int = 0;
pub(super) const PW_STREAM_STATE_PAUSED: c_int = 2;
pub(super) const PW_STREAM_STATE_STREAMING: c_int = 3;

pub(super) const SPA_TYPE_ID: u32 = 3;
pub(super) const SPA_TYPE_INT: u32 = 4;
pub(super) const SPA_TYPE_RECTANGLE: u32 = 10;
pub(super) const SPA_TYPE_FRACTION: u32 = 11;
pub(super) const SPA_TYPE_OBJECT: u32 = 15;
pub(super) const SPA_TYPE_CHOICE: u32 = 19;

pub(super) const SPA_CHOICE_RANGE: u32 = 2;
pub(super) const SPA_CHOICE_ENUM: u32 = 3;

pub(super) const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
pub(super) const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 0x40004;

pub(super) const SPA_PARAM_ENUM_FORMAT: u32 = 3;
pub(super) const SPA_PARAM_FORMAT: u32 = 4;
pub(super) const SPA_PARAM_BUFFERS: u32 = 5;

pub(super) const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
pub(super) const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
pub(super) const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
pub(super) const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
pub(super) const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;
pub(super) const SPA_FORMAT_VIDEO_MAX_FRAMERATE: u32 = 0x20005;

pub(super) const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
pub(super) const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

pub(super) const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
pub(super) const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
pub(super) const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
pub(super) const SPA_VIDEO_FORMAT_BGRA: u32 = 12;

pub(super) const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 5;
pub(super) const SPA_DATA_MEM_PTR: u32 = 1;
pub(super) const SPA_DATA_MEM_FD: u32 = 2;
pub(super) const SPA_DATA_DMA_BUF: u32 = 3;
pub(super) const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1;

// === 不透明 C 句柄与稳定 ABI 结构体 ===

#[repr(C)]
pub(super) struct PwThreadLoop {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct PwLoop {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct PwContext {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct PwCore {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct PwStream {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct PwProperties {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct SpaPod {
    pub(super) size: u32,
    pub(super) pod_type: u32,
}

#[repr(C)]
struct SpaList {
    next: *mut SpaList,
    prev: *mut SpaList,
}

#[repr(C)]
struct SpaCallbacks {
    funcs: *const c_void,
    data: *mut c_void,
}

#[repr(C)]
pub(super) struct SpaHook {
    link: SpaList,
    cb: SpaCallbacks,
    removed: Option<unsafe extern "C" fn(*mut SpaHook)>,
    priv_data: *mut c_void,
}

impl SpaHook {
    /// 构造零初始化的 SPA 回调钩子结构体。
    pub(super) const fn zeroed() -> Self {
        Self {
            link: SpaList {
                next: ptr::null_mut(),
                prev: ptr::null_mut(),
            },
            cb: SpaCallbacks {
                funcs: ptr::null(),
                data: ptr::null_mut(),
            },
            removed: None,
            priv_data: ptr::null_mut(),
        }
    }
}

#[repr(C)]
pub(super) struct PwStreamEvents {
    pub(super) version: u32,
    pub(super) destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    pub(super) state_changed:
        Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    pub(super) control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    pub(super) io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    pub(super) param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const SpaPod)>,
    pub(super) add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    pub(super) remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    pub(super) process: Option<unsafe extern "C" fn(*mut c_void)>,
    pub(super) drained: Option<unsafe extern "C" fn(*mut c_void)>,
}

#[repr(C)]
pub(super) struct SpaChunk {
    pub(super) offset: u32,
    pub(super) size: u32,
    pub(super) stride: i32,
    pub(super) flags: i32,
}

#[repr(C)]
pub(super) struct SpaData {
    pub(super) data_type: u32,
    pub(super) flags: u32,
    pub(super) fd: i64,
    pub(super) mapoffset: u32,
    pub(super) maxsize: u32,
    pub(super) data: *mut c_void,
    pub(super) chunk: *mut SpaChunk,
}

#[repr(C)]
pub(super) struct SpaMeta {
    pub(super) meta_type: u32,
    pub(super) size: u32,
    pub(super) data: *mut c_void,
}

#[repr(C)]
pub(super) struct SpaBuffer {
    pub(super) n_metas: u32,
    pub(super) n_datas: u32,
    pub(super) metas: *mut SpaMeta,
    pub(super) datas: *mut SpaData,
}

#[repr(C)]
pub(super) struct PwBuffer {
    pub(super) buffer: *mut SpaBuffer,
    pub(super) user_data: *mut c_void,
    pub(super) size: u64,
    pub(super) requested: u64,
    pub(super) time: u64,
}

/// 动态解析的 `libpipewire-0.3.so.0` 函数表，进程级缓存以避免重复 `dlopen` 与 `pw_init`。
pub(super) struct PipeWireApi {
    _lib: Library,
    pub(super) pw_thread_loop_new:
        unsafe extern "C" fn(*const c_char, *const c_void) -> *mut PwThreadLoop,
    pub(super) pw_thread_loop_start: unsafe extern "C" fn(*mut PwThreadLoop) -> c_int,
    pub(super) pw_thread_loop_stop: unsafe extern "C" fn(*mut PwThreadLoop),
    pub(super) pw_thread_loop_destroy: unsafe extern "C" fn(*mut PwThreadLoop),
    pub(super) pw_thread_loop_lock: unsafe extern "C" fn(*mut PwThreadLoop),
    pub(super) pw_thread_loop_unlock: unsafe extern "C" fn(*mut PwThreadLoop),
    pub(super) pw_thread_loop_get_loop: unsafe extern "C" fn(*mut PwThreadLoop) -> *mut PwLoop,
    pub(super) pw_context_new:
        unsafe extern "C" fn(*mut PwLoop, *mut PwProperties, usize) -> *mut PwContext,
    pub(super) pw_context_connect_fd:
        unsafe extern "C" fn(*mut PwContext, c_int, *mut PwProperties, usize) -> *mut PwCore,
    pub(super) pw_context_destroy: unsafe extern "C" fn(*mut PwContext),
    pub(super) pw_core_disconnect: unsafe extern "C" fn(*mut PwCore) -> c_int,
    pub(super) pw_properties_new_string: unsafe extern "C" fn(*const c_char) -> *mut PwProperties,
    pub(super) pw_stream_new:
        unsafe extern "C" fn(*mut PwCore, *const c_char, *mut PwProperties) -> *mut PwStream,
    pub(super) pw_stream_add_listener:
        unsafe extern "C" fn(*mut PwStream, *mut SpaHook, *const PwStreamEvents, *mut c_void),
    pub(super) pw_stream_connect:
        unsafe extern "C" fn(*mut PwStream, u32, u32, u32, *const *const SpaPod, u32) -> c_int,
    pub(super) pw_stream_disconnect: unsafe extern "C" fn(*mut PwStream) -> c_int,
    pub(super) pw_stream_destroy: unsafe extern "C" fn(*mut PwStream),
    pub(super) pw_stream_update_params:
        unsafe extern "C" fn(*mut PwStream, *const *const SpaPod, u32) -> c_int,
    pub(super) pw_stream_dequeue_buffer: unsafe extern "C" fn(*mut PwStream) -> *mut PwBuffer,
    pub(super) pw_stream_queue_buffer: unsafe extern "C" fn(*mut PwStream, *mut PwBuffer) -> c_int,
}

// SAFETY: `PipeWireApi` 仅保存只读动态库句柄及函数指针，在全进程多线程间只读共享。
unsafe impl Send for PipeWireApi {}
// SAFETY: 同上，PipeWire C API 本身依赖调用侧持 `pw_thread_loop_lock` 同步，函数表本身无可变状态。
unsafe impl Sync for PipeWireApi {}

static PIPEWIRE_API: OnceLock<Result<PipeWireApi, String>> = OnceLock::new();

/// 运行期动态加载 `libpipewire-0.3.so.0` 并执行一次进程级 `pw_init`。
pub(super) fn load_pipewire_api() -> Result<&'static PipeWireApi, AppError> {
    let result = PIPEWIRE_API.get_or_init(|| {
        // SAFETY: 仅按标准 SONAME 加载系统 PipeWire 运行库并解析公开 C ABI 符号。
        unsafe {
            let lib = Library::new("libpipewire-0.3.so.0")
                .or_else(|_| Library::new("libpipewire-0.3.so"))
                .map_err(|err| {
                    format!(
                        "无法动态加载 libpipewire-0.3.so.0（请确认系统已安装 PipeWire 运行时）：{err}"
                    )
                })?;

            macro_rules! load_sym {
                ($name:literal, $ty:ty) => {{
                    let sym: libloading::Symbol<'_, $ty> = lib
                        .get($name)
                        .map_err(|err| format!("PipeWire 缺少符号 {:?}：{err}", $name))?;
                    *sym
                }};
            }

            let pw_init = load_sym!(
                b"pw_init\0",
                unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char)
            );
            let pw_thread_loop_new = load_sym!(
                b"pw_thread_loop_new\0",
                unsafe extern "C" fn(*const c_char, *const c_void) -> *mut PwThreadLoop
            );
            let pw_thread_loop_start = load_sym!(
                b"pw_thread_loop_start\0",
                unsafe extern "C" fn(*mut PwThreadLoop) -> c_int
            );
            let pw_thread_loop_stop = load_sym!(
                b"pw_thread_loop_stop\0",
                unsafe extern "C" fn(*mut PwThreadLoop)
            );
            let pw_thread_loop_destroy = load_sym!(
                b"pw_thread_loop_destroy\0",
                unsafe extern "C" fn(*mut PwThreadLoop)
            );
            let pw_thread_loop_lock = load_sym!(
                b"pw_thread_loop_lock\0",
                unsafe extern "C" fn(*mut PwThreadLoop)
            );
            let pw_thread_loop_unlock = load_sym!(
                b"pw_thread_loop_unlock\0",
                unsafe extern "C" fn(*mut PwThreadLoop)
            );
            let pw_thread_loop_get_loop = load_sym!(
                b"pw_thread_loop_get_loop\0",
                unsafe extern "C" fn(*mut PwThreadLoop) -> *mut PwLoop
            );
            let pw_context_new = load_sym!(
                b"pw_context_new\0",
                unsafe extern "C" fn(*mut PwLoop, *mut PwProperties, usize) -> *mut PwContext
            );
            let pw_context_connect_fd = load_sym!(
                b"pw_context_connect_fd\0",
                unsafe extern "C" fn(*mut PwContext, c_int, *mut PwProperties, usize) -> *mut PwCore
            );
            let pw_context_destroy = load_sym!(
                b"pw_context_destroy\0",
                unsafe extern "C" fn(*mut PwContext)
            );
            let pw_core_disconnect = load_sym!(
                b"pw_core_disconnect\0",
                unsafe extern "C" fn(*mut PwCore) -> c_int
            );
            let pw_properties_new_string = load_sym!(
                b"pw_properties_new_string\0",
                unsafe extern "C" fn(*const c_char) -> *mut PwProperties
            );
            let pw_stream_new = load_sym!(
                b"pw_stream_new\0",
                unsafe extern "C" fn(*mut PwCore, *const c_char, *mut PwProperties) -> *mut PwStream
            );
            let pw_stream_add_listener = load_sym!(
                b"pw_stream_add_listener\0",
                unsafe extern "C" fn(*mut PwStream, *mut SpaHook, *const PwStreamEvents, *mut c_void)
            );
            let pw_stream_connect = load_sym!(
                b"pw_stream_connect\0",
                unsafe extern "C" fn(
                    *mut PwStream,
                    u32,
                    u32,
                    u32,
                    *const *const SpaPod,
                    u32,
                ) -> c_int
            );
            let pw_stream_disconnect = load_sym!(
                b"pw_stream_disconnect\0",
                unsafe extern "C" fn(*mut PwStream) -> c_int
            );
            let pw_stream_destroy = load_sym!(
                b"pw_stream_destroy\0",
                unsafe extern "C" fn(*mut PwStream)
            );
            let pw_stream_update_params = load_sym!(
                b"pw_stream_update_params\0",
                unsafe extern "C" fn(*mut PwStream, *const *const SpaPod, u32) -> c_int
            );
            let pw_stream_dequeue_buffer = load_sym!(
                b"pw_stream_dequeue_buffer\0",
                unsafe extern "C" fn(*mut PwStream) -> *mut PwBuffer
            );
            let pw_stream_queue_buffer = load_sym!(
                b"pw_stream_queue_buffer\0",
                unsafe extern "C" fn(*mut PwStream, *mut PwBuffer) -> c_int
            );

            pw_init(ptr::null_mut(), ptr::null_mut());

            Ok(PipeWireApi {
                _lib: lib,
                pw_thread_loop_new,
                pw_thread_loop_start,
                pw_thread_loop_stop,
                pw_thread_loop_destroy,
                pw_thread_loop_lock,
                pw_thread_loop_unlock,
                pw_thread_loop_get_loop,
                pw_context_new,
                pw_context_connect_fd,
                pw_context_destroy,
                pw_core_disconnect,
                pw_properties_new_string,
                pw_stream_new,
                pw_stream_add_listener,
                pw_stream_connect,
                pw_stream_disconnect,
                pw_stream_destroy,
                pw_stream_update_params,
                pw_stream_dequeue_buffer,
                pw_stream_queue_buffer,
            })
        }
    });

    result.as_ref().map_err(|msg| AppError::Media(msg.clone()))
}

/// 探测本机是否可动态加载 `libpipewire-0.3.so.0`。
pub fn is_pipewire_runtime_available() -> bool {
    load_pipewire_api().is_ok()
}
