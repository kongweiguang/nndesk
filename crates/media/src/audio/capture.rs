//! 基于 `cpal 0.18.2` 与 Windows WASAPI 设备变更监听的系统音频采集器：
//! 在 Windows 上通过默认渲染设备的输入流自动启用 WASAPI Loopback 采集，
//! 支持耳机/蓝牙插拔与默认设备切换时的自动无缝热重建，以及有界队列防延迟积压。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cpal::{
    Device, SampleFormat, Stream, StreamConfig, SupportedStreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::{debug, warn};

pub use crate::audio::mic::CpalMicrophoneCapturer;
use crate::audio::{
    AudioHotRebindTracker, DEFAULT_AUDIO_FRAME_MS, DEFAULT_AUDIO_REBIND_BACKOFF,
    STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, encode_f32_to_pcm16_le,
    is_stream_device_invalidated, resample_and_remix_f32, samples_per_frame,
};

/// 有界音频帧队列上限（8 帧 × 5ms = 40ms），超限时丢弃最老帧防止音画延迟持续漂移。
const MAX_QUEUED_CAPTURE_FRAMES: usize = 8;

/// 跨平台系统环回音频采集工厂：按操作系统路由至原生系统音频采集后端
///（Windows WASAPI Loopback / macOS 14.2+ CoreAudio Process Tap / Linux `.monitor` 源）。
pub struct AudioCapturerFactory;

impl AudioCapturerFactory {
    /// 创建当前平台的系统环回音频采集器；当平台或系统版本不支持系统音频采集时返回清晰诊断错误。
    pub fn create_system_loopback() -> Result<Box<dyn AudioCapturer>, AppError> {
        #[cfg(windows)]
        {
            Ok(Box::new(CpalAudioCapturer::new_system_loopback()?))
        }
        #[cfg(target_os = "macos")]
        {
            Ok(Box::new(
                crate::audio::mac_coreaudio_tap::MacCoreAudioTapCapturer::new_system_loopback()?,
            ))
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Box::new(
                crate::audio::linux_audio::LinuxMonitorAudioCapturer::new_system_loopback()?,
            ))
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            Err(AppError::Media(
                "当前平台尚未实现系统环回音频采集器".to_owned(),
            ))
        }
    }

    /// 创建本地麦克风输入采集器（基于 `cpal` 默认输入设备，输出 48kHz 双声道 5ms PCM16 帧以适配单条 QUIC Datagram）。
    pub fn create_microphone_input() -> Result<Box<dyn AudioCapturer>, AppError> {
        Ok(Box::new(CpalMicrophoneCapturer::new()?))
    }
}

/// 基于 `cpal` 与默认设备热切换监听的低延迟系统音频采集器。
pub struct CpalAudioCapturer {
    stream: Option<Stream>,
    rx: Receiver<AudioFrame>,
    seq: Arc<AtomicU32>,
    rebind: AudioHotRebindTracker,
    #[cfg(windows)]
    _wasapi_watcher: Option<crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher>,
    sample_rate: u32,
    channels: u8,
}

// SAFETY: `CpalAudioCapturer` 仅封装后台已启动的 `cpal::Stream` 句柄、线程安全 `Receiver`
// 及多线程 COM 监听器，在 `AudioCapturer: Send` 线程间安全移交所有权并在停止时统一释放。
unsafe impl Send for CpalAudioCapturer {}

impl CpalAudioCapturer {
    /// 启动默认输出设备的环回采集（Windows WASAPI Loopback）并挂接默认音频设备热切换监听；
    /// 若无输出设备则回退默认输入设备。
    pub fn new_system_loopback() -> Result<Self, AppError> {
        #[cfg(windows)]
        let (wasapi_watcher, epoch_handle) =
            match crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher::new_render_watcher()
            {
                Ok(w) => {
                    let handle = w.epoch_handle();
                    (Some(w), handle)
                }
                Err(err) => {
                    warn!("注册 WASAPI 默认设备监听器失败，仅依赖流失效回调热重建：{err}");
                    (None, Arc::new(AtomicU64::new(0)))
                }
            };
        #[cfg(not(windows))]
        let epoch_handle = Arc::new(AtomicU64::new(0));

        let seq = Arc::new(AtomicU32::new(1));
        let rebind = AudioHotRebindTracker::new(epoch_handle, DEFAULT_AUDIO_REBIND_BACKOFF);
        let (stream, rx) = build_loopback_capture_stream(&seq, rebind.invalidated_flag())?;

        Ok(Self {
            stream: Some(stream),
            rx,
            seq,
            rebind,
            #[cfg(windows)]
            _wasapi_watcher: wasapi_watcher,
            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
        })
    }

