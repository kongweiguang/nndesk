//! Windows 原生 WASAPI Loopback 实时采集工作线程（B01 `Arc<Win32Event>` + P5 MMCSS 零分配回收池）。
//!
//! @author kongweiguang

mod decode;
mod event;

use std::{
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, bounded};
use nndesk_session_core::AppError;
use tracing::{debug, info, warn};
use windows::{
    Win32::{
        Foundation::{S_FALSE, S_OK},
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, IMMDeviceEnumerator,
            MMDeviceEnumerator,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
    core::PCWSTR,
};

pub(crate) use self::decode::CapturedPcmChunk;
use self::decode::{
    MAX_QUEUED_PCM_CHUNKS, PCM_RECYCLE_POOL_CAPACITY, WasapiChunkQueue,
    decode_wasapi_buffer_to_f32, drain_pending_chunks, now_unix_micros,
    query_audio_clock_frequency, query_audio_clock_position,
};
use self::event::{OwnedHandle, Win32Event};
use crate::audio::{
    OPUS_AUDIO_FRAME_MS, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    resampler::StatefulResampler,
    rt_priority::elevate_audio_rt_thread,
    samples_per_frame,
    win_wasapi_activate::{
        SilentRenderKeepAlive, init_endpoint_loopback, init_process_exclude_loopback,
        resolve_wasapi_render_endpoint,
    },
};

/// 采集工作线程有界停机等待上限。
const WORKER_STOP_TIMEOUT: Duration = Duration::from_millis(500);

/// 当前生效的 WASAPI Loopback 工作模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasapiLoopbackMode {
    /// Win10 20348+ 进程树排除环回。
    ProcessExcludeSelf,
    /// 常规渲染端点环回。
    EndpointLoopback,
}

/// 专用线程 MTA COM 守卫。
struct MtaGuard(bool);

