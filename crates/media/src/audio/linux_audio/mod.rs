//! Linux PulseAudio / PipeWire `.monitor` 系统环回音频探测与低延迟采集器。
//!
//! 通过运行时 `dlopen("libpulse.so.0")` 使用可信号唤醒的 threaded mainloop 采集
//! 48kHz 双声道 10ms 帧，避免 `pa_simple_read` 在源 SUSPENDED 时无法取消、
//! 进而导致停机 detach 泄漏线程；同时保留零构建期 `libpulse-dev` 依赖。
//!
//! @author kongweiguang

mod pulse_api;
mod pulse_stream;

use std::{
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cpal::traits::{DeviceTrait, HostTrait};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_session_core::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::{debug, info, warn};

use self::{
    pulse_api::load_pulse_api,
    pulse_stream::{PulseStream, PulseWake},
};
use crate::audio::{
    OPUS_AUDIO_FRAME_MS, OpusAudioEncoder, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    devices::normalize_device_selector, samples_per_frame,
};

/// 有界音频帧队列上限（6 帧 × 10ms = 60ms），消费者滞后时丢弃旧帧防止音频延迟累积。
const MAX_QUEUED_LINUX_AUDIO_FRAMES: usize = 6;
/// 构造函数等待工作线程完成初始化的总上限，留出 context 与 stream 两阶段余量。
const PULSE_INIT_WAIT_TIMEOUT: Duration = Duration::from_secs(11);

/// 有界音频帧队列投递：满时丢弃最旧帧保留最新帧并显式计数；仅通道断开时返回 `false`。
fn push_frame_drop_oldest(
    tx: &Sender<AudioFrame>,
    rx_for_drop: &Receiver<AudioFrame>,
    frame: AudioFrame,
    dropped_frames: &AtomicU64,
) -> bool {
    let mut pending = frame;
    for _ in 0..(MAX_QUEUED_LINUX_AUDIO_FRAMES + 2) {
        match tx.try_send(pending) {
            Ok(()) => return true,
            Err(TrySendError::Full(returned)) => {
                pending = returned;
                if rx_for_drop.try_recv().is_ok() {
                    dropped_frames.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
    // 极端并发下仍无法腾出空间：当前帧计入丢弃，但采集线程继续服务后续音频。
    dropped_frames.fetch_add(1, Ordering::Relaxed);
    true
}

/// 探测本机是否存在可用的 PulseAudio / PipeWire `.monitor` 系统环回音频源名称。
pub fn detect_linux_monitor_source() -> Option<String> {
    if load_pulse_api().is_ok() {
        let sources = list_pactl_monitor_sources();
        if !sources.is_empty() {
            if let Some(default_sink) = query_pactl_default_sink() {
                let expected = format!("{default_sink}.monitor");
                if sources.iter().any(|src| src == &expected) {
                    return Some(expected);
                }
            }
            return sources.into_iter().next();
        }
    }

    // 兜底检查 cpal 是否直接暴露了带 monitor 标识的输入设备。
    let host = cpal::default_host();
    if let Ok(devices) = host.input_devices() {
        for dev in devices {
            if let Ok(desc) = dev.description() {
                let name = desc.name().to_owned();
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".monitor") || lower.contains("monitor of") {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// 判断本机 Linux 是否具备真实的 `.monitor` 系统音频环回采集能力。
pub fn has_linux_monitor_audio_source() -> bool {
    detect_linux_monitor_source().is_some()
}

/// 基于 PulseAudio / PipeWire `.monitor` 源的 Linux 系统环回音频采集器。
pub struct LinuxMonitorAudioCapturer {
    rx: Receiver<AudioFrame>,
    stop: Arc<AtomicBool>,
    wake: Arc<PulseWake>,
    worker: Option<JoinHandle<()>>,
    source_name: String,
    sample_rate: u32,
    channels: u8,
    dropped_frames: Arc<AtomicU64>,
}

impl LinuxMonitorAudioCapturer {
    /// 打开探测到的默认 `.monitor` 环回源并启动后台 10ms 真 Opus 采集线程；无 monitor 源时诚实返回错误。
    pub fn new_system_loopback() -> Result<Self, AppError> {
        Self::new_with_source(None)
    }

    /// 按可选 `.monitor` 源名称打开 Linux 环回采集器（`None` 或 `"default"` 自动探测默认输出对应 `.monitor` 源）。
    pub fn new_with_source(source_selector: Option<&str>) -> Result<Self, AppError> {
        let source_name = match normalize_device_selector(source_selector) {
            Some(explicit) => explicit,
            None => detect_linux_monitor_source().ok_or_else(|| {
                AppError::Media(
                    "当前 Linux 主机未检测到可用的 PulseAudio/PipeWire `.monitor` 系统环回音频源，已停用系统音频采集"
                        .to_owned(),
                )
            })?,
        };
        let api = load_pulse_api()?;
        let mut encoder = OpusAudioEncoder::new_system_stereo()?;
        let (tx, rx) = bounded::<AudioFrame>(MAX_QUEUED_LINUX_AUDIO_FRAMES);
        let rx_for_drop = rx.clone();
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let dropped_clone = Arc::clone(&dropped_frames);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let wake = Arc::new(PulseWake::new(api));
        let wake_clone = Arc::clone(&wake);
        let (init_tx, init_rx) = bounded::<Result<(), AppError>>(1);
        let frame_samples = samples_per_frame(
            STREAM_AUDIO_SAMPLE_RATE,
            STREAM_AUDIO_CHANNELS,
            OPUS_AUDIO_FRAME_MS,
        );
        let source_for_log = source_name.clone();
        let source_for_worker = source_name.clone();

        // 流在 worker 内创建和销毁，避免原始 C 句柄跨线程发送及构造失败后的所有权歧义。
        let worker = thread::Builder::new()
            .name("nndesk-linux-audio".to_owned())
            .spawn(move || {
                let stream = match PulseStream::open(
                    api,
                    &source_for_worker,
                    Arc::clone(&wake_clone),
                    &stop_clone,
                ) {
                    Ok(stream) => stream,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                if init_tx.send(Ok(())).is_err() {
                    stop_clone.store(true, Ordering::Release);
                    return;
                }

                let mut f32_buf = vec![0.0f32; frame_samples];
                let mut opus_bytes = Vec::with_capacity(256);
                let read_bytes = frame_samples * std::mem::size_of::<f32>();
                let mut pending = Vec::with_capacity(read_bytes * 4);
                let mut seq: u32 = 1;
                let frames_per_chunk = frame_samples / usize::from(STREAM_AUDIO_CHANNELS);
                let stream_epoch_us = now_unix_micros();
                let mut emitted_frames: u64 = 0;

                while !stop_clone.load(Ordering::Acquire) {
                    match stream.read_available(
                        &mut pending,
                        read_bytes,
                        &stop_clone,
                        &dropped_clone,
                    ) {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(err) => {
                            warn!(source = source_for_log, %err, "Linux .monitor 音频流读取失败，停止采集线程");
                            break;
                        }
                    }
                    while pending.len() >= read_bytes && !stop_clone.load(Ordering::Acquire) {
                        //按 little-endian f32 帧边界转换，pending 始终只按完整 read_bytes 消费。
                        for (dst, src) in f32_buf
                            .iter_mut()
                            .zip(pending[..read_bytes].as_chunks::<4>().0)
                        {
                            *dst = f32::from_le_bytes(*src);
                        }
                        pending.drain(..read_bytes);
                        if encoder
                            .encode_10ms_frame(&f32_buf, &mut opus_bytes)
                            .is_err()
                        {
                            continue;
                        }
                        let delta_us = emitted_frames.saturating_mul(1_000_000)
                            / u64::from(STREAM_AUDIO_SAMPLE_RATE);
                        let timestamp_us = stream_epoch_us.saturating_add(delta_us);
                        emitted_frames = emitted_frames.saturating_add(frames_per_chunk as u64);
                        let frame = AudioFrame {
                            seq,
                            timestamp_us,
                            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                            channels: STREAM_AUDIO_CHANNELS,
                            frame_ms: OPUS_AUDIO_FRAME_MS,
                            payload: opus_bytes.clone(),
                        };
                        seq = seq.wrapping_add(1);
                        if !push_frame_drop_oldest(&tx, &rx_for_drop, frame, &dropped_clone) {
                            stop_clone.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
                // PulseStream::Drop 先 clear wake、再断开流并 stop/free mainloop。
                drop(stream);
                debug!(source = source_for_log, "Linux .monitor 音频采集线程已退出");
            })
            .map_err(|err| AppError::Media(format!("创建 Linux 音频采集线程失败：{err}")))?;

        // 初始化失败/超时必须唤醒并 join，不能把仍在连接的 worker 留在后台。
        let init_result = init_rx.recv_timeout(PULSE_INIT_WAIT_TIMEOUT);
        if !matches!(&init_result, Ok(Ok(()))) {
            stop.store(true, Ordering::Release);
            wake.signal();
            let _ = worker.join();
            return Err(match init_result {
                Ok(Err(err)) => err,
                Ok(Ok(())) => unreachable!(),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    AppError::Media("Linux PulseAudio 音频初始化超时".to_owned())
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    AppError::Media("Linux PulseAudio 音频初始化线程意外退出".to_owned())
                }
            });
        }

        info!(
            source = source_name,
            sample_rate = STREAM_AUDIO_SAMPLE_RATE,
            channels = STREAM_AUDIO_CHANNELS,
            "Linux PulseAudio/PipeWire .monitor 系统音频环回采集器已启动"
        );

        Ok(Self {
            rx,
            stop,
            wake,
            worker: Some(worker),
            source_name,
            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
            dropped_frames,
        })
    }

    /// 返回当前绑定的 `.monitor` 环回音频源名称。
    pub fn source_name(&self) -> &str {
        &self.source_name
    }

    /// 返回采集队列或原始暂存区满载时为保留最新音频而丢弃的旧帧累计数。
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }
}

impl AudioCapturer for LinuxMonitorAudioCapturer {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
        match self
            .rx
            .recv_timeout(Duration::from_millis(u64::from(timeout_ms)))
        {
            Ok(frame) => Ok(Some(frame)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(AppError::Media(
                format!("Linux .monitor 音频源 {} 已断开", self.source_name),
            )),
        }
    }
}

impl Drop for LinuxMonitorAudioCapturer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // mainloop wait 会释放锁，signal 可唤醒 SUSPENDED/无数据时的 worker；随后 join 回收线程。
        self.wake.signal();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// 通过 `pactl list short sources` 枚举全部 PulseAudio / PipeWire `.monitor` 音频源。
fn list_pactl_monitor_sources() -> Vec<String> {
    let Ok(output) = Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let _index = cols.next()?;
            let name = cols.next()?.trim();
            if name.ends_with(".monitor") {
                Some(name.to_owned())
            } else {
                None
            }
        })
        .collect()
}

/// 通过 `pactl get-default-sink` 查询当前默认输出设备名，用于优先锁定对应 `.monitor` 源。
fn query_pactl_default_sink() -> Option<String> {
    let output = Command::new("pactl")
        .arg("get-default-sink")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sink = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if sink.is_empty() { None } else { Some(sink) }
}

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
