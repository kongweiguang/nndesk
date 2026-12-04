//! Windows 纯显存（VRAM）零拷贝被控端媒体管线运行器：
//! 共享同一 `ID3D11Device` 串联 `DxgiScreenCapturer::capture_gpu_frame` → GPU 色彩转换（`D3D11VideoProcessor` / HLSL AYUV 着色器）
//! → `MfHardwareEncoder` 或 `NvencNativeEncoder`，全程免除 CPU 像素读回；仅在编码器设备指针
//! 实际变化时重绑采集器（纯改码率零抖动），跨适配器或驱动异常时自动无缝回退。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError,
    ports::media::{
        CursorInfo, EncodedFrame, EncodedPacketMeta, EncoderConfig, ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use tracing::{debug, warn};
use windows::{
    Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D},
    core::Interface,
};

use crate::{
    capture::{win_dxgi::DxgiScreenCapturer, win_dxgi_gpu::GpuCaptureOutcome},
    codec::{win_mf_enc::MfHardwareEncoder, win_nvenc_native::NvencNativeEncoder},
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        elevate_current_thread_priority,
        host_runner::{
            EncoderPipelineShape, HostMediaConfig, HostMediaRunner, HostPipelineCommand,
            STILL_FRAME_REFINEMENT_COUNT, STILL_FRAME_REFINEMENT_INTERVAL,
            STILL_REFINEMENT_CONVERGED_BYTES, SharedHostCounters, sleep_for_frame_pacing,
            target_frame_interval,
        },
    },
};

/// 内部统一封装支持 `ID3D11Texture2D` 显存零拷贝输入的 Windows 硬件编码后端。
enum VramEncoderBackend {
    Mf(Box<MfHardwareEncoder>),
    NativeNvenc(Box<NvencNativeEncoder>),
}

impl VramEncoderBackend {
    /// 返回编码标准类型。
    fn kind(&self) -> VideoCodecKind {
        match self {
            Self::Mf(e) => e.kind(),
            Self::NativeNvenc(e) => e.kind(),
        }
    }

    /// 返回当前绑定的 `ID3D11Device`（供同设备 DXGI 采集共享零拷贝）。
    fn d3d11_device(&self) -> Option<&ID3D11Device> {
        match self {
            Self::Mf(e) => e.d3d11_device(),
            Self::NativeNvenc(e) => Some(e.d3d11_device()),
        }
    }

    /// 标记下一帧强制输出 IDR。
    fn request_keyframe(&mut self) {
        match self {
            Self::Mf(e) => e.request_keyframe(),
            Self::NativeNvenc(e) => e.request_keyframe(),
        }
    }

    /// 热重配码率、分辨率或色度/色深参数。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        match self {
            Self::Mf(e) => e.reconfigure(cfg),
            Self::NativeNvenc(e) => e.reconfigure(cfg),
        }
    }

    /// 直接编码 GPU `ID3D11Texture2D` 纹理。
    fn encode_d3d11_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        capture_timestamp_us: u64,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        match self {
            Self::Mf(e) => e.encode_d3d11_texture(texture, capture_timestamp_us, out),
            Self::NativeNvenc(e) => e.encode_d3d11_texture(texture, capture_timestamp_us, out),
        }
    }
}

impl HostMediaRunner {
    /// 启动基于 Media Foundation 硬件 MFT 的 Windows 纯显存（VRAM）零拷贝采集 + 硬编管线运行器。
    pub fn spawn_vram_zero_copy(
        encoder: MfHardwareEncoder,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        spawn_vram_runner_with_backend(
            VramEncoderBackend::Mf(Box::new(encoder)),
            config,
            fallback_pool,
        )
    }

    /// 启动基于原生 NVIDIA NVENC DirectX 11 的纯显存（VRAM）零拷贝采集 + 硬编管线运行器，
    /// 端到端解锁真 4:4:4（HLSL AYUV 着色器）与 10-bit HDR（P010）零 CPU 读回推流。
    pub fn spawn_native_nvenc_zero_copy(
        encoder: NvencNativeEncoder,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        spawn_vram_runner_with_backend(
            VramEncoderBackend::NativeNvenc(Box::new(encoder)),
            config,
            fallback_pool,
        )
    }
}

