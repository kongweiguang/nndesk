//! Linux PipeWire 0.3 运行时动态加载采集模块（零 GStreamer、零构建期 `libpipewire-0.3-dev`/`libclang` 依赖）。
//!
//! 通过 `libloading` 在运行期按需 `dlopen("libpipewire-0.3.so.0")`，直连 XDG Desktop Portal
//! `OpenPipeWireRemote` 返回的 `OwnedFd`，内置纯 Rust SPA POD 构造与解析器，以 Latest-Frame-Wins
//! 策略向 `AtomicLatestFrameSlot<CapturedFrame>` 交付紧凑 `BGRA8` 帧。
//!
//! @author kongweiguang

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    os::fd::{IntoRawFd, OwnedFd},
    ptr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use libloading::Library;
use nndesk_application::{
    AppError,
    ports::media::{CaptureOutcome, CapturedFrame, PixelFormat},
};
use tracing::{debug, info, warn};

use crate::frame_pool::{AtomicLatestFrameSlot, FrameBufferPool};

// === PipeWire / SPA 稳定 ABI 常量 ===

const PW_ID_ANY: u32 = u32::MAX;
const PW_DIRECTION_INPUT: u32 = 0;
const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
const PW_VERSION_STREAM_EVENTS: u32 = 0;

const PW_STREAM_STATE_ERROR: c_int = -1;
const PW_STREAM_STATE_UNCONNECTED: c_int = 0;
const PW_STREAM_STATE_PAUSED: c_int = 2;
const PW_STREAM_STATE_STREAMING: c_int = 3;

const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_RECTANGLE: u32 = 10;
const SPA_TYPE_FRACTION: u32 = 11;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_CHOICE: u32 = 19;

const SPA_CHOICE_RANGE: u32 = 2;
const SPA_CHOICE_ENUM: u32 = 3;

const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 0x40004;

const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_FORMAT: u32 = 4;
const SPA_PARAM_BUFFERS: u32 = 5;

const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;
const SPA_FORMAT_VIDEO_MAX_FRAMERATE: u32 = 0x20005;

const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
const SPA_VIDEO_FORMAT_BGRA: u32 = 12;

const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 5;
const SPA_DATA_MEM_PTR: u32 = 1;
const SPA_DATA_MEM_FD: u32 = 2;
const SPA_DATA_DMA_BUF: u32 = 3;
const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1;

// === 不透明 C 句柄与稳定 ABI 结构体 ===

#[repr(C)]
struct PwThreadLoop {
    _private: [u8; 0],
}

#[repr(C)]
struct PwLoop {
    _private: [u8; 0],
}

#[repr(C)]
struct PwContext {
    _private: [u8; 0],
}

#[repr(C)]
struct PwCore {
    _private: [u8; 0],
}

#[repr(C)]
struct PwStream {
    _private: [u8; 0],
}

#[repr(C)]
struct PwProperties {
    _private: [u8; 0],
}

