//! Windows 原生 WASAPI Loopback 实时采集工作线程：
//! 协调 `win_wasapi_activate` 完成进程排除环回或端点环回初始化，运行 10ms 事件驱动循环，
//! 执行 `AUDCLNT_BUFFERFLAGS_SILENT` 脏样本强制清零、静默保活泵送与 10ms 超时主动补零帧。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::AppError;
use tracing::{debug, info, warn};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, S_FALSE, S_OK, WAIT_OBJECT_0},
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, IMMDeviceEnumerator,
            MMDeviceEnumerator,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            Threading::{CreateEventW, SetEvent, WaitForSingleObject},
        },
    },
    core::PCWSTR,
};

use crate::audio::{
    OPUS_AUDIO_FRAME_MS, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    resampler::StatefulResampler,
    samples_per_frame,
    win_wasapi_activate::{
        SilentRenderKeepAlive, WasapiSampleEncoding, init_endpoint_loopback,
        init_process_exclude_loopback, resolve_wasapi_render_endpoint,
    },
};

/// 采集工作线程有界停机等待上限。
const WORKER_STOP_TIMEOUT: Duration = Duration::from_millis(500);
/// 采集侧已分帧 PCM 块队列上限（6 × 10ms = 60ms）。
const MAX_QUEUED_PCM_CHUNKS: usize = 6;

/// 采集线程向编码器交付的 10ms 48kHz 双声道浮点块。
pub(crate) struct CapturedPcmChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
}

/// 当前生效的 WASAPI Loopback 工作模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasapiLoopbackMode {
    /// Win10 20348+ 进程树排除环回（排除当前 NNDesk 进程树音频，消除虚拟麦自激回声）。
    ProcessExcludeSelf,
    /// 常规渲染端点环回（用于指定具体输出设备或低版本系统平滑回退）。
    EndpointLoopback,
}

/// Win32 `HANDLE` 自动关闭守卫。
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 专用线程 MTA COM 守卫。
struct MtaGuard(bool);

impl Drop for MtaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Windows 原生 WASAPI Loopback 会话句柄。
pub(crate) struct WasapiLoopbackStream {
    rx: Receiver<CapturedPcmChunk>,
    stop: Arc<AtomicBool>,
    stop_event_raw: isize,
    worker: Option<JoinHandle<()>>,
    mode: WasapiLoopbackMode,
}

impl WasapiLoopbackStream {
    /// 启动指向默认渲染端点（`endpoint_id = None`）或指定 WASAPI Endpoint ID 的环回采集线程。
    pub fn start(
        endpoint_id: Option<&str>,
        invalidated: Arc<AtomicBool>,
    ) -> Result<Self, AppError> {
        let stop_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|err| AppError::Media(format!("创建 WASAPI 停止事件失败：{err}")))?;
        let stop_event_raw = stop_event.0 as isize;
        let (tx, rx) = bounded::<CapturedPcmChunk>(MAX_QUEUED_PCM_CHUNKS);
        let (init_tx, init_rx) = bounded::<Result<WasapiLoopbackMode, AppError>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let target_id = endpoint_id.map(str::to_owned);

        let worker = thread::Builder::new()
            .name("nndesk-wasapi-loopback".to_owned())
            .spawn(move || {
                // SAFETY: `stop_event_raw` 为上方新创建的手动重置事件句柄，移交工作线程独占生命周期并在退出时关闭。
                let owned_stop = OwnedHandle(HANDLE(stop_event_raw as *mut c_void));
                run_wasapi_loopback_worker(
                    target_id,
                    owned_stop,
                    stop_clone,
                    invalidated,
                    tx,
                    init_tx,
                );
            })
            .map_err(|err| AppError::Media(format!("启动 WASAPI Loopback 线程失败：{err}")))?;

        match init_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(mode)) => Ok(Self {
                rx,
                stop,
                stop_event_raw,
                worker: Some(worker),
                mode,
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                unsafe {
                    let _ = SetEvent(HANDLE(stop_event_raw as *mut c_void));
                }
                let _ = worker.join();
                Err(AppError::Timeout(
                    "初始化 Windows WASAPI Loopback 超时".to_owned(),
                ))
            }
        }
    }

    /// 返回当前生效的环回模式。
    pub const fn mode(&self) -> WasapiLoopbackMode {
        self.mode
    }

    /// 返回 10ms PCM 块接收通道。
    pub fn receiver(&self) -> &Receiver<CapturedPcmChunk> {
        &self.rx
    }
}

impl Drop for WasapiLoopbackStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if !worker.is_finished() {
                unsafe {
                    let _ = SetEvent(HANDLE(self.stop_event_raw as *mut c_void));
                }
            }
            let deadline = Instant::now() + WORKER_STOP_TIMEOUT;
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                warn!("WASAPI Loopback 采集线程未在有界时间内退出，已分离回收");
            }
        }
    }
}

