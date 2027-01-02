//! Linux PulseAudio / PipeWire 兼容层（`libpulse.so.0`）动态加载符号表与 C ABI 类型定义。
//!
//! 设计原因：通过运行时 `dlopen` 隔离可选系统依赖，保持零构建期 `libpulse-dev` 要求，
//! 并将所有不稳定符号解析集中在单模块内统一报错。
//!
//! @author kongweiguang

use std::{
    ffi::{c_char, c_int, c_void},
    sync::OnceLock,
};

use libloading::Library;
use nndesk_application::AppError;

pub(super) const PA_SAMPLE_FLOAT32LE: c_int = 5;
pub(super) const PA_CONTEXT_READY: c_int = 4;
pub(super) const PA_CONTEXT_FAILED: c_int = 5;
pub(super) const PA_CONTEXT_TERMINATED: c_int = 6;
pub(super) const PA_STREAM_READY: c_int = 2;
pub(super) const PA_STREAM_FAILED: c_int = 3;
pub(super) const PA_STREAM_TERMINATED: c_int = 4;

#[repr(C)]
pub(super) struct PaThreadedMainloop {
    _private: [u8; 0],
}
#[repr(C)]
pub(super) struct PaContext {
    _private: [u8; 0],
}
#[repr(C)]
pub(super) struct PaStream {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct PaSampleSpec {
    pub(super) format: c_int,
    pub(super) rate: u32,
    pub(super) channels: u8,
}

#[repr(C)]
pub(super) struct PaBufferAttr {
    pub(super) maxlength: u32,
    pub(super) tlength: u32,
    pub(super) prebuf: u32,
    pub(super) minreq: u32,
    pub(super) fragsize: u32,
}

pub(super) type PaThreadedMainloopNewFn = unsafe extern "C" fn() -> *mut PaThreadedMainloop;
pub(super) type PaThreadedMainloopGetApiFn = unsafe extern "C" fn(*mut PaThreadedMainloop) -> *mut c_void;
pub(super) type PaThreadedMainloopStartFn = unsafe extern "C" fn(*mut PaThreadedMainloop) -> c_int;
pub(super) type PaThreadedMainloopStopFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
pub(super) type PaThreadedMainloopFreeFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
pub(super) type PaThreadedMainloopLockFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
pub(super) type PaThreadedMainloopUnlockFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
pub(super) type PaThreadedMainloopWaitFn = unsafe extern "C" fn(*mut PaThreadedMainloop);
pub(super) pub(super) type PaThreadedMainloopSignalFn = unsafe extern "C" fn(*mut PaThreadedMainloop, c_int);
pub(super) type PaContextNewFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut PaContext;
pub(super) type PaContextConnectFn =
    unsafe extern "C" fn(*mut PaContext, *const c_char, c_int, *const c_void) -> c_int;
pub(super) type PaContextGetStateFn = unsafe extern "C" fn(*const PaContext) -> c_int;
pub(super) type PaContextDisconnectFn = unsafe extern "C" fn(*mut PaContext);
pub(super) type PaContextUnrefFn = unsafe extern "C" fn(*mut PaContext);
pub(super) type PaStreamNewFn = unsafe extern "C" fn(
    *mut PaContext,
    *const c_char,
    *const PaSampleSpec,
    *const c_void,
) -> *mut PaStream;
pub(super) type PaStreamConnectRecordFn =
    unsafe extern "C" fn(*mut PaStream, *const c_char, *const PaBufferAttr, c_int) -> c_int;
pub(super) type PaStreamGetStateFn = unsafe extern "C" fn(*const PaStream) -> c_int;
pub(super) type PaStreamReadCallbackFn = unsafe extern "C" fn(*mut PaStream, usize, *mut c_void);
pub(super) type PaStreamStateCallbackFn = unsafe extern "C" fn(*mut PaStream, *mut c_void);
pub(super) type PaStreamSetReadCallbackFn =
    unsafe extern "C" fn(*mut PaStream, Option<PaStreamReadCallbackFn>, *mut c_void);
pub(super) type PaStreamSetStateCallbackFn =
    unsafe extern "C" fn(*mut PaStream, Option<PaStreamStateCallbackFn>, *mut c_void);
pub(super) type PaStreamPeekFn = unsafe extern "C" fn(*mut PaStream, *mut *const c_void, *mut usize) -> c_int;
pub(super) type PaStreamDropFn = unsafe extern "C" fn(*mut PaStream) -> c_int;
pub(super) type PaStreamDisconnectFn = unsafe extern "C" fn(*mut PaStream) -> c_int;
pub(super) type PaStreamUnrefFn = unsafe extern "C" fn(*mut PaStream);

/// 动态加载的 `libpulse.so.0` 函数表；所有指针仅在拥有对应 mainloop 锁时使用。
pub(super) struct PulseApi {
    _lib: Library,
    pub(super) mainloop_new: PaThreadedMainloopNewFn,
    pub(super) mainloop_get_api: PaThreadedMainloopGetApiFn,
    pub(super) mainloop_start: PaThreadedMainloopStartFn,
    pub(super) mainloop_stop: PaThreadedMainloopStopFn,
    pub(super) mainloop_free: PaThreadedMainloopFreeFn,
    pub(super) mainloop_lock: PaThreadedMainloopLockFn,
    pub(super) mainloop_unlock: PaThreadedMainloopUnlockFn,
    pub(super) mainloop_wait: PaThreadedMainloopWaitFn,
    pub(super) mainloop_signal: PaThreadedMainloopSignalFn,
    pub(super) context_new: PaContextNewFn,
    pub(super) context_connect: PaContextConnectFn,
    pub(super) context_get_state: PaContextGetStateFn,
    pub(super) context_disconnect: PaContextDisconnectFn,
    pub(super) context_unref: PaContextUnrefFn,
    pub(super) stream_new: PaStreamNewFn,
    pub(super) stream_connect_record: PaStreamConnectRecordFn,
    pub(super) stream_get_state: PaStreamGetStateFn,
    pub(super) stream_set_read_callback: PaStreamSetReadCallbackFn,
    pub(super) stream_set_state_callback: PaStreamSetStateCallbackFn,
    pub(super) stream_peek: PaStreamPeekFn,
    pub(super) stream_drop: PaStreamDropFn,
    pub(super) stream_disconnect: PaStreamDisconnectFn,
    pub(super) stream_unref: PaStreamUnrefFn,
}

// SAFETY: `PulseApi` 只持有不变动态库句柄与 C 函数指针，不持有任何流状态。
unsafe impl Send for PulseApi {}
// SAFETY: 同上；具体 context/stream 的并发访问由 threaded mainloop 锁串行化。
unsafe impl Sync for PulseApi {}

static PULSE_API: OnceLock<Result<PulseApi, String>> = OnceLock::new();

/// 从动态库复制一个 C 函数指针，统一报告缺失符号，避免运行期才暴露链接错误。
unsafe fn load_symbol<T: Copy>(
    lib: &Library,
    name: &'static [u8],
    label: &str,
) -> Result<T, String> {
    // SAFETY: 调用方提供的 name 均以 NUL 结尾，T 均为对应 C 签名的函数指针类型。
    unsafe { lib.get::<T>(name) }
        .map(|symbol| *symbol)
        .map_err(|err| format!("缺少符号 {label}：{err}"))
}

/// 运行期动态加载 `libpulse.so.0`（同时兼容 PulseAudio 与 PipeWire 的兼容层）。
pub(super) fn load_pulse_api() -> Result<&'static PulseApi, AppError> {
    let result = PULSE_API.get_or_init(|| {
        // SAFETY: 按标准 SONAME 动态解析 PulseAudio 稳定 C ABI 符号。
        unsafe {
            let lib = Library::new("libpulse.so.0")
                .or_else(|_| Library::new("libpulse.so"))
                .map_err(|err| format!("无法动态加载 libpulse.so.0：{err}"))?;
            Ok(PulseApi {
                mainloop_new: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_new\0",
                    "pa_threaded_mainloop_new",
                )?,
                mainloop_get_api: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_get_api\0",
                    "pa_threaded_mainloop_get_api",
                )?,
                mainloop_start: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_start\0",
                    "pa_threaded_mainloop_start",
                )?,
                mainloop_stop: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_stop\0",
                    "pa_threaded_mainloop_stop",
                )?,
                mainloop_free: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_free\0",
                    "pa_threaded_mainloop_free",
                )?,
                mainloop_lock: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_lock\0",
                    "pa_threaded_mainloop_lock",
                )?,
                mainloop_unlock: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_unlock\0",
                    "pa_threaded_mainloop_unlock",
                )?,
                mainloop_wait: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_wait\0",
                    "pa_threaded_mainloop_wait",
                )?,
                mainloop_signal: load_symbol(
                    &lib,
                    b"pa_threaded_mainloop_signal\0",
                    "pa_threaded_mainloop_signal",
                )?,
                context_new: load_symbol(&lib, b"pa_context_new\0", "pa_context_new")?,
                context_connect: load_symbol(&lib, b"pa_context_connect\0", "pa_context_connect")?,
                context_get_state: load_symbol(
                    &lib,
                    b"pa_context_get_state\0",
                    "pa_context_get_state",
                )?,
                context_disconnect: load_symbol(
                    &lib,
                    b"pa_context_disconnect\0",
                    "pa_context_disconnect",
                )?,
                context_unref: load_symbol(&lib, b"pa_context_unref\0", "pa_context_unref")?,
                stream_new: load_symbol(&lib, b"pa_stream_new\0", "pa_stream_new")?,
                stream_connect_record: load_symbol(
                    &lib,
                    b"pa_stream_connect_record\0",
                    "pa_stream_connect_record",
                )?,
                stream_get_state: load_symbol(
                    &lib,
                    b"pa_stream_get_state\0",
                    "pa_stream_get_state",
                )?,
                stream_set_read_callback: load_symbol(
                    &lib,
                    b"pa_stream_set_read_callback\0",
                    "pa_stream_set_read_callback",
                )?,
                stream_set_state_callback: load_symbol(
                    &lib,
                    b"pa_stream_set_state_callback\0",
                    "pa_stream_set_state_callback",
                )?,
                stream_peek: load_symbol(&lib, b"pa_stream_peek\0", "pa_stream_peek")?,
                stream_drop: load_symbol(&lib, b"pa_stream_drop\0", "pa_stream_drop")?,
                stream_disconnect: load_symbol(
                    &lib,
                    b"pa_stream_disconnect\0",
                    "pa_stream_disconnect",
                )?,
                stream_unref: load_symbol(&lib, b"pa_stream_unref\0", "pa_stream_unref")?,
                _lib: lib,
            })
        }
    });
    result.as_ref().map_err(|msg| AppError::Media(msg.clone()))
}
