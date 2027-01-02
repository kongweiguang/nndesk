//! WASAPI 原始采样格式解码、预分配 10ms PCM 复用分片与设备时钟查询辅助模块。
//!
//! @author kongweiguang

use std::{
    ptr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use windows::Win32::Media::Audio::IAudioClock;

use crate::audio::{
    STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, win_wasapi_activate::WasapiSampleEncoding,
};

/// 采集侧已分帧 PCM 块队列上限（6 × 10ms = 60ms）。
pub(super) const MAX_QUEUED_PCM_CHUNKS: usize = 6;
/// 预分配 PCM 复用池容量（覆盖队列深度 + 生产者/消费者在途块）。
pub(super) const PCM_RECYCLE_POOL_CAPACITY: usize = MAX_QUEUED_PCM_CHUNKS + 4;

/// 采集线程向编码器交付的 10ms 48kHz 双声道浮点块。
pub(crate) struct CapturedPcmChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
}

/// 采集工作线程独占的 PCM 块队列与回收通道。
pub(super) struct WasapiChunkQueue {
    pub(super) tx: Sender<CapturedPcmChunk>,
    pub(super) rx_for_drop: Receiver<CapturedPcmChunk>,
    pub(super) recycle_tx: Sender<Vec<f32>>,
    pub(super) recycle_rx: Receiver<Vec<f32>>,
    pub(super) dropped_chunks: Arc<AtomicU64>,
}

/// 将 WASAPI 原始字节缓冲安全解码为 `f32` 样本并清零异常非有限浮点数。
pub(super) fn decode_wasapi_buffer_to_f32(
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
            for i in 0..total_samples {
                let off = i * 3;
                let (b0, b1, b2) = unsafe {
                    (
                        *data_ptr.add(off),
                        *data_ptr.add(off + 1),
                        *data_ptr.add(off + 2),
                    )
                };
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

/// 使用游标偏移 + 预分配回收池按 `10ms` 定长切片发送，消除稳态每帧堆分配与 O(n) 移位。
pub(super) fn drain_pending_chunks(
    pending: &mut Vec<f32>,
    pending_head: &mut usize,
    frame_samples: usize,
    queue: &WasapiChunkQueue,
    stream_epoch_us: u64,
    emitted_frames_48k: &mut u64,
) -> bool {
    let frames_per_chunk = frame_samples / usize::from(STREAM_AUDIO_CHANNELS);
    while pending.len().saturating_sub(*pending_head) >= frame_samples {
        let mut samples = queue
            .recycle_rx
            .try_recv()
            .unwrap_or_else(|_| Vec::with_capacity(frame_samples));
        samples.clear();
        samples.extend_from_slice(&pending[*pending_head..*pending_head + frame_samples]);
        *pending_head += frame_samples;

        let delta_us =
            emitted_frames_48k.saturating_mul(1_000_000) / u64::from(STREAM_AUDIO_SAMPLE_RATE);
        let timestamp_us = stream_epoch_us.saturating_add(delta_us);
        *emitted_frames_48k = emitted_frames_48k.saturating_add(frames_per_chunk as u64);

        let mut chunk = CapturedPcmChunk {
            samples,
            timestamp_us,
        };
        let mut delivered = false;
        for _ in 0..(MAX_QUEUED_PCM_CHUNKS + 2) {
            match queue.tx.try_send(chunk) {
                Ok(()) => {
                    delivered = true;
                    break;
                }
                Err(TrySendError::Full(returned)) => {
                    chunk = returned;
                    if let Ok(mut evicted) = queue.rx_for_drop.try_recv() {
                        evicted.samples.clear();
                        let _ = queue.recycle_tx.try_send(evicted.samples);
                        queue.dropped_chunks.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        if !delivered {
            queue.dropped_chunks.fetch_add(1, Ordering::Relaxed);
        }
    }
    if *pending_head == pending.len() {
        pending.clear();
        *pending_head = 0;
    } else if *pending_head >= frame_samples * 4 {
        pending.drain(..*pending_head);
        *pending_head = 0;
    }
    true
}

/// 查询 WASAPI 设备时钟当前原始 tick 位置。
pub(super) fn query_audio_clock_position(clock: Option<&IAudioClock>) -> Option<u64> {
    let mut position = 0u64;
    unsafe { clock?.GetPosition(&mut position, None) }.ok()?;
    Some(position)
}

/// 查询 WASAPI 设备时钟 tick 频率（Hz）。
pub(super) fn query_audio_clock_frequency(clock: Option<&IAudioClock>) -> Option<u64> {
    unsafe { clock?.GetFrequency() }.ok().filter(|&hz| hz > 0)
}

/// 返回当前 UNIX 微秒时间戳。
pub(super) fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
