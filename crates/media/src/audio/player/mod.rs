//! 主控端与被控端虚拟麦注入共用的超低延迟自适应音频播放器（`CpalAudioPlayer`）。
//!
//! P5 架构升级：
//! - 实时回调与工作线程均无互斥锁、零稳态堆分配；
//! - 工作线程启动即申请 MMCSS `"Pro Audio"` / Mach Time-Constraint / Linux RT 优先级；
//! - 消除全部恐慌断言，支持设备热切换与热插拔无缝重建。
//!
//! @author kongweiguang

mod drift;
mod shared;
mod worker;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cpal::{Stream, StreamConfig, traits::DeviceTrait};
use nndesk_session_core::{
    AppError,
    ports::media::{AudioFrame, AudioPlayer},
};
use tracing::{debug, info, warn};

pub use self::drift::{PlaybackDriftController, PlaybackPipeline};
pub use self::shared::{PlaybackSharedState, RealtimeAudioRenderer};
use self::worker::{PlayerPacketProducer, PlayerRuntime, run_playback_worker};
pub use crate::audio::devices::{
    is_virtual_mic_render_endpoint_name, probe_virtual_mic_render_device,
};
use crate::audio::{
    AudioDeviceBrief, AudioHotRebindTracker, AudioRenderReferenceTap, DEFAULT_AUDIO_REBIND_BACKOFF,
    JitterBufferStats,
    cpal_stream::{CpalOutputErrorSink, build_f32_output_stream_from_device},
    default_cpal_host, default_playback_reference_tap,
    devices::{
        enumerate_audio_output_devices, normalize_device_selector, resolve_output_device,
        try_open_with_default_fallback,
    },
    monotonic_now_us,
};

/// 设备切换前等待旧流完成 5ms 增益归零的硬件淡出窗口。
const DEVICE_SWITCH_FADE_WAIT: Duration = Duration::from_millis(10);

/// 一次已启动的播放会话：持有 CPAL 流、无锁包环生产端与解码工作线程。
struct PlaybackSession {
    stream: Option<Stream>,
    runtime: Arc<PlayerRuntime>,
    producer: PlayerPacketProducer,
    worker: Option<JoinHandle<()>>,
}

