//! macOS 14.2+ CoreAudio Process Tap 实时采集器与零锁零分配 IOProc 回调。
//!
//! @author kongweiguang

mod ffi;
mod setup;

use std::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_application::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::info;

use self::{
    ffi::{
        AudioBuffer, AudioBufferList, AudioDeviceIoProcId, AudioObjectId, DISPATCH_TIME_NOW,
        DispatchSemaphore, K_AUDIO_OBJECT_UNKNOWN, NSEC_PER_MSEC, OsStatus, ProcessTapApi,
        audio_device_create_io_proc_id, audio_device_destroy_io_proc_id, audio_device_start,
        audio_device_stop, audio_hardware_destroy_aggregate_device, cf_release,
        dispatch_release, dispatch_semaphore_create, dispatch_semaphore_signal,
        dispatch_semaphore_wait, dispatch_time, objc_get_class, query_macos_product_version,
        resolve_process_tap_api,
    },
    setup::{
        configure_aggregate_device, create_global_stereo_process_tap,
        create_tap_aggregate_device, query_aggregate_device_format,
    },
};
use super::{
    LockFreeAudioRingBuffer, MAC_MAX_TAP_CHANNELS, MacAudioBufferDescriptor,
    MacAudioBufferLayout, SampleClockTimestamp, SpscConsumer, SpscProducer,
    push_planar_audio_to_ring, supports_coreaudio_process_tap, validate_audio_buffer_list,
};
use crate::audio::{
    OPUS_AUDIO_FRAME_MS, OPUS_FRAME_SAMPLES_PER_CHANNEL, OpusAudioEncoder,
    STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, StatefulResampler, samples_per_frame,
};

/// 实时 IOProc 回调共享上下文：使用 `UnsafeCell<SpscProducer>` 消除 Stacked/Tree Borrows UB，
/// 仅 IOProc 单线程写入 `producer`，消费端通过共享引用只访问原子字段。
struct TapCallbackContext {
    producer: std::cell::UnsafeCell<SpscProducer>,
    semaphore: DispatchSemaphore,
    expected_channels: usize,
    discontinuity: AtomicBool,
    /// 信号量合并门控：确保每次挂起仅最多累积 1 次 `dispatch_semaphore_signal`，杜绝信号量漂移导致忙等自旋。
    wakeup_signaled: AtomicBool,
}

/// 检测当前 macOS 版本（>= 14.2）与 CoreAudio Process Tap 运行时符号是否齐备。
pub fn is_coreaudio_tap_available() -> bool {
    let Some((major, minor)) = query_macos_product_version() else {
        return false;
    };
    if !supports_coreaudio_process_tap(major, minor) {
        return false;
    }
    resolve_process_tap_api().is_some()
        && !unsafe { objc_get_class(c"CATapDescription".as_ptr()) }.is_null()
}

/// macOS 14.2+ CoreAudio Process Tap 系统音频采集器。
pub struct MacCoreAudioTapCapturer {
    tap_api: ProcessTapApi,
    tap_object_id: AudioObjectId,
    aggregate_device_id: AudioObjectId,
    io_proc_id: AudioDeviceIoProcId,
    /// 字段声明顺序保证 `Drop` 中显式停止销毁 IOProc 后才释放本堆上下文。
    callback_ctx: Box<TapCallbackContext>,
    ring_consumer: SpscConsumer,
    resampler: StatefulResampler,
    encoder: OpusAudioEncoder,
    seq: AtomicU32,
    sample_clock: SampleClockTimestamp,
    discontinuity_events: u64,
    drain_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
    pending: Vec<f32>,
    payload_scratch: Vec<u8>,
}

// SAFETY: 实时写入端仅通过无锁 SPSC 环形缓冲与 GCD 信号量交互，`MacCoreAudioTapCapturer` 由单一采集线程独占。
unsafe impl Send for MacCoreAudioTapCapturer {}