/// 统一构建共享 `ID3D11Device` 采集器与高优先级 VRAM 零拷贝被控端媒体线程。
fn spawn_vram_runner_with_backend(
    encoder: VramEncoderBackend,
    config: HostMediaConfig,
    fallback_pool: FrameBufferPool,
) -> Result<HostMediaRunner, AppError> {
    let shared_dev = encoder.d3d11_device().cloned();
    let capturer = DxgiScreenCapturer::new_with_device(
        Some(config.initial_display_id),
        fallback_pool,
        shared_dev,
    )?;
    let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
    let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
    let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let counters = Arc::new(SharedHostCounters::new(config.initial_frame_seq));

    let stop_for_thread = Arc::clone(&stop_flag);
    let counters_for_thread = Arc::clone(&counters);

    let join_handle = thread::Builder::new()
        .name("nndesk-host-vram".to_owned())
        .spawn(move || {
            elevate_current_thread_priority();
            run_vram_host_loop(VramHostLoopContext {
                capturer,
                encoder,
                config,
                cmd_rx,
                encoded_tx,
                cursor_tx,
                stop_flag: stop_for_thread,
                counters: counters_for_thread,
            });
        })
        .map_err(|err| AppError::Media(format!("启动 VRAM 零拷贝被控端线程失败：{err}")))?;

    Ok(HostMediaRunner::from_worker_parts(
        cmd_tx,
        encoded_rx,
        cursor_rx,
        stop_flag,
        counters,
        join_handle,
    ))
}

/// Windows VRAM 零拷贝媒体线程运行上下文。
struct VramHostLoopContext {
    capturer: DxgiScreenCapturer,
    encoder: VramEncoderBackend,
    config: HostMediaConfig,
    cmd_rx: Receiver<HostPipelineCommand>,
    encoded_tx: Sender<EncodedFrame>,
    cursor_tx: Sender<CursorInfo>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedHostCounters>,
}

/// 缓存最近一帧已拷贝至自有显存的画面信息，供画面静止后触发无闪烁画质收敛。
struct StillFrameCache {
    texture: ID3D11Texture2D,
    display_id: u16,
    capture_timestamp_us: u64,
}

/// VRAM 主循环跨帧可变状态，聚合帧序、节拍、静帧画质收敛与编码暂存缓冲，避免长参数列表。
struct VramLoopState {
    capturer: DxgiScreenCapturer,
    encoder: VramEncoderBackend,
    encoded_tx: Sender<EncodedFrame>,
    counters: Arc<SharedHostCounters>,
    frame_seq: u64,
    encoded_scratch: Vec<u8>,
    cursor_tracker: CursorStateTracker,
    frame_interval: Duration,
    last_pipeline_shape: Option<EncoderPipelineShape>,
    still_cache: Option<StillFrameCache>,
    still_refinements_left: u8,
    pending_idr_reencode: bool,
    idr_reencode_non_keyframe_attempts: u8,
    last_encoded_at: Instant,
}

impl VramLoopState {
    /// 清空静帧细化缓存（切屏、丢失桌面或底层 D3D11 设备变更时必须立即调用）。
    fn clear_still_cache(&mut self) {
        self.still_cache = None;
        self.still_refinements_left = 0;
    }

    /// 编码单张 GPU 显存纹理并投递至发送通道；返回 `(channel_disconnected, encoder_device_changed)`。
    fn encode_and_dispatch(
        &mut self,
        texture: &ID3D11Texture2D,
        display_id: u16,
        capture_timestamp_us: u64,
    ) -> (bool, bool) {
        let prev_dev_raw = device_raw_addr(self.encoder.d3d11_device());
        let encode_res = self.encoder.encode_d3d11_texture(
            texture,
            capture_timestamp_us,
            &mut self.encoded_scratch,
        );
        let device_changed = device_raw_addr(self.encoder.d3d11_device()) != prev_dev_raw;
        // 若桌面分辨率变更导致内部重建编码器并更换了 D3D11 设备，立即安全重绑采集器以保持纯 VRAM 零拷贝。
        sync_capturer_device_if_changed(&mut self.capturer, &self.encoder, prev_dev_raw);

        match encode_res {
            Ok(meta) if !self.encoded_scratch.is_empty() => {
                let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
                if meta.is_keyframe {
                    flags = flags.with(FrameFlags::KEY_FRAME);
                    self.counters.keyframes.fetch_add(1, Ordering::Relaxed);
                }
                if meta.is_hdr10 {
                    flags = flags.with(FrameFlags::HDR10);
                }
                if meta.is_chroma_444 {
                    flags = flags.with(FrameFlags::CHROMA_444);
                }
                let payload = self.encoded_scratch.clone();
                let header = VideoFrameHeader::new(
                    self.frame_seq,
                    capture_timestamp_us,
                    display_id,
                    WireVideoCodec::from_domain(self.encoder.kind()),
                    flags,
                    payload.len() as u32,
                );
                self.frame_seq = self.frame_seq.saturating_add(1);
                self.counters
                    .next_frame_seq
                    .store(self.frame_seq, Ordering::Release);
                self.counters
                    .last_encode_time_us
                    .store(meta.encode_time_us, Ordering::Relaxed);
                self.counters.encoded_frames.fetch_add(1, Ordering::Relaxed);

                match self.encoded_tx.try_send(EncodedFrame { header, payload }) {
                    Ok(()) => {
                        if meta.is_keyframe {
                            self.pending_idr_reencode = false;
                            self.idr_reencode_non_keyframe_attempts = 0;
                        } else if self.pending_idr_reencode {
                            self.idr_reencode_non_keyframe_attempts =
                                self.idr_reencode_non_keyframe_attempts.saturating_add(1);
                            if self.idr_reencode_non_keyframe_attempts >= 3 {
                                self.pending_idr_reencode = false;
                                self.idr_reencode_non_keyframe_attempts = 0;
                            }
                        }
                        (false, device_changed)
                    }
                    Err(TrySendError::Full(_)) => {
                        self.counters
                            .dropped_encoded_packets
                            .fetch_add(1, Ordering::Relaxed);
                        self.encoder.request_keyframe();
                        self.pending_idr_reencode = true;
                        self.idr_reencode_non_keyframe_attempts = 0;
                        (false, device_changed)
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        debug!("VRAM 零拷贝编码输出通道已关闭，主动结束媒体线程");
                        (true, device_changed)
                    }
                }
            }
            Ok(_) => (false, device_changed),
            Err(err) => {
                warn!("VRAM 零拷贝单帧编码失败：{err}");
                self.encoder.request_keyframe();
                self.pending_idr_reencode = true;
                self.idr_reencode_non_keyframe_attempts = 0;
                (false, device_changed)
            }
        }
    }

