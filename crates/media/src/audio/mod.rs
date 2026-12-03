//! 音频采集、低延迟播放与 48kHz PCM 紧凑帧封装（兼容单条 QUIC Datagram 5ms 帧长）。
//!
//! @author kongweiguang

pub mod capture;
#[cfg(target_os = "linux")]
pub mod linux_audio;
pub mod mac_coreaudio_tap;
pub mod mic;
pub mod player;
#[cfg(windows)]
pub mod win_wasapi_notify;

pub use mic::CpalMicrophoneCapturer;
pub use player::{is_virtual_mic_render_endpoint_name, probe_virtual_mic_render_device};

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use cpal::traits::HostTrait;
use nndesk_application::{AppError, ports::media::AudioFrame};

/// 探测本机是否存在真实的系统音频环回采集能力（Windows WASAPI / macOS 14.2+ CoreAudio Process Tap / Linux `.monitor` 源），
/// 杜绝非 Windows 平台虚报音频能力及采集重连死循环。
pub fn has_audio_capture_endpoint() -> bool {
    #[cfg(windows)]
    {
        let host = cpal::default_host();
        host.default_output_device().is_some() || host.default_input_device().is_some()
    }
    #[cfg(target_os = "macos")]
    {
        mac_coreaudio_tap::is_coreaudio_tap_available()
    }
    #[cfg(target_os = "linux")]
    {
        linux_audio::has_linux_monitor_audio_source()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// 探测本机是否存在可用于远程声音播放的默认输出音频端点。
pub fn has_audio_playback_endpoint() -> bool {
    cpal::default_host().default_output_device().is_some()
}

/// 音频设备热重绑最小重试退避间隔（防止全部音频输出拔出时忙等占满 CPU）。
pub const DEFAULT_AUDIO_REBIND_BACKOFF: Duration = Duration::from_millis(250);

/// 音频端点热切换与失效重建状态机：统一聚合系统默认设备变更代数与流失效标志，
/// 配合有界退避防抖动，供 WASAPI Loopback 采集与播放端共用并支持无硬件确定性单测。
#[derive(Debug)]
pub struct AudioHotRebindTracker {
    change_epoch: Arc<AtomicU64>,
    invalidated: Arc<AtomicBool>,
    observed_epoch: u64,
    last_attempt: Option<Instant>,
    backoff: Duration,
    rebind_count: u64,
    consecutive_failures: u32,
}

impl AudioHotRebindTracker {
    /// 创建绑定外部设备变更代数原子计数器的热重绑状态机。
    pub fn new(change_epoch: Arc<AtomicU64>, backoff: Duration) -> Self {
        let observed_epoch = change_epoch.load(Ordering::Acquire);
        Self {
            change_epoch,
            invalidated: Arc::new(AtomicBool::new(false)),
            observed_epoch,
            last_attempt: None,
            backoff,
            rebind_count: 0,
            consecutive_failures: 0,
        }
    }

    /// 返回流错误回调共享的失效原子标志句柄。
    pub fn invalidated_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.invalidated)
    }

    /// 标记当前音频流已失效（如 `AUDCLNT_E_DEVICE_INVALIDATED` 或通道断开）。
    pub fn mark_invalidated(&self) {
        self.invalidated.store(true, Ordering::Release);
    }

    /// 外部主动触发一次默认设备变更重绑检查。
    pub fn bump_epoch(&self) {
        self.change_epoch.fetch_add(1, Ordering::Release);
    }

    /// 判断当前是否需要重绑且已满足退避窗口（`stream_missing` 为 `true` 表示当前无活跃流待恢复）。
    pub fn should_attempt_rebind(&self, stream_missing: bool, now: Instant) -> bool {
        let current_epoch = self.change_epoch.load(Ordering::Acquire);
        let dirty = stream_missing
            || current_epoch != self.observed_epoch
            || self.invalidated.load(Ordering::Acquire);
        if !dirty {
            return false;
        }
        match self.last_attempt {
            Some(prev) => now.saturating_duration_since(prev) >= self.backoff,
            None => true,
        }
    }

    /// 记录一次成功重绑：同步最新代数、清零失效标志与失败计数，并递增成功重绑次数。
    pub fn record_rebind_success(&mut self, now: Instant) {
        self.observed_epoch = self.change_epoch.load(Ordering::Acquire);
        self.invalidated.store(false, Ordering::Release);
        self.last_attempt = Some(now);
        self.consecutive_failures = 0;
        self.rebind_count = self.rebind_count.saturating_add(1);
    }

    /// 记录一次重绑失败（如用户拔掉了全部扬声器）：保留待重绑状态并推进退避计时器。
    pub fn record_rebind_failure(&mut self, now: Instant) {
        self.last_attempt = Some(now);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }

    /// 返回自启动以来累计成功热重绑的次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind_count
    }

    /// 返回当前连续重绑失败次数。
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