impl MacCoreAudioTapCapturer {
    /// 初始化并启动 CoreAudio Process Tap 实时系统环回音频采集；
    /// 低于 macOS 14.2 或缺少音频录制权限时诚实返回明确错误。
    pub fn new_system_loopback() -> Result<Self, AppError> {
        let version = query_macos_product_version();
        match version {
            Some((major, minor)) if supports_coreaudio_process_tap(major, minor) => {}
            Some((major, minor)) => {
                return Err(AppError::Media(format!(
                    "macOS {major}.{minor} 不支持 CoreAudio Process Tap（需 macOS 14.2 及以上）"
                )));
            }
            None => {
                return Err(AppError::Media(
                    "无法读取 macOS 系统版本，拒绝启用 CoreAudio Process Tap".to_owned(),
                ));
            }
        }

        let tap_api = resolve_process_tap_api().ok_or_else(|| {
            AppError::Media(
                "运行时未找到 AudioHardwareCreateProcessTap 符号（需 macOS 14.2+）".to_owned(),
            )
        })?;

        let (tap_object_id, tap_uid_cf) = create_global_stereo_process_tap(&tap_api)?;
        let aggregate_device_id = match create_tap_aggregate_device(tap_uid_cf) {
            Ok(dev) => dev,
            Err(err) => {
                // SAFETY: 清理已创建的 Process Tap 与 UID 字符串。
                unsafe {
                    cf_release(tap_uid_cf);
                    let _ = (tap_api.destroy)(tap_object_id);
                }
                return Err(err);
            }
        };
        // SAFETY: 聚合设备创建完成后即可释放临时 UID 字符串。
        unsafe { cf_release(tap_uid_cf) };

        configure_aggregate_device(aggregate_device_id);
        // 在创建/启动 IOProc 之前完成全部可失败资源初始化（ASBD 校验、Opus 编码器、重采样器与 scratch），
        // 避免编码器初始化失败时留下已激活的 IOProc 回调上下文或泄漏聚合设备资源。
        let (device_sample_rate, device_channels) =
            match query_aggregate_device_format(aggregate_device_id) {
                Ok(fmt) => fmt,
                Err(err) => {
                    unsafe {
                        let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                        let _ = (tap_api.destroy)(tap_object_id);
                    }
                    return Err(err);
                }
            };
        let frame_samples = samples_per_frame(
            STREAM_AUDIO_SAMPLE_RATE,
            STREAM_AUDIO_CHANNELS,
            OPUS_AUDIO_FRAME_MS,
        );
        let encoder = match OpusAudioEncoder::new_system_stereo() {
            Ok(encoder) => encoder,
            Err(err) => {
                unsafe {
                    let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                    let _ = (tap_api.destroy)(tap_object_id);
                }
                return Err(err);
            }
        };
        let resampler = StatefulResampler::new(
            device_sample_rate,
            device_channels,
            STREAM_AUDIO_SAMPLE_RATE,
            usize::from(STREAM_AUDIO_CHANNELS),
        );
        let drain_scratch = Vec::with_capacity(frame_samples * 4);
        let resampled_scratch = Vec::with_capacity(frame_samples * 4);
        let pending = Vec::with_capacity(frame_samples * 8);
        let payload_scratch = Vec::with_capacity(256);

        // 预分配 16384 个 f32 样本（约 170ms @ 48kHz 双声道）无锁环形缓冲。
        let semaphore = unsafe { dispatch_semaphore_create(0) };
        if semaphore.is_null() {
            unsafe {
                let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                let _ = (tap_api.destroy)(tap_object_id);
            }
            return Err(AppError::Media(
                "创建音频回调 dispatch_semaphore 失败".to_owned(),
            ));
        }

        let (ring_producer, ring_consumer) =
            LockFreeAudioRingBuffer::with_min_capacity(16_384).split();
        let mut callback_ctx = Box::new(TapCallbackContext {
            producer: std::cell::UnsafeCell::new(ring_producer),
            semaphore,
            expected_channels: device_channels,
            discontinuity: AtomicBool::new(false),
            wakeup_signaled: AtomicBool::new(false),
        });
        let ctx_ptr = (&raw mut *callback_ctx).cast::<c_void>();

        let mut io_proc_id: AudioDeviceIoProcId = ptr::null_mut();
        // SAFETY: `ctx_ptr` 指向堆稳定的 `TapCallbackContext`，析构时先 Stop+Destroy 再释放。
        let create_io_st = unsafe {
            audio_device_create_io_proc_id(
                aggregate_device_id,
                coreaudio_tap_io_proc,
                ctx_ptr,
                &mut io_proc_id,
            )
        };
        if create_io_st != 0 || io_proc_id.is_null() {
            unsafe {
                dispatch_release(semaphore);
                let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                let _ = (tap_api.destroy)(tap_object_id);
            }
            return Err(AppError::Media(format!(
                "AudioDeviceCreateIOProcID 失败：OSStatus={create_io_st}"
            )));
        }

        let start_st = unsafe { audio_device_start(aggregate_device_id, io_proc_id) };
        if start_st != 0 {
            unsafe {
                let _ = audio_device_destroy_io_proc_id(aggregate_device_id, io_proc_id);
                dispatch_release(semaphore);
                let _ = audio_hardware_destroy_aggregate_device(aggregate_device_id);
                let _ = (tap_api.destroy)(tap_object_id);
            }
            return Err(AppError::PermissionDenied(format!(
                "启动 CoreAudio Process Tap 失败（OSStatus={start_st}），请检查系统音频录制权限"
            )));
        }

        info!(
            device_sample_rate,
            device_channels,
            tap_object_id,
            aggregate_device_id,
            "macOS CoreAudio Process Tap 实时系统音频采集已启动"
        );

        Ok(Self {
            tap_api,
            tap_object_id,
            aggregate_device_id,
            io_proc_id,
            callback_ctx,
            ring_consumer,
            resampler,
            encoder,
            seq: AtomicU32::new(1),
            sample_clock: SampleClockTimestamp::new(
                now_unix_micros(),
                STREAM_AUDIO_SAMPLE_RATE,
            ),
            discontinuity_events: 0,
            drain_scratch,
            resampled_scratch,
            pending,
            payload_scratch,
        })
    }