    /// 排空 VRAM 运行器控制指令；仅当编码器重建实际更换了 `ID3D11Device` 时才重绑采集器，
    /// 纯改码率/帧率热重配零重建采集会话、不强插多余 IDR。
    fn drain_commands(&mut self, cmd_rx: &Receiver<HostPipelineCommand>) -> bool {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HostPipelineCommand::RequestIdr => {
                    self.encoder.request_keyframe();
                    self.pending_idr_reencode = true;
                    self.idr_reencode_non_keyframe_attempts = 0;
                }
                HostPipelineCommand::Reconfigure(cfg) => {
                    self.frame_interval = target_frame_interval(cfg.target_fps);
                    let next_shape = EncoderPipelineShape::from_config(&cfg);
                    let shape_changed = self
                        .last_pipeline_shape
                        .is_some_and(|prev| prev != next_shape);
                    self.last_pipeline_shape = Some(next_shape);
                    let prev_dev_raw = device_raw_addr(self.encoder.d3d11_device());
                    let mut device_changed = false;
                    if let Err(err) = self.encoder.reconfigure(&cfg) {
                        warn!("VRAM 编码器热重配失败：{err}");
                    } else {
                        device_changed =
                            device_raw_addr(self.encoder.d3d11_device()) != prev_dev_raw;
                        sync_capturer_device_if_changed(
                            &mut self.capturer,
                            &self.encoder,
                            prev_dev_raw,
                        );
                    }
                    if device_changed {
                        self.clear_still_cache();
                    }
                    // 仅当结构签名变化或底层 D3D11 设备重建时补发 IDR；ABR 纯调码率/帧率保持平滑 P 帧。
                    if shape_changed || device_changed {
                        self.encoder.request_keyframe();
                        self.pending_idr_reencode = true;
                        self.idr_reencode_non_keyframe_attempts = 0;
                    }
                }
                HostPipelineCommand::SwitchDisplay(display_id) => {
                    if let Err(err) = self.capturer.select_display(display_id) {
                        warn!("VRAM 采集切换显示器 #{display_id} 失败：{err}");
                    } else {
                        self.clear_still_cache();
                        self.pending_idr_reencode = false;
                        self.idr_reencode_non_keyframe_attempts = 0;
                        self.cursor_tracker.reset();
                        self.encoder.request_keyframe();
                    }
                }
                HostPipelineCommand::Stop => return true,
            }
        }
        false
    }
}