#[repr(C)]
struct SpaPod {
    size: u32,
    pod_type: u32,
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
struct SpaHook {
    link: SpaList,
    cb: SpaCallbacks,
    removed: Option<unsafe extern "C" fn(*mut SpaHook)>,
    priv_data: *mut c_void,
}

impl SpaHook {
    /// 构造零初始化的 SPA 回调钩子结构体。
    const fn zeroed() -> Self {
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
struct PwStreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const SpaPod)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    data_type: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaMeta {
    meta_type: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut SpaMeta,
    datas: *mut SpaData,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

/// 动态解析的 `libpipewire-0.3.so.0` 函数表，进程级缓存以避免重复 `dlopen` 与 `pw_init`。
struct PipeWireApi {
    _lib: Library,
    pw_thread_loop_new: unsafe extern "C" fn(*const c_char, *const c_void) -> *mut PwThreadLoop,
    pw_thread_loop_start: unsafe extern "C" fn(*mut PwThreadLoop) -> c_int,
    pw_thread_loop_stop: unsafe extern "C" fn(*mut PwThreadLoop),
    pw_thread_loop_destroy: unsafe extern "C" fn(*mut PwThreadLoop),
    pw_thread_loop_lock: unsafe extern "C" fn(*mut PwThreadLoop),
    pw_thread_loop_unlock: unsafe extern "C" fn(*mut PwThreadLoop),
    pw_thread_loop_get_loop: unsafe extern "C" fn(*mut PwThreadLoop) -> *mut PwLoop,
    pw_context_new: unsafe extern "C" fn(*mut PwLoop, *mut PwProperties, usize) -> *mut PwContext,
    pw_context_connect_fd:
        unsafe extern "C" fn(*mut PwContext, c_int, *mut PwProperties, usize) -> *mut PwCore,
    pw_context_destroy: unsafe extern "C" fn(*mut PwContext),
    pw_core_disconnect: unsafe extern "C" fn(*mut PwCore) -> c_int,
    pw_properties_new_string: unsafe extern "C" fn(*const c_char) -> *mut PwProperties,
    pw_stream_new:
        unsafe extern "C" fn(*mut PwCore, *const c_char, *mut PwProperties) -> *mut PwStream,
    pw_stream_add_listener:
        unsafe extern "C" fn(*mut PwStream, *mut SpaHook, *const PwStreamEvents, *mut c_void),
    pw_stream_connect:
        unsafe extern "C" fn(*mut PwStream, u32, u32, u32, *const *const SpaPod, u32) -> c_int,
    pw_stream_disconnect: unsafe extern "C" fn(*mut PwStream) -> c_int,
    pw_stream_destroy: unsafe extern "C" fn(*mut PwStream),
    pw_stream_update_params:
        unsafe extern "C" fn(*mut PwStream, *const *const SpaPod, u32) -> c_int,
    pw_stream_dequeue_buffer: unsafe extern "C" fn(*mut PwStream) -> *mut PwBuffer,
    pw_stream_queue_buffer: unsafe extern "C" fn(*mut PwStream, *mut PwBuffer) -> c_int,
}

// SAFETY: `PipeWireApi` 仅保存只读动态库句柄及函数指针，在全进程多线程间只读共享。
unsafe impl Send for PipeWireApi {}
// SAFETY: 同上，PipeWire C API 本身依赖调用侧持 `pw_thread_loop_lock` 同步，函数表本身无可变状态。
unsafe impl Sync for PipeWireApi {}

static PIPEWIRE_API: OnceLock<Result<PipeWireApi, String>> = OnceLock::new();

/// 运行期动态加载 `libpipewire-0.3.so.0` 并执行一次进程级 `pw_init`。
fn load_pipewire_api() -> Result<&'static PipeWireApi, AppError> {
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

/// PipeWire 回调线程与采集消费者之间的共享状态。
struct PipeWireStreamCallbackState {
    api: &'static PipeWireApi,
    stream: *mut PwStream,
    display_id: u16,
    pool: FrameBufferPool,
    latest_slot: Arc<AtomicLatestFrameSlot<CapturedFrame>>,
    negotiated_width: AtomicU32,
    negotiated_height: AtomicU32,
    negotiated_format: AtomicU32,
    has_streamed: AtomicBool,
    stream_dead: AtomicBool,
}

/// 运行期动态加载的 PipeWire 视频采集会话：以 Latest-Frame-Wins 交付 `BGRA8` 帧。
pub struct PipeWireDlStream {
    api: &'static PipeWireApi,
    thread_loop: *mut PwThreadLoop,
    context: *mut PwContext,
    core: *mut PwCore,
    stream: *mut PwStream,
    _hook: Box<SpaHook>,
    _events: Box<PwStreamEvents>,
    callback_state: *mut PipeWireStreamCallbackState,
    latest_slot: Arc<AtomicLatestFrameSlot<CapturedFrame>>,
}

// SAFETY: `PipeWireDlStream` 独占底层 PipeWire C 句柄所有权，并在 `Drop` 时严格加锁有序释放，
// 所有帧交付经由线程安全的 `AtomicLatestFrameSlot` 完成。
unsafe impl Send for PipeWireDlStream {}

impl PipeWireDlStream {
    /// 基于 Portal `OpenPipeWireRemote` 返回的 `OwnedFd` 与目标 `node_id` 建立 PipeWire 采集流。
    pub fn connect(
        pipewire_fd: OwnedFd,
        node_id: u32,
        display_id: u16,
        preferred_width: u32,
        preferred_height: u32,
        pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        let api = load_pipewire_api()?;
        let loop_name = CString::new("nndesk-pipewire")
            .map_err(|err| AppError::Media(format!("构造 PipeWire 线程名失败：{err}")))?;
        let stream_name = CString::new("NNDesk Screen Capture")
            .map_err(|err| AppError::Media(format!("构造 PipeWire 流名失败：{err}")))?;
        let props_str = CString::new("media.type=Video media.category=Capture media.role=Screen")
            .map_err(|err| AppError::Media(format!("构造 PipeWire 属性失败：{err}")))?;

        let raw_fd = pipewire_fd.into_raw_fd();

        // SAFETY: 遵循 PipeWire 线程循环生命周期规范，出错路径逐级回收句柄与 fd。
        unsafe {
            let thread_loop = (api.pw_thread_loop_new)(loop_name.as_ptr(), ptr::null());
            if thread_loop.is_null() {
                libc::close(raw_fd);
                return Err(AppError::Media("pw_thread_loop_new 返回空指针".to_owned()));
            }
            if (api.pw_thread_loop_start)(thread_loop) < 0 {
                (api.pw_thread_loop_destroy)(thread_loop);
                libc::close(raw_fd);
                return Err(AppError::Media("pw_thread_loop_start 启动失败".to_owned()));
            }

            (api.pw_thread_loop_lock)(thread_loop);
            let pw_loop = (api.pw_thread_loop_get_loop)(thread_loop);
            let context = (api.pw_context_new)(pw_loop, ptr::null_mut(), 0);
            if context.is_null() {
                (api.pw_thread_loop_unlock)(thread_loop);
                (api.pw_thread_loop_stop)(thread_loop);
                (api.pw_thread_loop_destroy)(thread_loop);
                libc::close(raw_fd);
                return Err(AppError::Media("pw_context_new 返回空指针".to_owned()));
            }

            let core = (api.pw_context_connect_fd)(context, raw_fd, ptr::null_mut(), 0);
            if core.is_null() {
                // PipeWire 文档明确：connect_fd 失败时不会接管 fd，调用方必须关闭以防泄漏。
                libc::close(raw_fd);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_unlock)(thread_loop);
                (api.pw_thread_loop_stop)(thread_loop);
                (api.pw_thread_loop_destroy)(thread_loop);
                return Err(AppError::Media(
                    "pw_context_connect_fd 连接 Portal PipeWire 套接字失败".to_owned(),
                ));
            }

            let props = (api.pw_properties_new_string)(props_str.as_ptr());
            let stream = (api.pw_stream_new)(core, stream_name.as_ptr(), props);
            if stream.is_null() {
                (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_unlock)(thread_loop);
                (api.pw_thread_loop_stop)(thread_loop);
                (api.pw_thread_loop_destroy)(thread_loop);
                return Err(AppError::Media("pw_stream_new 创建采集流失败".to_owned()));
            }

            let latest_slot = Arc::new(AtomicLatestFrameSlot::new());
            let callback_state = Box::into_raw(Box::new(PipeWireStreamCallbackState {
                api,
                stream,
                display_id,
                pool,
                latest_slot: Arc::clone(&latest_slot),
                negotiated_width: AtomicU32::new(preferred_width),
                negotiated_height: AtomicU32::new(preferred_height),
                negotiated_format: AtomicU32::new(SPA_VIDEO_FORMAT_BGRA),
                has_streamed: AtomicBool::new(false),
                stream_dead: AtomicBool::new(false),
            }));

            let mut hook = Box::new(SpaHook::zeroed());
            let events = Box::new(PwStreamEvents {
                version: PW_VERSION_STREAM_EVENTS,
                destroy: None,
                state_changed: Some(on_stream_state_changed),
                control_info: None,
                io_changed: None,
                param_changed: Some(on_stream_param_changed),
                add_buffer: None,
                remove_buffer: None,
                process: Some(on_stream_process),
                drained: None,
            });

            (api.pw_stream_add_listener)(
                stream,
                hook.as_mut(),
                events.as_ref(),
                callback_state.cast::<c_void>(),
            );

            let format_pod =
                build_enum_video_format_pod(preferred_width.max(1), preferred_height.max(1), 60);
            let params_ptrs = [format_pod.as_ptr().cast::<SpaPod>()];
            let target_node = if node_id == 0 { PW_ID_ANY } else { node_id };
            let flags = PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS;
            let ret = (api.pw_stream_connect)(
                stream,
                PW_DIRECTION_INPUT,
                target_node,
                flags,
                params_ptrs.as_ptr(),
                params_ptrs.len() as u32,
            );
            (api.pw_thread_loop_unlock)(thread_loop);

            if ret < 0 {
                (api.pw_thread_loop_lock)(thread_loop);
                (api.pw_stream_disconnect)(stream);
                (api.pw_stream_destroy)(stream);
                (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_unlock)(thread_loop);
                (api.pw_thread_loop_stop)(thread_loop);
                (api.pw_thread_loop_destroy)(thread_loop);
                drop(Box::from_raw(callback_state));
                return Err(AppError::Media(format!(
                    "pw_stream_connect(node={node_id}) 失败，错误码：{ret}"
                )));
            }

            info!(
                node_id,
                display_id, preferred_width, preferred_height, "PipeWire 动态加载采集流已启动"
            );

            Ok(Self {
                api,
                thread_loop,
                context,
                core,
                stream,
                _hook: hook,
                _events: events,
                callback_state,
                latest_slot,
            })
        }
    }