    /// 返回采集期间检测到的环形缓冲溢出/缓冲格式不连续事件计数。
    pub const fn discontinuity_events(&self) -> u64 {
        self.discontinuity_events
    }

    /// 将无锁环形缓冲中可用样本批量取出并有状态重采样至 48kHz 双声道暂存队列；
    /// 检测到溢出或非法缓冲导致的不连续时重置重采样器与暂存队列并重新锚定单调采样时钟，绝不拼接破碎音频。
    fn drain_ring_into_pending(&mut self) {
        let callback_discontinuity = self
            .callback_ctx
            .discontinuity
            .swap(false, Ordering::AcqRel);
        let dropped_samples = self.ring_consumer.take_dropped_samples();
        if callback_discontinuity || dropped_samples > 0 {
            self.discontinuity_events = self.discontinuity_events.saturating_add(1);
            self.resampler.reset();
            self.pending.clear();
            self.sample_clock.resync(now_unix_micros());
        }
        self.drain_scratch.clear();
        // 按完整交错帧批量出队：避免多声道下 4096 样本切分产生半帧，
        // 导致重采样器在 chunk 边界丢尾或声道错位。
        let channels = self.callback_ctx.expected_channels.max(1);
        let max_samples = (4096 / channels * channels).max(channels);
        let popped = self
            .ring_consumer
            .pop_into(&mut self.drain_scratch, max_samples);
        if popped == 0 {
            return;
        }
        self.resampler
            .process(&self.drain_scratch, &mut self.resampled_scratch);
        self.pending.extend_from_slice(&self.resampled_scratch);
    }
}