/// 纯显存零拷贝被控端主循环：指令处理 → DXGI GPU 抓取 → `encode_d3d11_texture` → 通道投递。
fn run_vram_host_loop(ctx: VramHostLoopContext) {
    let VramHostLoopContext {
        capturer,
        encoder,
        config,
        cmd_rx,
        encoded_tx,
        cursor_tx,
        stop_flag,
        counters,
    } = ctx;
    let initial_seq = config.initial_frame_seq.max(1);
    let mut state = VramLoopState {
        capturer,
        encoder,
        encoded_tx,
        counters,
        frame_seq: initial_seq,
        encoded_scratch: Vec::with_capacity(256 * 1024),
        cursor_tracker: CursorStateTracker::new(),
        frame_interval: target_frame_interval(config.target_fps),
        last_pipeline_shape: None,
        still_cache: None,
        still_refinements_left: 0,
        pending_idr_reencode: false,
        idr_reencode_non_keyframe_attempts: 0,
        last_encoded_at: Instant::now(),
    };

    while !stop_flag.load(Ordering::Acquire) {
        if state.drain_commands(&cmd_rx) {
            break;
        }

        let tick_start = Instant::now();
        match state.capturer.capture_gpu_frame(config.capture_timeout_ms) {
            Ok(GpuCaptureOutcome::Unchanged) => {
                state
                    .counters
                    .unchanged_polls
                    .fetch_add(1, Ordering::Relaxed);
                // 静止画面上仅光标移动或形状变更时仍即时推送光标增量，避免光标冻结。
                if let Some(cursor) = state.capturer.take_pending_cursor()
                    && let Some(delta) = state.cursor_tracker.filter_delta(cursor)
                {
                    let _ = cursor_tx.try_send(delta);
                }
                // 静止桌面收到 RequestIdr 时直接重编缓存显存纹理为 IDR，根治静帧永久卡顿/黑屏。
                if state.pending_idr_reencode
                    && let Some(cached) = state.still_cache.as_ref()
                {
                    let texture = cached.texture.clone();
                    let display_id = cached.display_id;
                    let ts = cached.capture_timestamp_us;
                    state.encoder.request_keyframe();
                    let (disconnected, device_changed) =
                        state.encode_and_dispatch(&texture, display_id, ts);
                    state.last_encoded_at = Instant::now();
                    if device_changed {
                        state.clear_still_cache();
                    }
                    if disconnected {
                        break;
                    }
                } else if state.still_refinements_left > 0
                    && state.last_encoded_at.elapsed() >= STILL_FRAME_REFINEMENT_INTERVAL
                    && let Some(cached) = state.still_cache.as_ref()
                {
                    // 画面刚停止变化时，补编最多 6 帧静止细化 P 帧把运动末帧残留模糊洗清；
                    // 当编码残差字节已收敛至 <= 2 KiB 时立即提前停帧恢复 0fps 静默。
                    let texture = cached.texture.clone();
                    let display_id = cached.display_id;
                    let ts = cached.capture_timestamp_us;
                    let (disconnected, device_changed) =
                        state.encode_and_dispatch(&texture, display_id, ts);
                    let refined_bytes = state.encoded_scratch.len();
                    state.last_encoded_at = Instant::now();
                    if refined_bytes <= STILL_REFINEMENT_CONVERGED_BYTES {
                        state.still_refinements_left = 0;
                    } else {
                        state.still_refinements_left =
                            state.still_refinements_left.saturating_sub(1);
                    }
                    if device_changed {
                        state.clear_still_cache();
                    }
                    if disconnected {
                        break;
                    }
                }
            }
            Ok(GpuCaptureOutcome::AccessLost) => {
                state
                    .counters
                    .access_lost_events
                    .fetch_add(1, Ordering::Relaxed);
                state.clear_still_cache();
                state.encoder.request_keyframe();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(GpuCaptureOutcome::Frame(frame)) => {
                if let Some(cursor) = frame.cursor.clone()
                    && let Some(delta) = state.cursor_tracker.filter_delta(cursor)
                {
                    let _ = cursor_tx.try_send(delta);
                }
                let (disconnected, device_changed) = state.encode_and_dispatch(
                    &frame.texture,
                    frame.display_id,
                    frame.capture_timestamp_us,
                );
                state.last_encoded_at = Instant::now();
                if device_changed {
                    state.clear_still_cache();
                } else {
                    state.still_cache = Some(StillFrameCache {
                        texture: frame.texture,
                        display_id: frame.display_id,
                        capture_timestamp_us: frame.capture_timestamp_us,
                    });
                    state.still_refinements_left = STILL_FRAME_REFINEMENT_COUNT;
                }
                if disconnected {
                    break;
                }

                sleep_for_frame_pacing(tick_start, state.frame_interval, &stop_flag, &cmd_rx);
            }
            Err(err) => {
                warn!("VRAM 零拷贝 DXGI 采集发生错误：{err}");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

/// 读取 `Option<&ID3D11Device>` 的原始 COM 接口地址用于判定设备实例是否发生替换。
fn device_raw_addr(device: Option<&ID3D11Device>) -> usize {
    device.map_or(0, |dev| dev.as_raw() as usize)
}

/// 仅当编码器底层 `ID3D11Device` 实际变更时先释放再重绑采集器共享设备，避免无谓重建或双会话并存。
fn sync_capturer_device_if_changed(
    capturer: &mut DxgiScreenCapturer,
    encoder: &VramEncoderBackend,
    prev_dev_raw: usize,
) {
    let current_dev_raw = device_raw_addr(encoder.d3d11_device());
    if current_dev_raw != prev_dev_raw
        && let Err(err) = capturer.rebind_shared_device(encoder.d3d11_device().cloned())
    {
        warn!("编码器设备变更后重绑 DXGI 共享设备失败（将自动回退 SIMD 路径）：{err}");
    }
}
