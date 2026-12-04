//! 供 CPAL 输入采集（麦克风与非原生环回兜底）共用的有状态重采样定长分帧流构建器。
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

/// 回调线程向编码侧交付的定长 10ms 浮点 PCM 块。
pub(crate) struct RawPcmCaptureChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
}

/// 在给定 `cpal::Device` 上启动有状态重采样定长分帧输入流。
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

    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut acc = StatefulCaptureAccumulator::new(
                tx,
                src_rate,
                src_channels,
                dst_channels,
                frame_samples,
            );
            device.build_input_stream(
                stream_config,
                move |data: &[f32], _| acc.push_f32(data),
                err_cb,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut acc = StatefulCaptureAccumulator::new(
                tx,
                src_rate,
                src_channels,
                dst_channels,
                frame_samples,
            );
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
            let mut acc = StatefulCaptureAccumulator::new(
                tx,
                src_rate,
                src_channels,
                dst_channels,
                frame_samples,
            );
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
