//! PulseAudio threaded mainloop 唤醒原语与可取消 `.monitor` 录制流封装。
//!
//! 设计原因：与采集线程队列/编码循环解耦，确保 `PulseWake::signal` 与 `Drop`
//! 在同一把互斥锁下维护 mainloop 指针生命周期，消除关停期的 signal/free 竞态。
//!
//! @author kongweiguang

use std::{
    ffi::{CString, c_void},
    ptr,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nndesk_application::AppError;

use super::pulse_api::{
    PA_CONTEXT_FAILED, PA_CONTEXT_READY, PA_CONTEXT_TERMINATED, PA_SAMPLE_FLOAT32LE,
    PA_STREAM_FAILED, PA_STREAM_READY, PA_STREAM_TERMINATED, PaBufferAttr, PaContext,
    PaSampleSpec, PaStream, PaThreadedMainloop, PaThreadedMainloopSignalFn, PulseApi,
};
use crate::audio::{
    OPUS_AUDIO_FRAME_MS, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, samples_per_frame,
};

/// PulseAudio 原始字节暂存上限；超过时按完整 10ms 帧丢弃最旧数据，避免慢编码器无限堆积。
const MAX_PENDING_PULSE_BYTES: usize = 256 * 1024;
/// 异步 context/stream 建立的单项超时；取消标志会打断该轮询，不依赖无限等待。
const PULSE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 锁中毒时仍保留队列/唤醒状态机可恢复性，避免音频关闭路径因 panic poisoning 而永久阻塞。
fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}


/// 捕获器 Drop 与工作线程共享的 mainloop 唤醒句柄；Mutex 同时保护指针生命周期。
pub(super) struct PulseWake {
    api: &'static PulseApi,
    mainloop: Mutex<usize>,
}

impl PulseWake {
    pub(super) fn new(api: &'static PulseApi) -> Self {
        Self {
            api,
            mainloop: Mutex::new(0),
        }
    }

    /// 工作线程在流就绪后发布 mainloop；发布前 Drop 只设置停止标志即可。
    fn register(&self, mainloop: *mut PaThreadedMainloop) {
        *lock_unpoison(&self.mainloop) = mainloop as usize;
    }

    /// 工作线程销毁流前摘除指针；与 signal 同一把锁，确保不会出现 signal/free 竞态。
    fn clear(&self) {
        *lock_unpoison(&self.mainloop) = 0;
    }

    /// 在 mainloop 锁内 signal，唤醒正处于 `pa_threaded_mainloop_wait` 的采集线程。
    pub(super) fn signal(&self) {
        let guard = lock_unpoison(&self.mainloop);
        let mainloop = *guard as *mut PaThreadedMainloop;
        if mainloop.is_null() {
            return;
        }
        // SAFETY: guard 阻止工作线程 concurrently clear/free；mainloop 锁满足 PulseAudio 调用约定。
        unsafe {
            (self.api.mainloop_lock)(mainloop);
            (self.api.mainloop_signal)(mainloop, 0);
            (self.api.mainloop_unlock)(mainloop);
        }
    }
}

/// C 回调只做 signal，不分配、不访问 Rust 队列；数据 peek/drop统一由工作线程在主循环锁内完成。
struct PulseCallbackContext {
    mainloop: *mut PaThreadedMainloop,
    signal: PaThreadedMainloopSignalFn,
}

/// 转发 PulseAudio 回调到 mainloop signal；userdata 生命期由 `PulseStream` 的 Box 保证。
unsafe extern "C" fn signal_pulse_callback(userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: userdata 是 `PulseStream` 中稳定地址的 `PulseCallbackContext`，回调期间流未销毁。
    let context = unsafe { &*userdata.cast::<PulseCallbackContext>() };
    // SAFETY: PulseAudio 在持有 mainloop 锁的回调上下文中调用，signal 是文档允许操作。
    unsafe { (context.signal)(context.mainloop, 0) };
}

/// PulseAudio read callback（数据可读时唤醒工作线程）。
unsafe extern "C" fn pulse_read_callback(
    _stream: *mut PaStream,
    _nbytes: usize,
    userdata: *mut c_void,
) {
    // SAFETY: 仅转发不透明 userdata，不解引用 stream。
    unsafe { signal_pulse_callback(userdata) };
}

/// PulseAudio state callback（FAILED/TERMINATED 也必须唤醒，避免停在无数据 wait）。
unsafe extern "C" fn pulse_state_callback(_stream: *mut PaStream, userdata: *mut c_void) {
    // SAFETY: 仅转发不透明 userdata，不解引用 stream。
    unsafe { signal_pulse_callback(userdata) };
}

/// 工作线程独占的 PulseAudio context/stream；Drop 在同一线程按主循环约定释放。
pub(super) struct PulseStream {
    api: &'static PulseApi,
    wake: Arc<PulseWake>,
    mainloop: *mut PaThreadedMainloop,
    mainloop_started: bool,
    context: *mut PaContext,
    stream: *mut PaStream,
    _callback_context: Box<PulseCallbackContext>,
}