impl Drop for MacCoreAudioTapCapturer {
    fn drop(&mut self) {
        // 严格按创建逆序销毁，确保 IOProc 完全停止后再释放 `callback_ctx`。
        unsafe {
            if !self.io_proc_id.is_null() && self.aggregate_device_id != K_AUDIO_OBJECT_UNKNOWN
            {
                let _ = audio_device_stop(self.aggregate_device_id, self.io_proc_id);
                let _ =
                    audio_device_destroy_io_proc_id(self.aggregate_device_id, self.io_proc_id);
                self.io_proc_id = ptr::null_mut();
            }
            if self.aggregate_device_id != K_AUDIO_OBJECT_UNKNOWN {
                let _ = audio_hardware_destroy_aggregate_device(self.aggregate_device_id);
                self.aggregate_device_id = K_AUDIO_OBJECT_UNKNOWN;
            }
            if self.tap_object_id != K_AUDIO_OBJECT_UNKNOWN {
                let _ = (self.tap_api.destroy)(self.tap_object_id);
                self.tap_object_id = K_AUDIO_OBJECT_UNKNOWN;
            }
            if !self.callback_ctx.semaphore.is_null() {
                dispatch_semaphore_signal(self.callback_ctx.semaphore);
                dispatch_release(self.callback_ctx.semaphore);
                self.callback_ctx.semaphore = ptr::null_mut();
            }
        }
    }
}

impl AudioCapturer for MacCoreAudioTapCapturer {
    fn sample_rate(&self) -> u32 {
        STREAM_AUDIO_SAMPLE_RATE
    }

    fn channels(&self) -> u8 {
        STREAM_AUDIO_CHANNELS
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
        let frame_samples = samples_per_frame(
            STREAM_AUDIO_SAMPLE_RATE,
            STREAM_AUDIO_CHANNELS,
            OPUS_AUDIO_FRAME_MS,
        );

        self.drain_ring_into_pending();
        if self.pending.len() < frame_samples && timeout_ms > 0 {
            // 先复位唤醒合并标志再复查环形缓冲，消除“检查空 -> 生产者写入并忽略发信号 -> 消费者挂起”的丢唤醒竞态。
            self.callback_ctx
                .wakeup_signaled
                .store(false, Ordering::Release);
            self.drain_ring_into_pending();
            if self.pending.len() < frame_samples {
                // SAFETY: 信号量在 `MacCoreAudioTapCapturer` 存活期间有效。
                unsafe {
                    let deadline = dispatch_time(
                        DISPATCH_TIME_NOW,
                        i64::from(timeout_ms).saturating_mul(NSEC_PER_MSEC),
                    );
                    dispatch_semaphore_wait(self.callback_ctx.semaphore, deadline);
                }
                self.callback_ctx
                    .wakeup_signaled
                    .store(false, Ordering::Release);
                self.drain_ring_into_pending();
            }
        }

        if self.pending.len() < frame_samples {
            return Ok(None);
        }

        self.encoder
            .encode_10ms_frame(&self.pending[..frame_samples], &mut self.payload_scratch)?;
        self.pending.drain(..frame_samples);
        let timestamp_us = self
            .sample_clock
            .next_timestamp(OPUS_FRAME_SAMPLES_PER_CHANNEL as u64);
        Ok(Some(AudioFrame {
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            timestamp_us,
            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
            frame_ms: OPUS_AUDIO_FRAME_MS,
            payload: self.payload_scratch.clone(),
        }))
    }
}