/// 独立 MTA 线程执行 WASAPI Loopback 初始化、静默保活与 10ms 连续采集循环。
fn run_wasapi_loopback_worker(
    target_endpoint_id: Option<String>,
    stop_event: OwnedHandle,
    stop: Arc<AtomicBool>,
    invalidated: Arc<AtomicBool>,
    tx: Sender<CapturedPcmChunk>,
    init_tx: Sender<Result<WasapiLoopbackMode, AppError>>,
) {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let _mta = MtaGuard(hr == S_OK || hr == S_FALSE);
    if hr != S_OK && hr != S_FALSE {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "WASAPI Loopback 线程 CoInitializeEx(MTA) 失败：{hr:?}"
        ))));
        return;
    }

    let enumerator: IMMDeviceEnumerator =
        match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(e) => e,
            Err(err) => {
                let _ = init_tx.send(Err(AppError::Media(format!(
                    "创建 IMMDeviceEnumerator 失败：{err}"
                ))));
                return;
            }
        };

    let render_endpoint =
        match resolve_wasapi_render_endpoint(&enumerator, target_endpoint_id.as_deref()) {
            Ok(dev) => dev,
            Err(err) => {
                let _ = init_tx.send(Err(err));
                return;
            }
        };

    let keep_alive = match SilentRenderKeepAlive::start(&render_endpoint) {
        Ok(ka) => Some(ka),
        Err(err) => {
            debug!("未能建立 WASAPI 静默保活渲染流，依赖 10ms 超时补零兜底：{err}");
            None
        }
    };

    let capture_event = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
        Ok(ev) => OwnedHandle(ev),
        Err(err) => {
            let _ = init_tx.send(Err(AppError::Media(format!(
                "创建 WASAPI 采集事件失败：{err}"
            ))));
            return;
        }
    };

    let initialized = if target_endpoint_id.is_none() {
        match init_process_exclude_loopback(capture_event.0) {
            Ok(cap) => Ok((WasapiLoopbackMode::ProcessExcludeSelf, cap)),
            Err(proc_err) => {
                debug!("Process Loopback 不可用，平滑回退常规端点 Loopback：{proc_err}");
                init_endpoint_loopback(&render_endpoint, capture_event.0)
                    .map(|cap| (WasapiLoopbackMode::EndpointLoopback, cap))
            }
        }
    } else {
        init_endpoint_loopback(&render_endpoint, capture_event.0)
            .map(|cap| (WasapiLoopbackMode::EndpointLoopback, cap))
    };

    let (mode, cap) = match initialized {
        Ok(v) => v,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    if let Err(err) = unsafe { cap.audio_client.Start() } {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "启动 WASAPI Loopback 流失败：{err}"
        ))));
        return;
    }

    info!(
        ?mode,
        src_rate = cap.src_rate,
        src_channels = cap.src_channels,
        encoding = ?cap.encoding,
        "Windows 原生 WASAPI Loopback 采集流已就绪"
    );
    let _ = init_tx.send(Ok(mode));

    let frame_samples = samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        OPUS_AUDIO_FRAME_MS,
    );
    let mut resampler = StatefulResampler::new(
        cap.src_rate,
        cap.src_channels,
        STREAM_AUDIO_SAMPLE_RATE,
        usize::from(STREAM_AUDIO_CHANNELS),
    );
    let mut raw_f32 = Vec::with_capacity(frame_samples * 2);
    let mut resampled = Vec::with_capacity(frame_samples * 2);
    let mut pending = Vec::with_capacity(frame_samples * 4);
    let frame_interval = Duration::from_millis(u64::from(OPUS_AUDIO_FRAME_MS));
    let mut last_audio_activity = Instant::now();

    while !stop.load(Ordering::Acquire) {
        let wait_rc =
            unsafe { WaitForSingleObject(capture_event.0, u32::from(OPUS_AUDIO_FRAME_MS)) };
        if stop.load(Ordering::Acquire)
            || unsafe { WaitForSingleObject(stop_event.0, 0) } == WAIT_OBJECT_0
        {
            break;
        }

        if let Some(ka) = &keep_alive
            && let Err(err) = ka.pump_silence()
            && err.code() == AUDCLNT_E_DEVICE_INVALIDATED
        {
            invalidated.store(true, Ordering::Release);
            break;
        }

        let mut captured_any = false;
        loop {
            let packet_frames = match unsafe { cap.capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(err) => {
                    if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        invalidated.store(true, Ordering::Release);
                    }
                    warn!("WASAPI GetNextPacketSize 异常，触发热重绑：{err}");
                    stop.store(true, Ordering::Release);
                    break;
                }
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;
            if let Err(err) = unsafe {
                cap.capture_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
            } {
                if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    invalidated.store(true, Ordering::Release);
                }
                stop.store(true, Ordering::Release);
                break;
            }

            if num_frames > 0 {
                captured_any = true;
                let total_src_samples = (num_frames as usize) * cap.src_channels;
                raw_f32.clear();
                let is_silent =
                    (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
                if is_silent {
                    // 命中 AUDCLNT_BUFFERFLAGS_SILENT 时驱动缓冲可能残留陈旧音频，强制写精确 0.0。
                    raw_f32.resize(total_src_samples, 0.0);
                } else {
                    decode_wasapi_buffer_to_f32(
                        data_ptr,
                        total_src_samples,
                        cap.encoding,
                        &mut raw_f32,
                    );
                }
                let _ = unsafe { cap.capture_client.ReleaseBuffer(num_frames) };

                resampler.process(&raw_f32, &mut resampled);
                pending.extend_from_slice(&resampled);
                if !drain_pending_chunks(&mut pending, frame_samples, &tx) {
                    stop.store(true, Ordering::Release);
                    break;
                }
            } else {
                let _ = unsafe { cap.capture_client.ReleaseBuffer(0) };
            }
        }

        if captured_any {
            last_audio_activity = Instant::now();
        } else if wait_rc != WAIT_OBJECT_0 || last_audio_activity.elapsed() >= frame_interval {
            // 远端无程序发声时按 10ms 单调时钟主动补齐静音帧，根治静音断流。
            let now = Instant::now();
            let mut catchup = 0usize;
            while now.saturating_duration_since(last_audio_activity) >= frame_interval
                && catchup < 4
            {
                last_audio_activity += frame_interval;
                catchup += 1;
                pending.resize(pending.len() + frame_samples, 0.0);
            }
            if now.saturating_duration_since(last_audio_activity) >= frame_interval {
                last_audio_activity = now;
            }
            if !drain_pending_chunks(&mut pending, frame_samples, &tx) {
                break;
            }
        }
    }

    unsafe {
        let _ = cap.audio_client.Stop();
    }
}