    /// 等待并返回最新一帧；若流已断开返回 `AccessLost`，超时无新画面返回 `Unchanged`。
    pub fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        // SAFETY: `callback_state` 在 `Self` 存活期内始终有效且只读访问原子标志。
        let dead = unsafe { (*self.callback_state).stream_dead.load(Ordering::Acquire) };
        if dead {
            return Ok(CaptureOutcome::AccessLost);
        }
        let wait = Duration::from_millis(u64::from(timeout_ms));
        match self.latest_slot.wait_latest(wait) {
            Some(frame) => Ok(CaptureOutcome::Frame(frame)),
            None => {
                let dead_after =
                    unsafe { (*self.callback_state).stream_dead.load(Ordering::Acquire) };
                if dead_after {
                    Ok(CaptureOutcome::AccessLost)
                } else {
                    Ok(CaptureOutcome::Unchanged)
                }
            }
        }
    }

    /// 返回当前已协商的视频宽高 `(width, height)`。
    pub fn negotiated_size(&self) -> (u32, u32) {
        // SAFETY: `callback_state` 在 `Self` 存活期内有效。
        unsafe {
            let state = &*self.callback_state;
            (
                state.negotiated_width.load(Ordering::Acquire),
                state.negotiated_height.load(Ordering::Acquire),
            )
        }
    }
}

impl Drop for PipeWireDlStream {
    fn drop(&mut self) {
        self.latest_slot.close();
        // SAFETY: 按 PipeWire 官方逆序锁内销毁 stream/core/context，停线程后再释放 callback_state。
        unsafe {
            (self.api.pw_thread_loop_lock)(self.thread_loop);
            if !self.stream.is_null() {
                let _ = (self.api.pw_stream_disconnect)(self.stream);
                (self.api.pw_stream_destroy)(self.stream);
                self.stream = ptr::null_mut();
            }
            if !self.core.is_null() {
                let _ = (self.api.pw_core_disconnect)(self.core);
                self.core = ptr::null_mut();
            }
            if !self.context.is_null() {
                (self.api.pw_context_destroy)(self.context);
                self.context = ptr::null_mut();
            }
            (self.api.pw_thread_loop_unlock)(self.thread_loop);
            (self.api.pw_thread_loop_stop)(self.thread_loop);
            (self.api.pw_thread_loop_destroy)(self.thread_loop);
            self.thread_loop = ptr::null_mut();

            if !self.callback_state.is_null() {
                drop(Box::from_raw(self.callback_state));
                self.callback_state = ptr::null_mut();
            }
        }
    }
}

// === PipeWire C 回调 ===

/// PipeWire 流状态变更回调：在进入错误/断开/停止流状态时置位 `stream_dead` 唤醒消费者重建。
unsafe extern "C" fn on_stream_state_changed(
    user_data: *mut c_void,
    old: c_int,
    state: c_int,
    error: *const c_char,
) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: `user_data` 由 `PipeWireDlStream::connect` 绑定且在线程停止前始终有效。
    let st = unsafe { &*user_data.cast::<PipeWireStreamCallbackState>() };
    let err_text = if error.is_null() {
        ""
    } else {
        // SAFETY: PipeWire 保证非空错误消息为 NUL 结尾 C 字符串。
        unsafe { CStr::from_ptr(error) }.to_str().unwrap_or("")
    };
    debug!(old, state, err_text, "PipeWire 流状态变化");

