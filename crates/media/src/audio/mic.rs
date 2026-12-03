//! 基于 `cpal 0.18.2` 的控制端低延迟麦克风输入采集器：
//! 打开系统默认输入设备（`default_input_device()`），支持 `F32`/`I16`/`U16` 与单/双声道线性重采样，
//! 固定输出 48kHz 双声道 5ms PCM16 LE 帧（240 帧 = 960 字节，加 17 字节 `MicAudio` 帧头共 977 字节，
//! 稳定适配 `MAX_DATAGRAM_BYTES = 1200` 单包直传），并在 `Drop` 时干净释放底层流句柄与设备监听线程。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64},
    },
    time::{Duration, Instant},
};

use cpal::{
    Stream,
    traits::{DeviceTrait, HostTrait},
};
use crossbeam_channel::Receiver;
use nndesk_application::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::{debug, warn};

use crate::audio::{
    AudioHotRebindTracker, DEFAULT_AUDIO_REBIND_BACKOFF, STREAM_AUDIO_CHANNELS,
    STREAM_AUDIO_SAMPLE_RATE, capture::build_input_stream_from_device,
};

/// 基于 `cpal` 默认输入设备的控制端低延迟麦克风采集器。
pub struct CpalMicrophoneCapturer {
    stream: Option<Stream>,
    rx: Receiver<AudioFrame>,
    seq: Arc<AtomicU32>,
    rebind: AudioHotRebindTracker,
    #[cfg(windows)]
    _wasapi_watcher: Option<crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher>,
    sample_rate: u32,
    channels: u8,
}

// SAFETY: `CpalMicrophoneCapturer` 仅封装后台已启动的 `cpal::Stream`、线程安全 `Receiver`
// 及多线程 COM 采集设备监听器，可在 `AudioCapturer: Send` 工作线程间安全转移并在 `Drop` 时统一回收。
unsafe impl Send for CpalMicrophoneCapturer {}

impl CpalMicrophoneCapturer {
    /// 打开系统默认麦克风输入设备并启动实时采集流（Windows 下同时挂接 `eCapture` 默认设备变更监听）。
    ///
    /// 约束说明：若本机无默认输入设备，立即返回明确诊断错误而非回退至扬声器环回，防止误采系统声音。
    pub fn new() -> Result<Self, AppError> {
        #[cfg(windows)]
        let (wasapi_watcher, epoch_handle) =
            match crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher::new_capture_watcher()
            {
                Ok(w) => {
                    let handle = w.epoch_handle();
                    (Some(w), handle)
                }
                Err(err) => {
                    warn!("注册 WASAPI 默认麦克风监听器失败，仅依赖流失效回调热重建：{err}");
                    (None, Arc::new(AtomicU64::new(0)))
                }
            };
        #[cfg(not(windows))]
        let epoch_handle = Arc::new(AtomicU64::new(0));

        let seq = Arc::new(AtomicU32::new(1));
        let rebind = AudioHotRebindTracker::new(epoch_handle, DEFAULT_AUDIO_REBIND_BACKOFF);
        let (stream, rx) = build_microphone_capture_stream(&seq, rebind.invalidated_flag())?;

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

    /// 主动触发一次默认麦克风设备热重绑检查（供 UI 切换或集成测试调用）。
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// 返回自创建以来成功热重绑的次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// 若检测到默认麦克风切换或旧采集流失效，则先释放旧流再尝试无缝重绑新默认麦克风。
    fn maybe_rebind_stream(&mut self) {
        let now = Instant::now();
        if !self
            .rebind
            .should_attempt_rebind(self.stream.is_none(), now)
        {
            return;
        }
        self.stream = None;
        match build_microphone_capture_stream(&self.seq, self.rebind.invalidated_flag()) {
            Ok((new_stream, new_rx)) => {
                self.stream = Some(new_stream);
                self.rx = new_rx;
                self.rebind.record_rebind_success(now);
                debug!(
                    rebind_count = self.rebind.rebind_count(),
                    "麦克风采集流已无缝热重绑至最新默认输入设备"
                );
            }
            Err(err) => {
                self.rebind.record_rebind_failure(now);
                warn!("麦克风采集流热重绑暂未就绪，稍后自动重试：{err}");
            }
        }
    }
}

impl Drop for CpalMicrophoneCapturer {
    /// 显式先停止并释放底层 `cpal::Stream`，确保音频回调彻底静默后再释放监听线程与通道。
    fn drop(&mut self) {
        self.stream = None;
    }
}

impl AudioCapturer for CpalMicrophoneCapturer {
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
                warn!("麦克风采集通道已断开，标记设备失效并准备热重绑");
                self.stream = None;
                self.rebind.mark_invalidated();
                Ok(None)
            }
        }
    }
}

/// 在系统默认麦克风输入设备上构建并启动 `cpal` 采集流（不回退至输出设备，避免误采桌面声音）。
fn build_microphone_capture_stream(
    seq: &Arc<AtomicU32>,
    invalidated: Arc<AtomicBool>,
) -> Result<(Stream, Receiver<AudioFrame>), AppError> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| AppError::Media("本机未检测到可用的默认麦克风输入设备".to_owned()))?;
    let supported = device
        .default_input_config()
        .map_err(|err| AppError::Media(format!("获取默认麦克风输入配置失败：{err}")))?;
    build_input_stream_from_device(&device, supported, seq, invalidated, "麦克风")
}