impl Drop for PlaybackSession {
    fn drop(&mut self) {
        if self.stream.is_some() {
            self.runtime.playback.set_volume(0.0);
            thread::sleep(DEVICE_SWITCH_FADE_WAIT);
        }
        self.stream = None;
        self.runtime.stop.store(true, Ordering::Release);
        self.runtime.wake_worker();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// 基于 `cpal`、无锁实时回调、零分配自适应 JitterBuffer 与设备热切换监听的低延迟音频播放器。
pub struct CpalAudioPlayer {
    session: Option<PlaybackSession>,
    rebind: AudioHotRebindTracker,
    selected_device: Option<String>,
    strict_fixed_endpoint: bool,
    muted: bool,
    volume: f32,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    #[cfg(windows)]
    _wasapi_watcher: Option<crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher>,
}

// SAFETY: `CpalAudioPlayer` 封装已启动后台流、独占 SPSC 生产端与受管工作线程。
unsafe impl Send for CpalAudioPlayer {}

impl CpalAudioPlayer {
    /// 按接收入口的显式单调时间播放一帧。
    pub fn play_at(&mut self, frame: &AudioFrame, arrived_us: u64) -> Result<(), AppError> {
        self.play_internal(frame, arrived_us, None)
    }

    /// 按显式 stream generation 播放。
    pub fn play_with_generation_at(
        &mut self,
        frame: &AudioFrame,
        arrived_us: u64,
        generation: u64,
    ) -> Result<(), AppError> {
        self.play_internal(frame, arrived_us, Some(generation))
    }

    fn play_internal(
        &mut self,
        frame: &AudioFrame,
        arrived_us: u64,
        generation: Option<u64>,
    ) -> Result<(), AppError> {
        self.maybe_rebind_stream();
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        if frame.payload.is_empty() || frame.channels == 0 || frame.sample_rate == 0 {
            return Ok(());
        }
        session.producer.push(frame, arrived_us, generation);
        Ok(())
    }

    /// 打开系统默认音频输出设备并启动实时播放流。
    pub fn new() -> Result<Self, AppError> {
        Self::new_with_reference_tap(None, Some(default_playback_reference_tap()))
    }

    /// 按可选输出设备 ID/名称打开播放器。
    pub fn new_with_device(device_selector: Option<&str>) -> Result<Self, AppError> {
        Self::new_with_reference_tap(device_selector, Some(default_playback_reference_tap()))
    }

    /// 按可选输出设备选择器与显式 AEC3 参考音频句柄打开播放器。
    pub fn new_with_reference_tap(
        device_selector: Option<&str>,
        reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    ) -> Result<Self, AppError> {
        let normalized = normalize_device_selector(device_selector);
        #[cfg(windows)]
        let (wasapi_watcher, epoch_handle) =
            match crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher::new_render_watcher()
            {
                Ok(w) => {
                    let h = w.epoch_handle();
                    (Some(w), h)
                }
                Err(err) => {
                    warn!("注册 WASAPI 播放设备监听器失败，仅依赖流失效回调热重建：{err}");
                    (None, Arc::new(AtomicU64::new(0)))
                }
            };
        #[cfg(not(windows))]
        let epoch_handle = Arc::new(AtomicU64::new(0));

        let rebind = AudioHotRebindTracker::new(epoch_handle, DEFAULT_AUDIO_REBIND_BACKOFF);
        let session = build_playback_session(
            normalized.as_deref(),
            false,
            1.0,
            reference_tap.clone(),
            rebind.invalidated_flag(),
        )?;
        Ok(Self {
            session: Some(session),
            rebind,
            selected_device: normalized,
            strict_fixed_endpoint: false,
            muted: false,
            volume: 1.0,
            reference_tap,
            #[cfg(windows)]
            _wasapi_watcher: wasapi_watcher,
        })
    }

    /// 按设备名精确打开指定音频输出端点（虚拟麦专用，严禁回退物理扬声器）。
    pub fn new_for_device_name(device_name: &str) -> Result<Self, AppError> {
        let trimmed = device_name.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media("音频输出设备名称不能为空".to_owned()));
        }
        let rebind =
            AudioHotRebindTracker::new(Arc::new(AtomicU64::new(0)), DEFAULT_AUDIO_REBIND_BACKOFF);
        let session =
            build_playback_session(Some(trimmed), false, 1.0, None, rebind.invalidated_flag())?;
        Ok(Self {
            session: Some(session),
            rebind,
            selected_device: Some(trimmed.to_owned()),
            strict_fixed_endpoint: true,
            muted: false,
            volume: 1.0,
            reference_tap: None,
            #[cfg(windows)]
            _wasapi_watcher: None,
        })
    }

    /// 运行时无缝热切换本地播放输出设备。
    pub fn select_device(&mut self, device_selector: Option<&str>) -> Result<(), AppError> {
        if self.strict_fixed_endpoint && device_selector.is_none_or(|s| s.trim().is_empty()) {
            return Err(AppError::Media(
                "虚拟麦克风专用播放器禁止切回默认物理扬声器".to_owned(),
            ));
        }
        let normalized = normalize_device_selector(device_selector);
        {
            let host = default_cpal_host();
            let _ = resolve_output_device(&host, normalized.as_deref())?;
        }
        self.session = None;
        let new_session = build_playback_session(
            normalized.as_deref(),
            self.muted,
            self.volume,
            self.reference_tap.clone(),
            self.rebind.invalidated_flag(),
        )?;
        if let Some(t) = &self.reference_tap {
            t.notify_render_device_changed(new_session.runtime.playback.dst_rate());
        }
        self.session = Some(new_session);
        self.selected_device = normalized;
        self.rebind.record_rebind_success(Instant::now());
        Ok(())
    }

    /// 返回当前显式选定的输出设备标识符。
    pub fn selected_device(&self) -> Option<&str> {
        self.selected_device.as_deref()
    }

    /// 返回当前播放器绑定的远端播放参考流句柄。
    pub fn reference_tap(&self) -> Option<Arc<AudioRenderReferenceTap>> {
        self.reference_tap.clone()
    }

    /// 返回无锁自适应抗抖动缓冲统计快照。
    pub fn jitter_stats(&self) -> JitterBufferStats {
        self.session
            .as_ref()
            .map_or_else(JitterBufferStats::default, |s| s.runtime.stats_snapshot())
    }

    /// 返回因包环满载而丢弃的音频帧累计数。
    pub fn dropped_audio_frames(&self) -> u64 {
        self.session
            .as_ref()
            .map_or(0, |s| s.runtime.dropped_packets.load(Ordering::Relaxed))
    }