    match state {
        PW_STREAM_STATE_STREAMING => {
            st.has_streamed.store(true, Ordering::Release);
        }
        PW_STREAM_STATE_PAUSED if old == PW_STREAM_STATE_STREAMING => {
            st.stream_dead.store(true, Ordering::Release);
            st.latest_slot.close();
        }
        PW_STREAM_STATE_ERROR | PW_STREAM_STATE_UNCONNECTED => {
            if !err_text.is_empty() {
                warn!("PipeWire 采集流异常退出：{err_text}");
            }
            st.stream_dead.store(true, Ordering::Release);
            st.latest_slot.close();
        }
        _ => {}
    }
}

/// PipeWire 格式参数协商回调：解析协商后的像素格式与宽高，并确认 `MemPtr | MemFd` 缓冲类型。
unsafe extern "C" fn on_stream_param_changed(
    user_data: *mut c_void,
    id: u32,
    param: *const SpaPod,
) {
    if user_data.is_null() || id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    // SAFETY: `user_data` 指向有效回调状态，`param` 为 PipeWire 线程循环内的有效 SPA POD。
    let st = unsafe { &*user_data.cast::<PipeWireStreamCallbackState>() };
    let Some(parsed) = (unsafe { parse_video_format_pod(param) }) else {
        return;
    };

    st.negotiated_width.store(parsed.width, Ordering::Release);
    st.negotiated_height.store(parsed.height, Ordering::Release);
    st.negotiated_format.store(parsed.format, Ordering::Release);
    debug!(
        width = parsed.width,
        height = parsed.height,
        spa_format = parsed.format,
        "PipeWire 视频格式协商完成"
    );

    let buffer_pod = build_param_buffers_pod((1 << SPA_DATA_MEM_PTR) | (1 << SPA_DATA_MEM_FD));
    let params = [buffer_pod.as_ptr().cast::<SpaPod>()];
    // SAFETY: 在 PipeWire 回调线程内更新本流缓冲参数。
    let _ = unsafe { (st.api.pw_stream_update_params)(st.stream, params.as_ptr(), 1) };
}