impl Drop for MtaGuard {
    /// 线程退出时配对释放 MTA 初始化计数。
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Windows 原生 WASAPI Loopback 会话句柄。
pub(crate) struct WasapiLoopbackStream {
    rx: Receiver<CapturedPcmChunk>,
    recycle_tx: Sender<Vec<f32>>,
    stop: Arc<AtomicBool>,
    stop_event: Arc<Win32Event>,
    worker: Option<JoinHandle<()>>,
    mode: WasapiLoopbackMode,
    dropped_chunks: Arc<AtomicU64>,
}

impl WasapiLoopbackStream {
    /// 启动指向默认渲染端点或指定 WASAPI Endpoint ID 的环回采集线程。
    pub fn start(
        endpoint_id: Option<&str>,
        invalidated: Arc<AtomicBool>,
    ) -> Result<Self, AppError> {
        let stop_event = Arc::new(Win32Event::create_manual_reset()?);
        let worker_stop_event = Arc::clone(&stop_event);
        let (tx, rx) = bounded::<CapturedPcmChunk>(MAX_QUEUED_PCM_CHUNKS);
        let rx_for_drop = rx.clone();
        let (recycle_tx, recycle_rx) = bounded::<Vec<f32>>(PCM_RECYCLE_POOL_CAPACITY);
        let frame_samples = samples_per_frame(
            STREAM_AUDIO_SAMPLE_RATE,
            STREAM_AUDIO_CHANNELS,
            OPUS_AUDIO_FRAME_MS,
        );
        for _ in 0..PCM_RECYCLE_POOL_CAPACITY {
            let _ = recycle_tx.try_send(Vec::with_capacity(frame_samples));
        }

        let (init_tx, init_rx) = bounded::<Result<WasapiLoopbackMode, AppError>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let dropped_chunks = Arc::new(AtomicU64::new(0));
        let worker_queue = WasapiChunkQueue {
            tx,
            rx_for_drop,
            recycle_tx: recycle_tx.clone(),
            recycle_rx,
            dropped_chunks: Arc::clone(&dropped_chunks),
        };
        let target_id = endpoint_id.map(str::to_owned);

        let worker = thread::Builder::new()
            .name("nndesk-wasapi-loopback".to_owned())
            .spawn(move || {
                run_wasapi_loopback_worker(
                    target_id,
                    worker_stop_event,
                    stop_clone,
                    invalidated,
                    worker_queue,
                    init_tx,
                );
            })
            .map_err(|err| AppError::Media(format!("启动 WASAPI Loopback 线程失败：{err}")))?;

        match init_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(mode)) => Ok(Self {
                rx,
                recycle_tx,
                stop,
                stop_event,
                worker: Some(worker),
                mode,
                dropped_chunks,
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                stop_event.set();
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

    /// 归还消费完毕的 10ms PCM 缓冲至复用池。
    pub fn recycle_chunk(&self, mut samples: Vec<f32>) {
        samples.clear();
        let _ = self.recycle_tx.try_send(samples);
    }

    /// 返回采集队列满载时丢弃的旧 PCM 块累计数。
    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks.load(Ordering::Relaxed)
    }
}

impl Drop for WasapiLoopbackStream {
    /// 置位停止信号并通过 `Arc<Win32Event>` 安全唤醒线程退出。
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.stop_event.set();
        if let Some(worker) = self.worker.take() {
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

/// 独立 MTA 线程执行 MMCSS `"Pro Audio"` 提权、WASAPI 初始化与 10ms 零分配采集循环。
fn run_wasapi_loopback_worker(
    target_endpoint_id: Option<String>,
    stop_event: Arc<Win32Event>,
    stop: Arc<AtomicBool>,
    invalidated: Arc<AtomicBool>,
    queue: WasapiChunkQueue,
    init_tx: Sender<Result<WasapiLoopbackMode, AppError>>,
) {
    let _rt_guard = elevate_audio_rt_thread();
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
    let keep_alive = SilentRenderKeepAlive::start(&render_endpoint)
        .map_err(|err| debug!("未能建立 WASAPI 静默保活渲染流，依赖超时补零兜底：{err}"))
        .ok();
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
        init_process_exclude_loopback(capture_event.0)
            .map(|cap| (WasapiLoopbackMode::ProcessExcludeSelf, cap))
            .or_else(|_| {
                init_endpoint_loopback(&render_endpoint, capture_event.0)
                    .map(|cap| (WasapiLoopbackMode::EndpointLoopback, cap))
            })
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
    info!(?mode, rt_level = ?_rt_guard.level(), "Windows 原生 WASAPI Loopback 采集流已就绪");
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
    let (mut raw_f32, mut resampled) = (
        Vec::with_capacity(frame_samples * 2),
        Vec::with_capacity(frame_samples * 2),
    );
    let mut pending = Vec::with_capacity(frame_samples * 4);
    let mut pending_head = 0usize;
    let frame_interval = Duration::from_millis(u64::from(OPUS_AUDIO_FRAME_MS));
    let frames_per_chunk = frame_samples / usize::from(STREAM_AUDIO_CHANNELS);
    let frame_interval_src_frames =
        ((cap.src_rate as usize) * usize::from(OPUS_AUDIO_FRAME_MS) / 1000).max(1);
    let mut last_audio_activity = Instant::now();
    let clock_frequency = query_audio_clock_frequency(cap.audio_clock.as_ref()).unwrap_or(0);
    let mut last_clock_position = query_audio_clock_position(cap.audio_clock.as_ref());
    let stream_epoch_us = now_unix_micros();
    let mut emitted_frames_48k: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        let _ = unsafe { WaitForSingleObject(capture_event.0, u32::from(OPUS_AUDIO_FRAME_MS)) };
        if stop.load(Ordering::Acquire) || stop_event.is_signaled() {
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
                    stop.store(true, Ordering::Release);
                    break;
                }
            };
            if packet_frames == 0 {
                break;
            }
            let (mut data_ptr, mut num_frames, mut flags) = (ptr::null_mut::<u8>(), 0u32, 0u32);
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
                let total_src = (num_frames as usize) * cap.src_channels;
                raw_f32.clear();
                if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    raw_f32.resize(total_src, 0.0);
                } else {
                    decode_wasapi_buffer_to_f32(data_ptr, total_src, cap.encoding, &mut raw_f32);
                }
                let _ = unsafe { cap.capture_client.ReleaseBuffer(num_frames) };
                resampler.process(&raw_f32, &mut resampled);
                pending.extend_from_slice(&resampled);
                if !drain_pending_chunks(
                    &mut pending,
                    &mut pending_head,
                    frame_samples,
                    &queue,
                    stream_epoch_us,
                    &mut emitted_frames_48k,
                ) {
                    stop.store(true, Ordering::Release);
                    break;
                }
            } else {
                let _ = unsafe { cap.capture_client.ReleaseBuffer(0) };
            }
        }
        if captured_any {
            last_audio_activity = Instant::now();
            if let Some(pos) = query_audio_clock_position(cap.audio_clock.as_ref()) {
                last_clock_position = Some(pos);
            }
            continue;
        }
        let now = Instant::now();
        let clock_pos = query_audio_clock_position(cap.audio_clock.as_ref());
        let confirmed_gap = match (clock_pos, last_clock_position) {
            (Some(pos), Some(prev)) if clock_frequency > 0 => {
                let adv = (u128::from(pos.wrapping_sub(prev)).saturating_mul(cap.src_rate as u128)
                    / u128::from(clock_frequency))
                .min(usize::MAX as u128) as usize;
                (adv >= frame_interval_src_frames).then(|| {
                    last_clock_position = Some(pos);
                    adv.min(frame_interval_src_frames * 4)
                })
            }
            (Some(pos), None) => {
                last_clock_position = Some(pos);
                None
            }
            _ => None,
        };
        if let Some(adv_src) = confirmed_gap {
            let missing_48k = (adv_src * STREAM_AUDIO_SAMPLE_RATE as usize
                / (cap.src_rate as usize).max(1))
            .max(1)
            .min(frames_per_chunk * 4);
            pending.resize(
                pending.len() + missing_48k * usize::from(STREAM_AUDIO_CHANNELS),
                0.0,
            );
            last_audio_activity = now;
        } else if clock_frequency == 0
            && now.saturating_duration_since(last_audio_activity) >= frame_interval * 3
        {
            let missed = (now
                .saturating_duration_since(last_audio_activity)
                .as_micros()
                / frame_interval.as_micros().max(1))
            .clamp(1, 4) as usize;
            pending.resize(pending.len() + frame_samples * missed, 0.0);
            last_audio_activity = now;
        } else {
            continue;
        }
        if !drain_pending_chunks(
            &mut pending,
            &mut pending_head,
            frame_samples,
            &queue,
            stream_epoch_us,
            &mut emitted_frames_48k,
        ) {
            break;
        }
    }
    unsafe {
        let _ = cap.audio_client.Stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// B01 确定性回归：工作线程先退出并释放 `Arc<Win32Event>` 后，主线程仍可安全 `set()`，且 `CloseHandle` 恰好执行 1 次。
    #[test]
    fn win32_event_refcount_prevents_use_after_close_on_worker_exit_race() {
        let Ok(mut ev) = Win32Event::create_manual_reset() else {
            panic!("create event failed");
        };
        let close_count = Arc::new(AtomicUsize::new(0));
        ev.set_close_counter(Arc::clone(&close_count));
        let main_ref = Arc::new(ev);
        let worker_ref = Arc::clone(&main_ref);
        let _ = thread::spawn(move || drop(worker_ref)).join();
        assert_eq!(close_count.load(Ordering::Acquire), 0);
        main_ref.set();
        assert!(main_ref.is_signaled());
        drop(main_ref);
        assert_eq!(close_count.load(Ordering::Acquire), 1);
    }

    /// 验证 `drain_pending_chunks` 复用预分配回收池且消费后 O(1) 归零游标。
    #[test]
    fn drain_pending_chunks_reuses_recycled_buffers() {
        let frame_samples = 960;
        let (tx, rx) = bounded(MAX_QUEUED_PCM_CHUNKS);
        let (recycle_tx, recycle_rx) = bounded(PCM_RECYCLE_POOL_CAPACITY);
        let buf = Vec::with_capacity(frame_samples);
        let original_ptr = buf.as_ptr();
        let _ = recycle_tx.try_send(buf);
        let queue = WasapiChunkQueue {
            tx,
            rx_for_drop: rx.clone(),
            recycle_tx: recycle_tx.clone(),
            recycle_rx,
            dropped_chunks: Arc::new(AtomicU64::new(0)),
        };
        let mut pending = vec![0.25_f32; frame_samples];
        let (mut head, mut emitted) = (0, 0);
        assert!(drain_pending_chunks(
            &mut pending,
            &mut head,
            frame_samples,
            &queue,
            1_000,
            &mut emitted
        ));
        assert_eq!(head, 0);
        assert!(pending.is_empty());
        let Ok(chunk) = rx.try_recv() else {
            panic!("expected recycled chunk");
        };
        assert_eq!(chunk.samples.as_ptr(), original_ptr);
        let _ = recycle_tx.try_send(chunk.samples);
    }
}