/// 判断 `cpal::Error` 是否代表底层音频端点失效/拔出（含 `AUDCLNT_E_DEVICE_INVALIDATED`）。
pub fn is_stream_device_invalidated(err: &cpal::Error) -> bool {
    if err.kind() == cpal::ErrorKind::DeviceNotAvailable {
        return true;
    }
    let msg = err.to_string();
    #[cfg(windows)]
    {
        win_wasapi_notify::is_wasapi_device_invalidated_error(&msg)
    }
    #[cfg(not(windows))]
    {
        let lower = msg.to_ascii_lowercase();
        lower.contains("invalidated") || lower.contains("no longer available")
    }
}

/// 统一内部串流采样率（48 kHz，与 Opus 及 WASAPI 共享模式默认速率对齐）。
pub const STREAM_AUDIO_SAMPLE_RATE: u32 = 48_000;
/// 统一内部串流声道数（双声道立体声）。
pub const STREAM_AUDIO_CHANNELS: u8 = 2;
/// 默认低延迟音频帧长（5 ms：48kHz 双声道 i16 PCM 仅占 960 字节，可直接装入单条 1200B QUIC Datagram）。
pub const DEFAULT_AUDIO_FRAME_MS: u8 = 5;

/// 计算指定采样率、声道数与帧长对应的交错采样点数（每声道帧数 × 声道数）。
pub const fn samples_per_frame(sample_rate: u32, channels: u8, frame_ms: u8) -> usize {
    let frames_per_ch = (sample_rate as usize * frame_ms as usize) / 1000;
    frames_per_ch * (channels as usize)
}

/// 将 `f32`（`[-1.0, 1.0]`）交错音频样本编码为小端 `i16` PCM 字节切片，防溢出饱和限幅。
pub fn encode_f32_to_pcm16_le(samples: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(samples.len() * 2);
    for &sample in samples {
        let clamped = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let quantized = (clamped * f32::from(i16::MAX)).round() as i16;
        out.extend_from_slice(&quantized.to_le_bytes());
    }
}

/// 将小端 `i16` PCM 载荷解码为 `f32`（`[-1.0, 1.0]`）交错样本并按音量缩放。
pub fn decode_pcm16_le_to_f32(
    payload: &[u8],
    volume: f32,
    out: &mut Vec<f32>,
) -> Result<(), AppError> {
    if !payload.len().is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "PCM16 音频载荷字节数必须为偶数，实际为 {}",
            payload.len()
        )));
    }
    let gain = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.0
    };
    out.clear();
    out.reserve(payload.len() / 2);
    let (chunks, _) = payload.as_chunks::<2>();
    for chunk in chunks {
        let sample = i16::from_le_bytes(*chunk);
        out.push((f32::from(sample) / f32::from(i16::MAX)) * gain);
    }
    Ok(())
}

/// 将任意设备声道与采样率的交错 `f32` 缓冲转换为目标声道数与采样率（轻量线性重采样）。
pub fn resample_and_remix_f32(
    input: &[f32],
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || src_channels == 0 || dst_channels == 0 || src_rate == 0 || dst_rate == 0
    {
        return;
    }
    let src_frames = input.len() / src_channels;
    if src_frames == 0 {
        return;
    }

    if src_rate == dst_rate && src_channels == dst_channels {
        out.extend_from_slice(&input[..src_frames * src_channels]);
        return;
    }

    let dst_frames =
        ((src_frames as u64 * u64::from(dst_rate)) / u64::from(src_rate)).max(1) as usize;
    out.reserve(dst_frames * dst_channels);
    let step = (src_frames as f64) / (dst_frames as f64);

    for df in 0..dst_frames {
        let pos = (df as f64) * step;
        let idx0 = (pos.floor() as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = (pos - (idx0 as f64)) as f32;

        for ch in 0..dst_channels {
            let s0 = sample_channel(input, idx0, src_channels, ch);
            let s1 = sample_channel(input, idx1, src_channels, ch);
            out.push(s0 + (s1 - s0) * frac);
        }
    }
}

/// 构造标准 48kHz 立体声 `AudioFrame` 封装包。
pub fn build_pcm_audio_frame(
    seq: u32,
    timestamp_us: u64,
    channels: u8,
    frame_ms: u8,
    pcm_f32: &[f32],
) -> AudioFrame {
    let mut payload = Vec::with_capacity(pcm_f32.len() * 2);
    encode_f32_to_pcm16_le(pcm_f32, &mut payload);
    AudioFrame {
        seq,
        timestamp_us,
        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
        channels,
        frame_ms,
        payload,
    }
}

/// 按声道数安全读取交错样本，支持单声道复制到双声道与多声道截断混音。
fn sample_channel(input: &[f32], frame: usize, src_channels: usize, dst_ch: usize) -> f32 {
    let base = frame * src_channels;
    if src_channels == 1 {
        input[base]
    } else if dst_ch < src_channels {
        input[base + dst_ch]
    } else {
        input[base]
    }
}