    /// 返回解码工作线程错误累计数。
    pub fn pipeline_errors(&self) -> u64 {
        self.session
            .as_ref()
            .map_or(0, |s| s.runtime.pipeline_errors.load(Ordering::Relaxed))
    }

    /// 主动触发一次播放设备热重绑检查。
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// 返回自创建以来成功完成的热重绑次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    fn maybe_rebind_stream(&mut self) {
        let now = Instant::now();
        if !self
            .rebind
            .should_attempt_rebind(self.session.is_none(), now)
        {
            return;
        }
        let (muted, volume, tap) = (self.muted, self.volume, self.reference_tap.clone());
        self.session = None;
        let allow_fallback = !self.strict_fixed_endpoint;
        let flag = self.rebind.invalidated_flag();
        match try_open_with_default_fallback(
            self.selected_device.as_deref(),
            allow_fallback,
            |target| build_playback_session(target, muted, volume, tap.clone(), Arc::clone(&flag)),
        ) {
            Ok((new_session, fell_back)) => {
                if fell_back {
                    info!(
                        previous = self.selected_device.as_deref().unwrap_or(""),
                        "已选定播放设备离线，已回退至系统默认输出设备"
                    );
                    self.selected_device = None;
                }
                if let Some(t) = &tap {
                    t.notify_render_device_changed(new_session.runtime.playback.dst_rate());
                }
                let rate = new_session.runtime.playback.dst_rate();
                let channels = new_session.runtime.playback.dst_channels();
                self.session = Some(new_session);
                self.rebind.record_rebind_success(now);
                debug!(
                    rebind_count = self.rebind.rebind_count(),
                    rate, channels, "音频播放流已无缝热重绑"
                );
            }
            Err(err) => {
                self.rebind.record_rebind_failure(now);
                warn!("音频播放流热重绑暂未就绪，稍后自动重试：{err}");
            }
        }
    }
}

impl AudioPlayer for CpalAudioPlayer {
    fn play(&mut self, frame: &AudioFrame) -> Result<(), AppError> {
        self.play_at(frame, monotonic_now_us())
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(session) = self.session.as_ref() {
            session.runtime.playback.set_muted(muted);
        }
    }

    fn set_volume(&mut self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.volume = clamped;
        if let Some(session) = self.session.as_ref() {
            session.runtime.playback.set_volume(clamped);
        }
    }

    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(enumerate_audio_output_devices())
    }

    fn select_device(&mut self, device_id: Option<&str>) -> Result<(), AppError> {
        Self::select_device(self, device_id)
    }
}

/// 构建并启动完整无锁播放会话。
fn build_playback_session(
    target_device: Option<&str>,
    muted: bool,
    volume: f32,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    invalidated: Arc<AtomicBool>,
) -> Result<PlaybackSession, AppError> {
    let host = default_cpal_host();
    let device = resolve_output_device(&host, target_device)?;
    let supported = device
        .default_output_config()
        .map_err(|err| AppError::Media(format!("获取音频输出设备配置失败：{err}")))?;
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    let dst_rate = stream_config.sample_rate;
    let dst_channels = usize::from(stream_config.channels).max(1);

    let playback = Arc::new(PlaybackSharedState::new(
        dst_rate,
        dst_channels,
        muted,
        volume,
        reference_tap,
    ));
    let pipeline = PlaybackPipeline::new(dst_rate, dst_channels)?;
    let output_errors = CpalOutputErrorSink::new(invalidated);
    let (runtime, producer) = PlayerRuntime::new(Arc::clone(&playback), output_errors.clone());
    let worker_runtime = Arc::clone(&runtime);
    let worker = thread::Builder::new()
        .name("nndesk-audio-decode".to_owned())
        .spawn(move || run_playback_worker(worker_runtime, pipeline))
        .map_err(|err| AppError::Media(format!("启动音频解码播放线程失败：{err}")))?;
    runtime.register_worker_thread(worker.thread().clone());

    let mut renderer = RealtimeAudioRenderer::try_new(Arc::clone(&playback))?;
    let stream_result = build_f32_output_stream_from_device(
        &device,
        sample_format,
        stream_config,
        output_errors,
        move |data| renderer.render_into_f32(data),
    );
    match stream_result {
        Ok(stream) => Ok(PlaybackSession {
            stream: Some(stream),
            runtime,
            producer,
            worker: Some(worker),
        }),
        Err(err) => {
            runtime.stop.store(true, Ordering::Release);
            runtime.wake_worker();
            let _ = worker.join();
            Err(err)
        }
    }
}
