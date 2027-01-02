//! Linux PipeWire 0.3 运行时动态加载采集模块（零 GStreamer、零构建期 `libpipewire-0.3-dev`/`libclang` 依赖）。
//!
//! 通过 `libloading` 在运行期按需 `dlopen("libpipewire-0.3.so.0")`，直连 XDG Desktop Portal
//! `OpenPipeWireRemote` 返回的 `OwnedFd`，内置纯 Rust SPA POD 构造与解析器，以 Latest-Frame-Wins
//! 策略向 `AtomicLatestFrameSlot<CapturedFrame>` 交付紧凑 `BGRA8` 帧。
//!
//! @author kongweiguang

mod callbacks;
mod ffi;
mod spa_pod;

use std::{
    ffi::{CString, c_void},
    os::fd::{IntoRawFd, OwnedFd},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use nndesk_session_core::{
    AppError,
    ports::media::{CaptureOutcome, CapturedFrame},
};
use tracing::info;

pub use self::ffi::is_pipewire_runtime_available;
use self::{
    callbacks::{
        PipeWireStreamCallbackState, on_stream_param_changed, on_stream_process,
        on_stream_state_changed,
    },
    ffi::{
        PW_DIRECTION_INPUT, PW_ID_ANY, PW_STREAM_FLAG_AUTOCONNECT, PW_STREAM_FLAG_MAP_BUFFERS,
        PW_VERSION_STREAM_EVENTS, PipeWireApi, PwContext, PwCore, PwStream, PwStreamEvents,
        PwThreadLoop, SPA_VIDEO_FORMAT_BGRA, SpaHook, SpaPod, load_pipewire_api,
    },
    spa_pod::build_enum_video_format_pod,
};
use crate::frame_pool::{AtomicLatestFrameSlot, FrameBufferPool};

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