    /// 主动触发一次默认音频设备重绑检查（供 UI 刷新或集成测试触发）。
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// 返回自创建以来因设备切换/失效成功完成的热重绑次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// 若检测到默认设备变更或旧流失效，则先释放旧流再尝试无缝重绑新默认设备。
    fn maybe_rebind_stream(&mut self) {
        let now = Instant::now();
        if !self
            .rebind
            .should_attempt_rebind(self.stream.is_none(), now)
        {
            return;
        }
        // 先彻底释放旧 WASAPI 流，避免旧设备句柄占用干扰新默认端点初始化。
        self.stream = None;
        match build_loopback_capture_stream(&self.seq, self.rebind.invalidated_flag()) {
            Ok((new_stream, new_rx)) => {
                self.stream = Some(new_stream);
                self.rx = new_rx;
                self.rebind.record_rebind_success(now);
                debug!(
                    rebind_count = self.rebind.rebind_count(),
                    "音频采集流已无缝热重绑至最新默认设备"
                );
            }
            Err(err) => {
                self.rebind.record_rebind_failure(now);
                warn!("音频采集流热重绑暂未就绪，稍后自动重试：{err}");
            }
        }
    }
}

impl AudioCapturer for CpalAudioCapturer {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
        self.maybe_rebind_stream();
        if self.stream.is_none() {
            let sleep_ms = u64::from(timeout_ms).min(50);
            if sleep_ms > 0 {
                std::thread::sleep(Duration::from_millis(sleep_ms));
            }
            return Ok(None);
        }
        let timeout = Duration::from_millis(u64::from(timeout_ms));
        match self.rx.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                warn!("音频采集通道已断开，标记设备失效并准备热重绑");
                self.stream = None;
                self.rebind.mark_invalidated();
                Ok(None)
            }
        }
    }
}

/// 在当前系统默认音频端点上构建并启动 `cpal` 环回采集流（附带设备失效回调置位）。
fn build_loopback_capture_stream(
    seq: &Arc<AtomicU32>,
    invalidated: Arc<AtomicBool>,
) -> Result<(Stream, Receiver<AudioFrame>), AppError> {
    let host = cpal::default_host();
    let (device, supported) = if let Some(out_dev) = host.default_output_device() {
        let cfg = out_dev
            .default_output_config()
            .map_err(|err| AppError::Media(format!("获取默认音频输出设备配置失败：{err}")))?;
        (out_dev, cfg)
    } else if let Some(in_dev) = host.default_input_device() {
        let cfg = in_dev
            .default_input_config()
            .map_err(|err| AppError::Media(format!("获取默认音频输入设备配置失败：{err}")))?;
        (in_dev, cfg)
    } else {
        return Err(AppError::Media(
            "本机未检测到可用的音频采集或环回设备".to_owned(),
        ));
    };

    build_input_stream_from_device(&device, supported, seq, invalidated, "环回音频")
}