impl PulseStream {
    /// 建立可取消的 record stream；所有可能阻塞的状态等待均检查 stop 并设有期限。
    pub(super) fn open(
        api: &'static PulseApi,
        source_name: &str,
        wake: Arc<PulseWake>,
        stop: &AtomicBool,
    ) -> Result<Self, AppError> {
        let app_name =
            CString::new("nndesk").map_err(|err| AppError::Media(format!("应用名非法：{err}")))?;
        let stream_name = CString::new("nndesk-system-audio")
            .map_err(|err| AppError::Media(format!("流名非法：{err}")))?;
        let dev_name = CString::new(source_name)
            .map_err(|err| AppError::Media(format!("音频源名非法：{err}")))?;
        // SAFETY: 创建失败返回空指针；成功后由本结构独占并在 Drop 释放。
        let mainloop = unsafe { (api.mainloop_new)() };
        if mainloop.is_null() {
            return Err(AppError::Media("pa_threaded_mainloop_new 失败".to_owned()));
        }
        let callback_context = Box::new(PulseCallbackContext {
            mainloop,
            signal: api.mainloop_signal,
        });
        let mut result = Self {
            api,
            wake,
            mainloop,
            mainloop_started: false,
            context: ptr::null_mut(),
            stream: ptr::null_mut(),
            _callback_context: callback_context,
        };
        // SAFETY: mainloop 为新创建有效对象，启动失败由 Drop 按 started 标志处理。
        if unsafe { (api.mainloop_start)(mainloop) } < 0 {
            return Err(AppError::Media(
                "pa_threaded_mainloop_start 失败".to_owned(),
            ));
        }
        result.mainloop_started = true;
        // SAFETY: get_api 返回主循环拥有的稳定 API 指针，context_new 在锁内调用。
        let mainloop_api = unsafe { (api.mainloop_get_api)(mainloop) };
        if mainloop_api.is_null() {
            return Err(AppError::Media(
                "pa_threaded_mainloop_get_api 返回空指针".to_owned(),
            ));
        }
        unsafe {
            (api.mainloop_lock)(mainloop);
            result.context = (api.context_new)(mainloop_api, app_name.as_ptr());
            if !result.context.is_null() {
                (api.context_connect)(result.context, ptr::null(), 0, ptr::null());
            }
            (api.mainloop_unlock)(mainloop);
        }
        if result.context.is_null() {
            return Err(AppError::Media("pa_context_new 失败".to_owned()));
        }
        result.wait_for_context(stop)?;

        let spec = PaSampleSpec {
            format: PA_SAMPLE_FLOAT32LE,
            rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
        };
        let frame_bytes = (samples_per_frame(
            STREAM_AUDIO_SAMPLE_RATE,
            STREAM_AUDIO_CHANNELS,
            OPUS_AUDIO_FRAME_MS,
        ) * std::mem::size_of::<f32>()) as u32;
        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: frame_bytes,
        };
        let callback_ptr = (&*result._callback_context as *const PulseCallbackContext)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: context 已 READY；stream/callback userdata 在 connect 及后续回调期间有效。
        unsafe {
            (api.mainloop_lock)(mainloop);
            result.stream =
                (api.stream_new)(result.context, stream_name.as_ptr(), &spec, ptr::null());
            if !result.stream.is_null() {
                (api.stream_set_read_callback)(
                    result.stream,
                    Some(pulse_read_callback),
                    callback_ptr,
                );
                (api.stream_set_state_callback)(
                    result.stream,
                    Some(pulse_state_callback),
                    callback_ptr,
                );
                (api.stream_connect_record)(result.stream, dev_name.as_ptr(), &attr, 0);
            }
            (api.mainloop_unlock)(mainloop);
        }
        if result.stream.is_null() {
            return Err(AppError::Media("pa_stream_new 失败".to_owned()));
        }
        result.wait_for_stream(stop)?;
        result.wake.register(mainloop);
        Ok(result)
    }

    /// 轮询 context 状态而不是无限 wait，初始化阶段也可被 stop 打断。
    fn wait_for_context(&self, stop: &AtomicBool) -> Result<(), AppError> {
        let deadline = Instant::now() + PULSE_CONNECT_TIMEOUT;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(AppError::Media("Linux 音频初始化已取消".to_owned()));
            }
            // SAFETY: 主循环锁保护 context 状态读取，锁在每次短临界区后释放。
            let state = unsafe {
                (self.api.mainloop_lock)(self.mainloop);
                let state = (self.api.context_get_state)(self.context);
                (self.api.mainloop_unlock)(self.mainloop);
                state
            };
            match state {
                PA_CONTEXT_READY => return Ok(()),
                PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED => {
                    return Err(AppError::Media(format!(
                        "PulseAudio context 连接失败（state={state}）"
                    )));
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(AppError::Media("PulseAudio context 连接超时".to_owned()));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// 轮询 stream 状态，FAILED/TERMINATED 与超时都显式返回，不伪装成静音采集。
    fn wait_for_stream(&self, stop: &AtomicBool) -> Result<(), AppError> {
        let deadline = Instant::now() + PULSE_CONNECT_TIMEOUT;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(AppError::Media("Linux 音频流初始化已取消".to_owned()));
            }
            // SAFETY: 主循环锁保护 stream 状态读取。
            let state = unsafe {
                (self.api.mainloop_lock)(self.mainloop);
                let state = (self.api.stream_get_state)(self.stream);
                (self.api.mainloop_unlock)(self.mainloop);
                state
            };
            match state {
                PA_STREAM_READY => return Ok(()),
                PA_STREAM_FAILED | PA_STREAM_TERMINATED => {
                    return Err(AppError::Media(format!(
                        "PulseAudio record stream 连接失败（state={state}）"
                    )));
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(AppError::Media(
                    "PulseAudio record stream 连接超时".to_owned(),
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// 等待并 peek 一段数据；stop 由 `PulseWake::signal` 唤醒，数据仅在持锁时复制和 drop。
    pub(super) fn read_available(
        &self,
        pending: &mut Vec<u8>,
        frame_bytes: usize,
        stop: &AtomicBool,
        dropped_frames: &AtomicU64,
    ) -> Result<bool, AppError> {
        // SAFETY: 整个循环持有 mainloop 锁；wait 会按 PulseAudio 约定释放并重新获取锁。
        unsafe {
            (self.api.mainloop_lock)(self.mainloop);
        }
        loop {
            if stop.load(Ordering::Acquire) {
                // SAFETY: 与上述 lock 配对，退出前释放主循环锁。
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Ok(false);
            }
            // SAFETY: 当前持有主循环锁，stream 仍由本工作线程独占。
            let state = unsafe { (self.api.stream_get_state)(self.stream) };
            if state == PA_STREAM_FAILED || state == PA_STREAM_TERMINATED {
                // SAFETY: 错误退出前释放主循环锁。
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Err(AppError::Media(format!(
                    "PulseAudio record stream 已终止（state={state}）"
                )));
            }
            let mut data: *const c_void = ptr::null();
            let mut nbytes: usize = 0;
            // SAFETY: data/nbytes 为有效 out 指针，peek 不持有返回数据所有权。
            let rc = unsafe { (self.api.stream_peek)(self.stream, &mut data, &mut nbytes) };
            if rc < 0 {
                // SAFETY: 错误退出前释放主循环锁。
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Err(AppError::Media(format!("pa_stream_peek 失败（rc={rc}）")));
            }
            if nbytes > 0 {
                if !data.is_null() {
                    let overflow = pending
                        .len()
                        .saturating_add(nbytes)
                        .saturating_sub(MAX_PENDING_PULSE_BYTES);
                    if overflow > 0 && frame_bytes > 0 {
                        // 只丢完整帧，保留末尾不完整帧的字节对齐；计数与编码队列丢帧共用诊断口径。
                        let complete_frames = pending.len() / frame_bytes;
                        let drop_frames = overflow.div_ceil(frame_bytes).min(complete_frames);
                        if drop_frames > 0 {
                            pending.drain(..drop_frames * frame_bytes);
                            dropped_frames.fetch_add(drop_frames as u64, Ordering::Relaxed);
                        }
                    }
                    // SAFETY: PulseAudio 保证 data/nbytes 在本次 peek 到 drop 前有效。
                    let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), nbytes) };
                    pending.extend_from_slice(bytes);
                }
                // SAFETY: 无论 data 是否为空洞，都必须 drop 本次 peek 的字节。
                unsafe { (self.api.stream_drop)(self.stream) };
                // SAFETY: 返回前释放主循环锁。
                unsafe { (self.api.mainloop_unlock)(self.mainloop) };
                return Ok(true);
            }
            // SAFETY: 当前持锁；wait 原子释放锁并睡眠，read/state callback 或 Drop signal 可唤醒。
            unsafe { (self.api.mainloop_wait)(self.mainloop) };
        }
    }
}

impl Drop for PulseStream {
    fn drop(&mut self) {
        // 先禁止新的外部 signal，再销毁 C 对象；signal 持锁期间 clear 会等待其完成。
        self.wake.clear();
        // SAFETY: 本结构仅由创建/消费它的工作线程析构；先持锁断开和 unref，再按文档无锁 stop。
        unsafe {
            if self.mainloop_started {
                (self.api.mainloop_lock)(self.mainloop);
            }
            if !self.stream.is_null() {
                (self.api.stream_disconnect)(self.stream);
                (self.api.stream_unref)(self.stream);
                self.stream = ptr::null_mut();
            }
            if !self.context.is_null() {
                (self.api.context_disconnect)(self.context);
                (self.api.context_unref)(self.context);
                self.context = ptr::null_mut();
            }
            if self.mainloop_started {
                (self.api.mainloop_unlock)(self.mainloop);
                (self.api.mainloop_stop)(self.mainloop);
            }
            (self.api.mainloop_free)(self.mainloop);
            self.mainloop = ptr::null_mut();
        }
    }
}