/// 将 WASAPI 原始字节缓冲安全解码为 `f32` 样本并清零异常非有限浮点数。
fn decode_wasapi_buffer_to_f32(
    data_ptr: *const u8,
    total_samples: usize,
    encoding: WasapiSampleEncoding,
    out: &mut Vec<f32>,
) {
    out.reserve(total_samples);
    match encoding {
        WasapiSampleEncoding::Float32 => {
            let f_ptr = data_ptr.cast::<f32>();
            for i in 0..total_samples {
                let v = unsafe { ptr::read_unaligned(f_ptr.add(i)) };
                out.push(if v.is_finite() {
                    v.clamp(-1.0, 1.0)
                } else {
                    0.0
                });
            }
        }
        WasapiSampleEncoding::Pcm16 => {
            let i_ptr = data_ptr.cast::<i16>();
            for i in 0..total_samples {
                let s = unsafe { ptr::read_unaligned(i_ptr.add(i)) };
                out.push(f32::from(s) / f32::from(i16::MAX));
            }
        }
        WasapiSampleEncoding::Pcm24Packed => {
            // 24-bit 小端紧凑有符号整数：符号扩展至 32-bit 后按 `2^23 - 1` 归一化。
            for i in 0..total_samples {
                let off = i * 3;
                let b0 = unsafe { *data_ptr.add(off) };
                let b1 = unsafe { *data_ptr.add(off + 1) };
                let b2 = unsafe { *data_ptr.add(off + 2) };
                let raw = ((i32::from(b2 as i8)) << 16) | (i32::from(b1) << 8) | i32::from(b0);
                out.push(((raw as f64) / 8_388_607.0).clamp(-1.0, 1.0) as f32);
            }
        }
        WasapiSampleEncoding::Pcm32 => {
            let i_ptr = data_ptr.cast::<i32>();
            for i in 0..total_samples {
                let s = unsafe { ptr::read_unaligned(i_ptr.add(i)) };
                out.push(((s as f64) / f64::from(i32::MAX)).clamp(-1.0, 1.0) as f32);
            }
        }
    }
}

/// 从暂存缓冲按 `10ms` 定长切片发送到有界通道；消费端断开时返回 `false`。
fn drain_pending_chunks(
    pending: &mut Vec<f32>,
    frame_samples: usize,
    tx: &Sender<CapturedPcmChunk>,
) -> bool {
    while pending.len() >= frame_samples {
        let samples: Vec<f32> = pending.drain(..frame_samples).collect();
        let chunk = CapturedPcmChunk {
            samples,
            timestamp_us: now_unix_micros(),
        };
        match tx.try_send(chunk) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
    true
}

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