/// CoreAudio 实时 IOProc 回调：零锁、零堆分配、零 ObjC 调用；
/// 同时兼容交错单缓冲（`number_buffers == 1`）与非交错多缓冲（`number_buffers >= 2`）平面浮点 PCM。
unsafe extern "C" fn coreaudio_tap_io_proc(
    _device: AudioObjectId,
    _now: *const c_void,
    input_data: *const AudioBufferList,
    _input_time: *const c_void,
    _output_data: *mut AudioBufferList,
    _output_time: *const c_void,
    client_data: *mut c_void,
) -> OsStatus {
    if client_data.is_null() {
        return 0;
    }
    // SAFETY: `client_data` 指向 `TapCallbackContext`，生命周期严格长于 IOProc 运行期；
    // 使用共享引用 `&TapCallbackContext` 避免与消费端并发读取原子字段形成 `&mut` 别名 UB。
    let ctx = unsafe { &*client_data.cast::<TapCallbackContext>() };
    // SAFETY: CoreAudio IOProc 严格串行回调，`producer` 仅在本函数内独占访问。
    let producer = unsafe { &mut *ctx.producer.get() };
    if !input_data.is_null() {
        // 直接从原始分配指针读取头部，并用同一起始指针加字段偏移取得柔性数组成员，
        // 不经过 `&list.buffers[0]`，避免严格 provenance 下越界引用。
        let num_buffers =
            unsafe { std::ptr::addr_of!((*input_data).number_buffers).read() } as usize;
        if num_buffers == 0 || num_buffers > MAC_MAX_TAP_CHANNELS {
            ctx.discontinuity.store(true, Ordering::Release);
        } else {
            // 先在栈上提取每个 AudioBuffer 的声道数与字节大小并严格校验：
            // 缺声道、空指针、半帧字节或平面帧数不一致都拒绝，绝不静默压缩声道或截断。
            let mut descs = [MacAudioBufferDescriptor {
                number_channels: 0,
                data_byte_size: 0,
                is_null: true,
            }; MAC_MAX_TAP_CHANNELS];
            let mut ptrs: [*const f32; MAC_MAX_TAP_CHANNELS] =
                [ptr::null(); MAC_MAX_TAP_CHANNELS];
            let buf_ptr = unsafe {
                input_data
                    .cast::<u8>()
                    .add(std::mem::offset_of!(AudioBufferList, buffers))
                    .cast::<AudioBuffer>()
            };
            for idx in 0..num_buffers {
                let buf = unsafe { buf_ptr.add(idx).read() };
                descs[idx] = MacAudioBufferDescriptor {
                    number_channels: buf.number_channels,
                    data_byte_size: buf.data_byte_size,
                    is_null: buf.data.is_null(),
                };
                ptrs[idx] = buf.data.cast::<f32>();
            }
            match validate_audio_buffer_list(&descs[..num_buffers], ctx.expected_channels) {
                Ok(MacAudioBufferLayout::Interleaved { frames }) => {
                    let count = frames * ctx.expected_channels;
                    // SAFETY: 校验已确认指针非空且 data_byte_size 精确覆盖 frames × channels × 4 字节。
                    let slice = unsafe { std::slice::from_raw_parts(ptrs[0], count) };
                    let written = producer.push_slice_frames(slice, ctx.expected_channels);
                    if written != count {
                        ctx.discontinuity.store(true, Ordering::Release);
                    }
                }
                Ok(MacAudioBufferLayout::Planar { frames }) => {
                    let mut planes: [&[f32]; MAC_MAX_TAP_CHANNELS] =
                        [&[]; MAC_MAX_TAP_CHANNELS];
                    for idx in 0..num_buffers {
                        // SAFETY: 校验已确认每个平面缓冲均为单声道、非空且帧数一致。
                        planes[idx] = unsafe { std::slice::from_raw_parts(ptrs[idx], frames) };
                    }
                    let written = push_planar_audio_to_ring(producer, &planes[..num_buffers]);
                    let expected = frames * ctx.expected_channels;
                    if written != expected {
                        ctx.discontinuity.store(true, Ordering::Release);
                    }
                }
                Err(_) => {
                    ctx.discontinuity.store(true, Ordering::Release);
                }
            }
        }
    }
    if !ctx.semaphore.is_null()
        && ctx
            .wakeup_signaled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        unsafe {
            dispatch_semaphore_signal(ctx.semaphore);
        }
    }
    0
}


/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
