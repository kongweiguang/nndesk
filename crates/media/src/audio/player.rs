//! 基于 `cpal 0.18.2` 与 Windows WASAPI 设备变更监听的主控端低延迟音频播放器：
//! 支持有界抖动缓冲（超限按声道对齐丢旧帧防积压）、原子静音/音量控制、欠载静音填充，
//! 以及耳机/蓝牙插拔与默认播放设备切换时的自动无缝热重建（保持静音与音量状态不丢失）。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Instant,
};

use cpal::{
    SampleFormat, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use nndesk_application::{
    AppError,
    ports::media::{AudioFrame, AudioPlayer},
};
use tracing::{debug, warn};

use crate::audio::{
    AudioHotRebindTracker, DEFAULT_AUDIO_REBIND_BACKOFF, decode_pcm16_le_to_f32,
    is_stream_device_invalidated, resample_and_remix_f32,
};

/// 播放侧允许缓存的最大音频时长（50 ms），超出即裁剪队首旧样本确保低延迟实时播放。
const MAX_PLAYBACK_BUFFER_MS: usize = 50;

/// 常见虚拟音频线/虚拟麦克风渲染端点名称特征表（统一小写匹配）。
const VIRTUAL_MIC_RENDER_PATTERNS: &[&str] = &[
    "cable input",
    "vb-audio",
    "virtual audio",
    "virtual cable",
    "blackhole",
    "voicemeeter",
    "nndesk virtual",
    "nndesk mic",
    "virtual mic",
];

/// 判断音频输出端点名称是否属于虚拟音频线/虚拟麦克风渲染端点（不区分大小写）。
///
/// 该纯函数用于被控端自动探测虚拟麦克风注入通道，严格排除物理扬声器/耳机端点，
/// 避免远端麦克风语音在宿主机外放产生回声。
pub fn is_virtual_mic_render_endpoint_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VIRTUAL_MIC_RENDER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// 扫描本机全部 `cpal` 音频输出设备，返回首个命中虚拟麦克风渲染端点特征的设备名称。
///
/// 约束说明：只读枚举不打开音频流；未安装虚拟声卡驱动时返回 `None`，绝不回退默认扬声器。
pub fn probe_virtual_mic_render_device() -> Option<String> {
    let host = cpal::default_host();
    let devices = host.output_devices().ok()?;
    for dev in devices {
        if let Ok(desc) = dev.description() {
            let name = desc.name().to_owned();
            if is_virtual_mic_render_endpoint_name(&name) {
                return Some(name);
            }
        }
    }
    None
}

/// 音频播放共享状态（渲染回调与推流线程共享）。
struct PlaybackRing {
    samples: Mutex<VecDeque<f32>>,
    max_samples: usize,
    dst_rate: u32,
    dst_channels: usize,
    muted: AtomicBool,
    volume_bits: AtomicU32,
}

impl PlaybackRing {
    /// 创建有界播放环形缓冲状态（可继承热重绑前的静音与音量设置）。
    fn new_with_controls(dst_rate: u32, dst_channels: usize, muted: bool, volume: f32) -> Self {
        let max_samples = ((dst_rate as usize * MAX_PLAYBACK_BUFFER_MS) / 1000) * dst_channels;
        Self {
            samples: Mutex::new(VecDeque::with_capacity(max_samples)),
            max_samples: max_samples.max(dst_channels * 256),
            dst_rate,
            dst_channels,
            muted: AtomicBool::new(muted),
            volume_bits: AtomicU32::new(volume.clamp(0.0, 1.0).to_bits()),
        }
    }

    /// 推入已转换到目标设备格式的样本，超过低延迟上限时按整帧声道对齐裁剪队首陈旧音频（杜绝左右声道错位）。
    fn push_samples(&self, data: &[f32]) {
        let mut guard = match self.samples.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.len() + data.len() > self.max_samples {
            let overflow = (guard.len() + data.len()).saturating_sub(self.max_samples);
            let ch = self.dst_channels.max(1);
            let aligned_overflow = overflow.div_ceil(ch) * ch;
            let aligned_avail = (guard.len() / ch) * ch;
            let drain_count = aligned_overflow.min(aligned_avail);
            guard.drain(..drain_count);
        }
        guard.extend(data.iter().copied());
    }

    /// 从环形缓冲读取样本填充音频设备输出切片；静音或欠载时平滑补零。
    fn pop_into_f32(&self, dst: &mut [f32]) {
        let muted = self.muted.load(Ordering::Relaxed);
        let volume = f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let mut guard = match self.samples.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for out in dst.iter_mut() {
            let sample = guard.pop_front().unwrap_or(0.0);
            *out = if muted { 0.0 } else { sample * volume };
        }
    }
}

/// 基于 `cpal` 与默认设备热切换监听的低延迟音频播放器（支持默认输出或固定虚拟麦克风渲染端点）。
pub struct CpalAudioPlayer {
    stream: Option<Stream>,
    ring: Arc<PlaybackRing>,
    rebind: AudioHotRebindTracker,
    target_device_name: Option<String>,
    #[cfg(windows)]
    _wasapi_watcher: Option<crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher>,
    decoded_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
}

// SAFETY: `CpalAudioPlayer` 封装已激活的 `cpal::Stream`、线程安全 `Arc<PlaybackRing>` 与多线程 COM 监听器。
unsafe impl Send for CpalAudioPlayer {}

impl CpalAudioPlayer {
    /// 打开系统默认音频输出设备并启动实时播放流，同时注册默认播放设备热切换监听。
    pub fn new() -> Result<Self, AppError> {
        #[cfg(windows)]
        let (wasapi_watcher, epoch_handle) =
            match crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher::new_render_watcher()
            {
                Ok(w) => {
                    let handle = w.epoch_handle();
                    (Some(w), handle)
                }
                Err(err) => {
                    warn!("注册 WASAPI 播放设备监听器失败，仅依赖流失效回调热重建：{err}");
                    (None, Arc::new(AtomicU64::new(0)))
                }
            };
        #[cfg(not(windows))]
        let epoch_handle = Arc::new(AtomicU64::new(0));

        let rebind = AudioHotRebindTracker::new(epoch_handle, DEFAULT_AUDIO_REBIND_BACKOFF);
        let (stream, ring) = build_playback_stream(None, false, 1.0, rebind.invalidated_flag())?;

        Ok(Self {
            stream: Some(stream),
            ring,
            rebind,
            target_device_name: None,
            #[cfg(windows)]
            _wasapi_watcher: wasapi_watcher,
            decoded_scratch: Vec::with_capacity(2048),
            resampled_scratch: Vec::with_capacity(2048),
        })
    }

    /// 按设备名精确打开指定音频输出端点（如虚拟麦克风渲染端点 `CABLE Input`），
    /// 供被控端将控制端 `MicAudio` 注入虚拟麦克风线路。
    ///
    /// 安全约束：若指定设备不存在或为空，立即返回错误且**严禁回退至系统默认扬声器**，
    /// 同时不订阅默认播放设备热切换事件，防止插拔耳机时意外把麦克风路由到宿主机外放。
    pub fn new_for_device_name(device_name: &str) -> Result<Self, AppError> {
        let trimmed = device_name.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media("音频输出设备名称不能为空".to_owned()));
        }
        let rebind =
            AudioHotRebindTracker::new(Arc::new(AtomicU64::new(0)), DEFAULT_AUDIO_REBIND_BACKOFF);
        let (stream, ring) =
            build_playback_stream(Some(trimmed), false, 1.0, rebind.invalidated_flag())?;

        Ok(Self {
            stream: Some(stream),
            ring,
            rebind,
            target_device_name: Some(trimmed.to_owned()),
            #[cfg(windows)]
            _wasapi_watcher: None,
            decoded_scratch: Vec::with_capacity(2048),
            resampled_scratch: Vec::with_capacity(2048),
        })
    }

    /// 主动触发一次播放设备热重绑检查（供 UI 刷新或集成测试调用）。
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// 返回自创建以来成功热重绑的次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// 检测到默认设备变更或旧播放流失效时，先释放旧流再按原绑定目标无缝重建并继承静音/音量设置。
    fn maybe_rebind_stream(&mut self) {
        let now = Instant::now();
        if !self
            .rebind
            .should_attempt_rebind(self.stream.is_none(), now)
        {
            return;
        }
        let muted = self.ring.muted.load(Ordering::Relaxed);
        let volume = f32::from_bits(self.ring.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        self.stream = None;
        match build_playback_stream(
            self.target_device_name.as_deref(),
            muted,
            volume,
            self.rebind.invalidated_flag(),
        ) {
            Ok((new_stream, new_ring)) => {
                self.stream = Some(new_stream);
                self.ring = new_ring;
                self.rebind.record_rebind_success(now);
                debug!(
                    rebind_count = self.rebind.rebind_count(),
                    rate = self.ring.dst_rate,
                    channels = self.ring.dst_channels,
                    target = self.target_device_name.as_deref().unwrap_or("<default>"),
                    "音频播放流已无缝热重绑至目标输出设备"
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
        self.maybe_rebind_stream();
        if self.stream.is_none()
            || frame.payload.is_empty()
            || frame.channels == 0
            || frame.sample_rate == 0
        {
            return Ok(());
        }
        decode_pcm16_le_to_f32(&frame.payload, 1.0, &mut self.decoded_scratch)?;
        resample_and_remix_f32(
            &self.decoded_scratch,
            frame.sample_rate,
            usize::from(frame.channels),
            self.ring.dst_rate,
            self.ring.dst_channels,
            &mut self.resampled_scratch,
        );
        self.ring.push_samples(&self.resampled_scratch);
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) {
        self.ring.muted.store(muted, Ordering::Relaxed);
    }

    fn set_volume(&mut self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.ring
            .volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }
}

/// 在目标音频输出设备（`None` 表示系统默认输出，`Some(name)` 表示按名称精确匹配）上构建并启动 `cpal` 实时播放流。
fn build_playback_stream(
    target_device_name: Option<&str>,
    muted: bool,
    volume: f32,
    invalidated: Arc<AtomicBool>,
) -> Result<(Stream, Arc<PlaybackRing>), AppError> {
    let host = cpal::default_host();
    let device = match target_device_name {
        Some(name) => find_output_device_by_name(&host, name)?,
        None => host
            .default_output_device()
            .ok_or_else(|| AppError::Media("未找到可用的系统默认音频输出设备".to_owned()))?,
    };
    let supported = device
        .default_output_config()
        .map_err(|err| AppError::Media(format!("获取音频输出设备配置失败：{err}")))?;
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    let ring = Arc::new(PlaybackRing::new_with_controls(
        stream_config.sample_rate,
        usize::from(stream_config.channels),
        muted,
        volume,
    ));
    let ring_for_cb = Arc::clone(&ring);

    let err_cb = move |err: cpal::Error| {
        if is_stream_device_invalidated(&err) {
            invalidated.store(true, Ordering::Release);
            warn!("检测到音频播放设备失效/切换，已触发热重绑：{err}");
        } else {
            warn!("cpal 音频播放流回调异常：{err}");
        }
    };

    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            stream_config,
            move |data: &mut [f32], _| ring_for_cb.pop_into_f32(data),
            err_cb,
            None,
        ),
        SampleFormat::I16 => {
            let mut tmp = Vec::new();
            device.build_output_stream(
                stream_config,
                move |data: &mut [i16], _| {
                    tmp.resize(data.len(), 0.0);
                    ring_for_cb.pop_into_f32(&mut tmp);
                    for (dst, &src) in data.iter_mut().zip(tmp.iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
                    }
                },
                err_cb,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut tmp = Vec::new();
            device.build_output_stream(
                stream_config,
                move |data: &mut [u16], _| {
                    tmp.resize(data.len(), 0.0);
                    ring_for_cb.pop_into_f32(&mut tmp);
                    for (dst, &src) in data.iter_mut().zip(tmp.iter()) {
                        let norm = (src.clamp(-1.0, 1.0) + 1.0) * 0.5;
                        *dst = (norm * f32::from(u16::MAX)).round() as u16;
                    }
                },
                err_cb,
                None,
            )
        }
        other => {
            return Err(AppError::Media(format!(
                "不支持的音频输出采样格式：{other:?}"
            )));
        }
    }
    .map_err(|err| AppError::Media(format!("构建 cpal 音频播放流失败：{err}")))?;

    stream
        .play()
        .map_err(|err| AppError::Media(format!("启动 cpal 音频播放流失败：{err}")))?;
    Ok((stream, ring))
}

/// 在 `cpal::Host` 输出设备列表中按名称不区分大小写精确查找目标音频渲染端点，不回退至默认扬声器。
fn find_output_device_by_name(
    host: &cpal::Host,
    device_name: &str,
) -> Result<cpal::Device, AppError> {
    let devices = host
        .output_devices()
        .map_err(|err| AppError::Media(format!("枚举音频输出设备失败：{err}")))?;
    for dev in devices {
        if let Ok(desc) = dev.description()
            && desc.name().eq_ignore_ascii_case(device_name)
        {
            return Ok(dev);
        }
    }
    Err(AppError::NotFound(format!(
        "未找到指定音频输出设备：{device_name}"
    )))
}