/// PipeWire 帧到达回调：排空队列仅保留最新一帧（Latest-Frame-Wins），转码/拷贝为 `BGRA8` 投递槽位。
unsafe extern "C" fn on_stream_process(user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: `user_data` 在流销毁与线程停止前始终有效。
    let st = unsafe { &*user_data.cast::<PipeWireStreamCallbackState>() };

    // 1. 排空队列，只保留最新一帧，立即归还过期缓冲避免 PipeWire 缓冲池耗尽。
    let mut latest_buf: *mut PwBuffer = ptr::null_mut();
    loop {
        // SAFETY: 在 PipeWire process 回调内调用 dequeue/queue。
        let next = unsafe { (st.api.pw_stream_dequeue_buffer)(st.stream) };
        if next.is_null() {
            break;
        }
        if !latest_buf.is_null() {
            unsafe {
                let _ = (st.api.pw_stream_queue_buffer)(st.stream, latest_buf);
            }
        }
        latest_buf = next;
    }

    if latest_buf.is_null() {
        return;
    }

    // 2. 从最新缓冲提取像素数据并归还缓冲给 PipeWire。
    let frame_opt = unsafe { extract_bgra_frame_from_pw_buffer(st, latest_buf) };
    // SAFETY: 完成拷贝后立刻归还缓冲。
    unsafe {
        let _ = (st.api.pw_stream_queue_buffer)(st.stream, latest_buf);
    }

    if let Some(frame) = frame_opt
        && let Some(evicted) = st.latest_slot.push(frame)
    {
        st.pool.recycle(evicted.data);
    }
}

/// `SPA_DATA_MemFd` 临时 `mmap` 映射的 RAII 守卫，确保退出函数时严格配对 `munmap`。
struct MappedFdGuard {
    base: *mut c_void,
    len: usize,
}

impl Drop for MappedFdGuard {
    /// 解除 `mmap` 映射，避免进程虚拟地址空间泄漏。
    fn drop(&mut self) {
        if !self.base.is_null() && self.len > 0 {
            // SAFETY: `self.base` 与 `self.len` 来自上方配对成功的 `libc::mmap`。
            unsafe {
                let _ = libc::munmap(self.base, self.len);
            }
            self.base = ptr::null_mut();
        }
    }
}

