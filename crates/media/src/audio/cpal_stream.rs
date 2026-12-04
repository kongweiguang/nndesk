//! 供 CPAL 输入采集与实时输出播放共用的多采样格式（`F32`/`I16`/`U16`/`I32`）流构建器与 5ms 防爆音淡入斜坡。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use cpal::{
    Device, SampleFormat, Stream, StreamConfig, SupportedStreamConfig,
    traits::{DeviceTrait, StreamTrait},
};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::AppError;
use tracing::warn;

use crate::audio::{STREAM_AUDIO_SAMPLE_RATE, StatefulResampler, is_stream_device_invalidated};

/// 有界原始 10ms PCM 采集块队列上限（6 帧 × 10ms = 60ms）。
const MAX_QUEUED_RAW_PCM_CHUNKS: usize = 6;
/// 热切换采集设备后的 5ms（48kHz 下 240 帧/声道）线性淡入长度，消除不同声卡 ADC 直流偏置跳变咔哒声。
pub(crate) const HOTSWAP_FADE_IN_FRAMES_48K: usize = 240;

/// 回调线程向编码侧交付的定长 10ms 浮点 PCM 块。
pub(crate) struct RawPcmCaptureChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
}

/// 对设备热切换或重绑后的首段交错 `f32` 样本施加 `5ms`（240 frames/ch）`0.0 -> 1.0` 线性淡入斜坡。
pub(crate) fn apply_hotswap_fade_in(
    samples: &mut [f32],
    channels: usize,
    remaining_frames: &mut usize,
) {
    if *remaining_frames == 0 || samples.is_empty() || channels == 0 {
        return;
    }
    let total_frames = samples.len() / channels;
    let ramp_total = HOTSWAP_FADE_IN_FRAMES_48K as f32;
    for f in 0..total_frames {
        if *remaining_frames == 0 {
            break;
        }
        let progressed = HOTSWAP_FADE_IN_FRAMES_48K.saturating_sub(*remaining_frames) + 1;
        let gain = (progressed as f32 / ramp_total).clamp(0.0, 1.0);
        let base = f * channels;
        for ch in 0..channels {
            samples[base + ch] *= gain;
        }
        *remaining_frames -= 1;
    }
}

/// 在给定 `cpal::Device` 上启动有状态重采样定长分帧输入流（覆盖 `F32`/`I16`/`U16`/`I32` 采样格式）。
pub(crate) fn build_raw_pcm_input_stream_from_device(
    device: &Device,
    supported: SupportedStreamConfig,
    dst_channels: usize,
    frame_samples: usize,
    invalidated: Arc<AtomicBool>,
    stream_label: &'static str,
) -> Result<(Stream, Receiver<RawPcmCaptureChunk>), AppError> {
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    let src_rate = stream_config.sample_rate;
    let src_channels = usize::from(stream_config.channels);

    let (tx, rx) = bounded::<RawPcmCaptureChunk>(MAX_QUEUED_RAW_PCM_CHUNKS);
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

    let mut acc =
        StatefulCaptureAccumulator::new(tx, src_rate, src_channels, dst_channels, frame_samples);
    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            stream_config,
            move |data: &[f32], _| acc.push_f32(data),
            err_cb,
            None,
        ),
        SampleFormat::I16 => {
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
        SampleFormat::I32 => {
            let mut scratch = Vec::new();
            device.build_input_stream(
                stream_config,
                move |data: &[i32], _| {
                    scratch.clear();
                    scratch.extend(
                        data.iter()
                            .map(|&s| ((s as f64) / f64::from(i32::MAX)) as f32),
                    );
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

/// 在给定输出 `cpal::Device` 上构建并启动实时渲染流（兼容 `F32`/`I16`/`U16`/`I32` 声卡输出格式）。
pub(crate) fn build_f32_output_stream_from_device<F>(
    device: &Device,
    sample_format: SampleFormat,
    stream_config: StreamConfig,
    invalidated: Arc<AtomicBool>,
    mut render_cb: F,
) -> Result<Stream, AppError>
where
    F: FnMut(&mut [f32]) + Send + 'static,
{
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
            move |data: &mut [f32], _| render_cb(data),
            err_cb,
            None,
        ),
        SampleFormat::I16 => {
            let mut tmp = Vec::new();
            device.build_output_stream(
                stream_config,
                move |data: &mut [i16], _| {
                    tmp.resize(data.len(), 0.0);
                    render_cb(&mut tmp);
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
                    render_cb(&mut tmp);
                    for (dst, &src) in data.iter_mut().zip(tmp.iter()) {
                        let norm = (src.clamp(-1.0, 1.0) + 1.0) * 0.5;
                        *dst = (norm * f32::from(u16::MAX)).round() as u16;
                    }
                },
                err_cb,
                None,
            )
        }
        SampleFormat::I32 => {
            let mut tmp = Vec::new();
            device.build_output_stream(
                stream_config,
                move |data: &mut [i32], _| {
                    tmp.resize(data.len(), 0.0);
                    render_cb(&mut tmp);
                    for (dst, &src) in data.iter_mut().zip(tmp.iter()) {
                        *dst =
                            (f64::from(src.clamp(-1.0, 1.0)) * f64::from(i32::MAX)).round() as i32;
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
    Ok(stream)
}

/// 回调侧有状态连续重采样与定长 10ms 分帧累积器（消除回调边界相位跳变底噪）。
struct StatefulCaptureAccumulator {
    tx: Sender<RawPcmCaptureChunk>,
    resampler: StatefulResampler,
    frame_samples: usize,
    resampled_scratch: Vec<f32>,
    pending: Vec<f32>,
}

impl StatefulCaptureAccumulator {
    /// 初始化有状态重采样器与复用暂存缓冲。
    fn new(
        tx: Sender<RawPcmCaptureChunk>,
        src_rate: u32,
        src_channels: usize,
        dst_channels: usize,
        frame_samples: usize,
    ) -> Self {
        Self {
            tx,
            resampler: StatefulResampler::new(
                src_rate,
                src_channels,
                STREAM_AUDIO_SAMPLE_RATE,
                dst_channels,
            ),
            frame_samples,
            resampled_scratch: Vec::with_capacity(frame_samples * 2),
            pending: Vec::with_capacity(frame_samples * 4),
        }
    }

    /// 将回调输入样本有状态重采样至 48kHz 目标声道，切出定长 10ms 帧投递至消费线程。
    fn push_f32(&mut self, input: &[f32]) {
        self.resampler.process(input, &mut self.resampled_scratch);
        self.pending.extend_from_slice(&self.resampled_scratch);

        while self.pending.len() >= self.frame_samples {
            let samples: Vec<f32> = self.pending.drain(..self.frame_samples).collect();
            let chunk = RawPcmCaptureChunk {
                samples,
                timestamp_us: now_unix_micros(),
            };
            if let Err(TrySendError::Full(_)) = self.tx.try_send(chunk) {
                // 队列已满说明消费端繁忙，丢弃单块维持低延迟。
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