/// 在给定 `cpal::Device` 与 `SupportedStreamConfig` 上构建并启动定长 5ms 48kHz 立体声采集流，
/// 支持 `F32`/`I16`/`U16` 采样格式、任意单/双声道线性重采样与有界帧队列，供环回与麦克风采集复用。
pub(crate) fn build_input_stream_from_device(
    device: &Device,
    supported: SupportedStreamConfig,
    seq: &Arc<AtomicU32>,
    invalidated: Arc<AtomicBool>,
    stream_label: &'static str,
) -> Result<(Stream, Receiver<AudioFrame>), AppError> {
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    let src_rate = stream_config.sample_rate;
    let src_channels = usize::from(stream_config.channels);

    let (tx, rx) = bounded::<AudioFrame>(MAX_QUEUED_CAPTURE_FRAMES);
    let seq_clone = Arc::clone(seq);
    let frame_samples = samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        DEFAULT_AUDIO_FRAME_MS,
    );

    let err_cb = move |err: cpal::Error| {
        if is_stream_device_invalidated(&err) {
            invalidated.store(true, Ordering::Release);
            warn!(
                stream = stream_label,
                "检测到音频采集设备失效/切换，已触发热重绑：{err}"
            );
        } else {
            warn!(stream = stream_label, "cpal 音频采集流回调异常：{err}");
        }
    };

    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut acc =
                CaptureAccumulator::new(tx, seq_clone, src_rate, src_channels, frame_samples);
            device.build_input_stream(
                stream_config,
                move |data: &[f32], _| acc.push_f32(data),
                err_cb,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut acc =
                CaptureAccumulator::new(tx, seq_clone, src_rate, src_channels, frame_samples);
            let mut scratch = Vec::new();
            device.build_input_stream(
                stream_config,
                move |data: &[i16], _| {
                    scratch.clear();
                    scratch.extend(data.iter().map(|&s| f32::from(s) / f32::from(i16::MAX)));
                    acc.push_f32(&scratch);
                },
                err_cb,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut acc =
                CaptureAccumulator::new(tx, seq_clone, src_rate, src_channels, frame_samples);
            let mut scratch = Vec::new();
            device.build_input_stream(
                stream_config,
                move |data: &[u16], _| {
                    scratch.clear();
                    scratch.extend(data.iter().map(|&s| (f32::from(s) / 32768.0) - 1.0));
                    acc.push_f32(&scratch);
                },
                err_cb,
                None,
            )
        }
        other => {
            return Err(AppError::Media(format!(
                "不支持的{stream_label}采集采样格式：{other:?}"
            )));
        }
    }
    .map_err(|err| AppError::Media(format!("构建 cpal {stream_label}采集流失败：{err}")))?;

    stream
        .play()
        .map_err(|err| AppError::Media(format!("启动 cpal {stream_label}采集流失败：{err}")))?;
    Ok((stream, rx))
}

/// 回调侧定长分帧累积器：将不定长 WASAPI 回调切片重采样并切割为严格 5ms 帧投递。
struct CaptureAccumulator {
    tx: Sender<AudioFrame>,
    seq: Arc<AtomicU32>,
    src_rate: u32,
    src_channels: usize,
    frame_samples: usize,
    resampled_scratch: Vec<f32>,
    pending: Vec<f32>,
    payload_scratch: Vec<u8>,
}

impl CaptureAccumulator {
    /// 初始化重采样与分帧复用缓冲，避免音频实时回调中频繁分配。
    fn new(
        tx: Sender<AudioFrame>,
        seq: Arc<AtomicU32>,
        src_rate: u32,
        src_channels: usize,
        frame_samples: usize,
    ) -> Self {
        Self {
            tx,
            seq,
            src_rate,
            src_channels,
            frame_samples,
            resampled_scratch: Vec::with_capacity(frame_samples * 2),
            pending: Vec::with_capacity(frame_samples * 4),
            payload_scratch: Vec::with_capacity(frame_samples * 2),
        }
    }

    /// 接收一批 `f32` 采集样本，切分为定长 48kHz 双声道帧并写入有界通道。
    fn push_f32(&mut self, input: &[f32]) {
        resample_and_remix_f32(
            input,
            self.src_rate,
            self.src_channels,
            STREAM_AUDIO_SAMPLE_RATE,
            usize::from(STREAM_AUDIO_CHANNELS),
            &mut self.resampled_scratch,
        );
        self.pending.extend_from_slice(&self.resampled_scratch);

        while self.pending.len() >= self.frame_samples {
            encode_f32_to_pcm16_le(
                &self.pending[..self.frame_samples],
                &mut self.payload_scratch,
            );
            self.pending.drain(..self.frame_samples);
            let frame = AudioFrame {
                seq: self.seq.fetch_add(1, Ordering::Relaxed),
                timestamp_us: now_unix_micros(),
                sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                channels: STREAM_AUDIO_CHANNELS,
                frame_ms: DEFAULT_AUDIO_FRAME_MS,
                payload: self.payload_scratch.clone(),
            };
            if let Err(TrySendError::Full(_)) = self.tx.try_send(frame) {
                // 队列满说明消费者滞后，直接丢弃该帧保持端到端低延迟。
            }
        }
    }
}

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