/// 将 `PwBuffer` 中的内存帧安全拷贝为紧凑 `BGRA8` `CapturedFrame`（兼容 `BGRA`/`BGRx`/`RGBA`/`RGBx`）。
///
/// B15 与安全约束：
/// - 显式校验 `d0.data_type`，绝不对 `SPA_DATA_DmaBuf` 或未知类型盲目解引用 `d0.data`；
/// - `SPA_DATA_MemFd` 未预映射时按页对齐安全 `mmap` 并由 RAII 守卫 `munmap`，严格遵守 `d0.mapoffset`；
/// - 拒绝负 `chunk.stride < 0`，杜绝把底朝上缓冲误按默认正步长读取导致花屏或越界。
unsafe fn extract_bgra_frame_from_pw_buffer(
    st: &PipeWireStreamCallbackState,
    pw_buf: *mut PwBuffer,
) -> Option<CapturedFrame> {
    // SAFETY: 由调用方保证 `pw_buf` 非空且在 queue_buffer 之前有效。
    let spa_buf = unsafe { (*pw_buf).buffer };
    if spa_buf.is_null() {
        return None;
    }
    let n_datas = unsafe { (*spa_buf).n_datas };
    let datas = unsafe { (*spa_buf).datas };
    if n_datas == 0 || datas.is_null() {
        return None;
    }
    let d0 = unsafe { &*datas };
    if d0.chunk.is_null() {
        return None;
    }
    let chunk = unsafe { &*d0.chunk };
    if (chunk.flags & SPA_CHUNK_FLAG_CORRUPTED) != 0 || chunk.size == 0 || chunk.stride < 0 {
        return None;
    }

    let width = st.negotiated_width.load(Ordering::Acquire);
    let height = st.negotiated_height.load(Ordering::Acquire);
    let format = st.negotiated_format.load(Ordering::Acquire);
    if width == 0 || height == 0 {
        return None;
    }

    let dst_stride = width.checked_mul(4)?;
    let src_stride = if chunk.stride > 0 {
        chunk.stride as usize
    } else {
        dst_stride as usize
    };
    let offset = chunk.offset as usize;
    let total_avail = (d0.maxsize as usize).min(offset.saturating_add(chunk.size as usize));
    let needed_end = offset.checked_add(src_stride.checked_mul(height as usize)?)?;
    if total_avail < needed_end || src_stride < dst_stride as usize {
        return None;
    }

    let _mmap_guard: Option<MappedFdGuard>;
    let data_base: *const u8 = match d0.data_type {
        SPA_DATA_MEM_PTR => {
            if d0.data.is_null() {
                return None;
            }
            _mmap_guard = None;
            d0.data.cast::<u8>()
        }
        SPA_DATA_MEM_FD => {
            if !d0.data.is_null() {
                _mmap_guard = None;
                d0.data.cast::<u8>()
            } else {
                if d0.fd < 0 || d0.fd > i64::from(c_int::MAX) {
                    return None;
                }
                let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
                let raw_off = u64::from(d0.mapoffset);
                let aligned_off = (raw_off / page_size) * page_size;
                let delta = (raw_off - aligned_off) as usize;
                let map_len = delta.checked_add(needed_end)?;
                let mapped = unsafe {
                    libc::mmap(
                        ptr::null_mut(),
                        map_len,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        d0.fd as c_int,
                        aligned_off as libc::off_t,
                    )
                };
                if mapped == libc::MAP_FAILED || mapped.is_null() {
                    return None;
                }
                _mmap_guard = Some(MappedFdGuard {
                    base: mapped,
                    len: map_len,
                });
                unsafe { mapped.cast::<u8>().add(delta) }
            }
        }
        SPA_DATA_DMA_BUF => {
            // DMA-BUF 需要 EGL/VAAPI 或 DMA_BUF_IOCTL_SYNC 导入，严禁直接解引用裸指针。
            debug!("PipeWire 交付未映射的 SPA_DATA_DmaBuf 缓冲，安全跳过以避免非法内存解引用");
            return None;
        }
        unknown => {
            debug!(
                data_type = unknown,
                "PipeWire 交付未知 SPA 数据类型，安全跳过"
            );
            return None;
        }
    };

    // SAFETY: 已按 `data_type` 校验指针来源且 `offset + src_stride * height <= d0.maxsize`。
    let src_slice =
        unsafe { std::slice::from_raw_parts(data_base.add(offset), needed_end - offset) };

    let total_bytes = (dst_stride as usize).checked_mul(height as usize)?;
    let mut pooled = st.pool.acquire_sized(total_bytes);
    let dst = pooled.as_vec_mut();
    let row_bytes = dst_stride as usize;

    for row in 0..height as usize {
        let src_row = &src_slice[row * src_stride..row * src_stride + row_bytes];
        let dst_row = &mut dst[row * row_bytes..(row + 1) * row_bytes];
        match format {
            SPA_VIDEO_FORMAT_BGRA => {
                dst_row.copy_from_slice(src_row);
            }
            SPA_VIDEO_FORMAT_BGRX => {
                dst_row.copy_from_slice(src_row);
                for px in dst_row.as_chunks_mut::<4>().0 {
                    px[3] = 0xFF;
                }
            }
            SPA_VIDEO_FORMAT_RGBA | SPA_VIDEO_FORMAT_RGBX => {
                let opaque = format == SPA_VIDEO_FORMAT_RGBX;
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = if opaque { 0xFF } else { s[3] };
                }
            }
            _ => {
                dst_row.copy_from_slice(src_row);
            }
        }
    }

    Some(CapturedFrame {
        display_id: st.display_id,
        width,
        height,
        stride: dst_stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: now_unix_micros(),
        dirty_rects: Vec::new(),
        data: pooled.into_vec(),
        cursor: None,
    })
}

// === 纯 Rust SPA POD 构造与解析（免 libclang / spa C 头文件依赖） ===

/// 解析后的 SPA Raw Video 格式摘要。
struct ParsedSpaVideoFormat {
    format: u32,
    width: u32,
    height: u32,
}

/// 8 字节对齐的 SPA POD 二进制写入器。
struct SpaPodBuilder {
    buf: Vec<u8>,
}

impl SpaPodBuilder {
    /// 创建预分配容量的 SPA POD 写入器。
    fn new(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// 写入 `u32`（主机端序，与 PipeWire 本地 IPC ABI 一致）。
    fn push_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_ne_bytes());
    }

    /// 写入 `i32`。
    fn push_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_ne_bytes());
    }

    /// 补零填充至 8 字节边界（SPA POD 协议强制要求）。
    fn pad8(&mut self) {
        while !self.buf.len().is_multiple_of(8) {
            self.buf.push(0);
        }
    }

    /// 开启一个 SPA Object 帧并返回头部偏移供 `end_object` 回填尺寸。
    fn begin_object(&mut self, object_type: u32, object_id: u32) -> usize {
        let pos = self.buf.len();
        self.push_u32(0); // size placeholder
        self.push_u32(SPA_TYPE_OBJECT);
        self.push_u32(object_type);
        self.push_u32(object_id);
        pos
    }

    /// 回填 SPA Object 有效载荷字节数并执行 8 字节对齐。
    fn end_object(&mut self, start_pos: usize) {
        let body_size = (self.buf.len() - start_pos - 8) as u32;
        self.buf[start_pos..start_pos + 4].copy_from_slice(&body_size.to_ne_bytes());
        self.pad8();
    }

    /// 追加单个 `Id` 属性。
    fn add_prop_id(&mut self, key: u32, id: u32) {
        self.push_u32(key);
        self.push_u32(0); // flags
        self.push_u32(4); // pod.size
        self.push_u32(SPA_TYPE_ID);
        self.push_u32(id);
        self.pad8();
    }

    /// 追加单个 `Int` 属性。
    fn add_prop_int(&mut self, key: u32, value: i32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(4);
        self.push_u32(SPA_TYPE_INT);
        self.push_i32(value);
        self.pad8();
    }

    /// 追加 `Id` 枚举选择属性（首个元素作为首选默认值）。
    fn add_prop_choice_enum_ids(&mut self, key: u32, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        self.push_u32(key);
        self.push_u32(0);
        // Choice body = type(4) + flags(4) + child_pod(8) + (1 default + ids.len()) * 4
        let count = 1 + ids.len();
        let choice_body_size = 16 + (count * 4) as u32;
        self.push_u32(choice_body_size);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_ENUM);
        self.push_u32(0);
        self.push_u32(4); // child.size
        self.push_u32(SPA_TYPE_ID);
        self.push_u32(ids[0]); // default
        for &id in ids {
            self.push_u32(id);
        }
        self.pad8();
    }

    /// 追加 `Rectangle` 范围选择属性 `[default, min, max]`。
    fn add_prop_choice_range_rect(
        &mut self,
        key: u32,
        default_size: (u32, u32),
        min_size: (u32, u32),
        max_size: (u32, u32),
    ) {
        self.push_u32(key);
        self.push_u32(0);
        // 16 + 3 * 8 = 40
        self.push_u32(40);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_RANGE);
        self.push_u32(0);
        self.push_u32(8); // child.size
        self.push_u32(SPA_TYPE_RECTANGLE);
        for (w, h) in [default_size, min_size, max_size] {
            self.push_u32(w);
            self.push_u32(h);
        }
        self.pad8();
    }

    /// 追加单个 `Fraction` 属性。
    fn add_prop_fraction(&mut self, key: u32, num: u32, denom: u32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_FRACTION);
        self.push_u32(num);
        self.push_u32(denom);
        self.pad8();
    }

    /// 追加 `Fraction` 范围选择属性 `[default, min, max]`。
    fn add_prop_choice_range_fraction(
        &mut self,
        key: u32,
        default_fps: (u32, u32),
        min_fps: (u32, u32),
        max_fps: (u32, u32),
    ) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(40);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_RANGE);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_FRACTION);
        for (n, d) in [default_fps, min_fps, max_fps] {
            self.push_u32(n);
            self.push_u32(d);
        }
        self.pad8();
    }

    /// 返回严格 8 字节对齐的 POD 字数组，避免 `*const u8 -> *const SpaPod` 对齐告警。
    fn finish(mut self) -> Vec<u64> {
        self.pad8();
        let mut words = Vec::with_capacity(self.buf.len() / 8);
        for chunk in self.buf.as_chunks::<8>().0 {
            words.push(u64::from_ne_bytes(*chunk));
        }
        words
    }
}

/// 构造 `SPA_PARAM_EnumFormat` 视频协商 POD，优先请求 `BGRA`/`BGRx` 并兼容 `RGBA`/`RGBx`。
fn build_enum_video_format_pod(preferred_w: u32, preferred_h: u32, target_fps: u32) -> Vec<u64> {
    let mut b = SpaPodBuilder::new(512);
    let obj = b.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT);
    b.add_prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    b.add_prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    b.add_prop_choice_enum_ids(
        SPA_FORMAT_VIDEO_FORMAT,
        &[
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_RGBA,
            SPA_VIDEO_FORMAT_RGBX,
        ],
    );
    b.add_prop_choice_range_rect(
        SPA_FORMAT_VIDEO_SIZE,
        (preferred_w, preferred_h),
        (1, 1),
        (8192, 4320),
    );
    b.add_prop_fraction(SPA_FORMAT_VIDEO_FRAMERATE, 0, 1);
    b.add_prop_choice_range_fraction(
        SPA_FORMAT_VIDEO_MAX_FRAMERATE,
        (target_fps.max(1), 1),
        (0, 1),
        (240, 1),
    );
    b.end_object(obj);
    b.finish()
}

/// 构造 `SPA_PARAM_Buffers` 确认 POD，向 PipeWire 声明接受 `MemPtr | MemFd` 共享内存帧。
fn build_param_buffers_pod(data_type_mask: u32) -> Vec<u64> {
    let mut b = SpaPodBuilder::new(128);
    let obj = b.begin_object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS);
    b.add_prop_int(SPA_PARAM_BUFFERS_DATA_TYPE, data_type_mask as i32);
    b.end_object(obj);
    b.finish()
}

/// 解析 PipeWire 下发的 `SPA_PARAM_Format` POD，提取 Raw Video 像素格式与分辨率。
unsafe fn parse_video_format_pod(pod: *const SpaPod) -> Option<ParsedSpaVideoFormat> {
    // SAFETY: 由调用方保证 `pod` 为 PipeWire 传入的有效 SPA POD 指针。
    let header = unsafe { &*pod };
    if header.pod_type != SPA_TYPE_OBJECT || header.size < 8 {
        return None;
    }
    let total_bytes = 8usize.checked_add(header.size as usize)?;
    let bytes = unsafe { std::slice::from_raw_parts(pod.cast::<u8>(), total_bytes) };

    let mut media_type = 0u32;
    let mut media_subtype = 0u32;
    let mut video_format = 0u32;
    let mut width = 0u32;
    let mut height = 0u32;

    // Object body starts at offset 8: object_type(4) + object_id(4), props start at 16.
    let mut offset = 16usize;
    while offset + 16 <= bytes.len() {
        let key = read_ne_u32(bytes, offset)?;
        let val_size = read_ne_u32(bytes, offset + 8)? as usize;
        let val_type = read_ne_u32(bytes, offset + 12)?;
        let val_start = offset + 16;
        let val_end = val_start.checked_add(val_size)?;
        if val_end > bytes.len() {
            break;
        }
        match (key, val_type) {
            (SPA_FORMAT_MEDIA_TYPE, SPA_TYPE_ID) if val_size >= 4 => {
                media_type = read_ne_u32(bytes, val_start)?;
            }
            (SPA_FORMAT_MEDIA_SUBTYPE, SPA_TYPE_ID) if val_size >= 4 => {
                media_subtype = read_ne_u32(bytes, val_start)?;
            }
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_ID) if val_size >= 4 => {
                video_format = read_ne_u32(bytes, val_start)?;
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_RECTANGLE) if val_size >= 8 => {
                width = read_ne_u32(bytes, val_start)?;
                height = read_ne_u32(bytes, val_start + 4)?;
            }
            _ => {}
        }
        // 属性总长度为 16 + val_size，并按 SPA POD 规则向上对齐至 8 字节边界。
        let step = (16 + val_size + 7) & !7;
        offset = offset.checked_add(step)?;
    }

    if media_type != SPA_MEDIA_TYPE_VIDEO
        || media_subtype != SPA_MEDIA_SUBTYPE_RAW
        || width == 0
        || height == 0
    {
        return None;
    }

    Some(ParsedSpaVideoFormat {
        format: video_format,
        width,
        height,
    })
}

/// 从字节切片按主机端序安全读取 `u32`。
fn read_ne_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_ne_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
