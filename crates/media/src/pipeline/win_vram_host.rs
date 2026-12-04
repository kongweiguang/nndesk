//! Windows 纯显存（VRAM）零拷贝与跨 GPU LUID 自适应被控端媒体管线运行器：
//! 串联 `DxgiScreenCapturer::capture_gpu_frame` → GPU 色彩转换 → `MfHardwareEncoder` / `NvencNativeEncoder`，
//! 支持动转静 30fps QP 收敛、1~2fps `STILL_KEEPALIVE` 超低体积重复 P 帧保活及首帧 `WAIT_TIMEOUT` 初始快照 0ms IDR 保底。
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

use crossbeam_channel::{Receiver, Sender, bounded};
use nndesk_application::{
    AppError,
    ports::media::{
        CursorInfo, EncodedFrame, EncodedPacketMeta, EncoderConfig, ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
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
            sleep_for_frame_pacing, target_frame_interval,
        },
        still_keepalive::{
            PacketDispatchInput, PacketDispatchOutcome, SharedHostCounters, StillPacingTracker,
            UnchangedEncodeAction, dispatch_encoded_packet,
        },
    },
};

enum VramEncoderBackend {
    Mf(Box<MfHardwareEncoder>),
    NativeNvenc(Box<NvencNativeEncoder>),
}

impl VramEncoderBackend {
    fn kind(&self) -> VideoCodecKind {
        match self {
            Self::Mf(e) => e.kind(),
            Self::NativeNvenc(e) => e.kind(),
        }
    }

    fn d3d11_device(&self) -> Option<&ID3D11Device> {
        match self {
            Self::Mf(e) => e.d3d11_device(),
            Self::NativeNvenc(e) => Some(e.d3d11_device()),
        }
    }

    fn request_keyframe(&mut self) {
        match self {
            Self::Mf(e) => e.request_keyframe(),
            Self::NativeNvenc(e) => e.request_keyframe(),
        }
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        match self {
            Self::Mf(e) => e.reconfigure(cfg),
            Self::NativeNvenc(e) => e.reconfigure(cfg),
        }
    }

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

    /// 启动基于原生 NVIDIA NVENC DirectX 11 的纯显存（VRAM）零拷贝采集 + 硬编管线运行器。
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

    let stop_t = Arc::clone(&stop_flag);
    let cnt_t = Arc::clone(&counters);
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
                stop_flag: stop_t,
                counters: cnt_t,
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

struct StillFrameCache {
    texture: ID3D11Texture2D,
    display_id: u16,
}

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
    still_pacing: StillPacingTracker,
    pending_idr_reencode: bool,
    idr_reencode_non_keyframe_attempts: u8,
}

impl VramLoopState {
    fn clear_still_cache(&mut self) {
        self.still_cache = None;
        self.still_pacing.on_reset();
        self.counters.in_keepalive.store(false, Ordering::Release);
    }

    fn encode_and_dispatch(
        &mut self,
        texture: &ID3D11Texture2D,
        display_id: u16,
        capture_timestamp_us: u64,
        is_keepalive: bool,
    ) -> (bool, bool) {
        let prev_dev_raw = device_raw_addr(self.encoder.d3d11_device());
        let encode_res = self.encoder.encode_d3d11_texture(
            texture,
            capture_timestamp_us,
            &mut self.encoded_scratch,
        );
        let device_changed = device_raw_addr(self.encoder.d3d11_device()) != prev_dev_raw;
        sync_capturer_device_if_changed(&mut self.capturer, &self.encoder, prev_dev_raw);

        match encode_res {
            Ok(meta) if !self.encoded_scratch.is_empty() => {
                let outcome = dispatch_encoded_packet(
                    &mut self.frame_seq,
                    &mut self.pending_idr_reencode,
                    &mut self.idr_reencode_non_keyframe_attempts,
                    PacketDispatchInput {
                        codec: self.encoder.kind(),
                        display_id,
                        capture_timestamp_us,
                        meta,
                        is_keepalive,
                        payload: self.encoded_scratch.clone(),
                        encoded_tx: &self.encoded_tx,
                        counters: &self.counters,
                    },
                );
                match outcome {
                    PacketDispatchOutcome::Sent => (false, device_changed),
                    PacketDispatchOutcome::ChannelFullNeedsIdr => {
                        self.encoder.request_keyframe();
                        (false, device_changed)
                    }
                    PacketDispatchOutcome::Disconnected => {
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

    fn handle_unchanged_tick(&mut self, cursor_tx: &Sender<CursorInfo>) -> bool {
        let action = self.still_pacing.poll_unchanged_action(
            self.pending_idr_reencode,
            self.still_cache.is_some(),
            Instant::now(),
        );
        let disconnected = match action {
            UnchangedEncodeAction::IdleNoop => false,
            UnchangedEncodeAction::BootstrapInitialSnapshotIdr => {
                match self.capturer.capture_initial_gpu_snapshot() {
                    Ok(snapshot) => {
                        if let Some(cursor) = snapshot.cursor
                            && let Some(delta) = self.cursor_tracker.filter_delta(cursor)
                        {
                            let _ = cursor_tx.try_send(delta);
                        }
                        let ts = self
                            .still_pacing
                            .next_monotonic_timestamp_us(snapshot.capture_timestamp_us);
                        self.encoder.request_keyframe();
                        let (disc, dev_changed) = self.encode_and_dispatch(
                            &snapshot.texture,
                            snapshot.display_id,
                            ts,
                            false,
                        );
                        if dev_changed {
                            self.clear_still_cache();
                        } else {
                            self.still_cache = Some(StillFrameCache {
                                texture: snapshot.texture,
                                display_id: snapshot.display_id,
                            });
                            self.still_pacing
                                .complete_idr_dispatch(true, Instant::now());
                        }
                        disc
                    }
                    Err(err) => {
                        warn!("合成 DXGI 初始桌面 GPU 快照失败：{err}");
                        false
                    }
                }
            }
            UnchangedEncodeAction::ImmediateIdrFromCache => self.reencode_cached_vram(true, false),
            UnchangedEncodeAction::RefinementPFrame => self.reencode_cached_vram(false, false),
            UnchangedEncodeAction::KeepalivePFrame => self.reencode_cached_vram(false, true),
        };
        self.counters
            .in_keepalive
            .store(self.still_pacing.is_in_keepalive(), Ordering::Release);
        disconnected
    }

    fn reencode_cached_vram(&mut self, force_idr: bool, is_keepalive: bool) -> bool {
        let Some(cached) = self.still_cache.as_ref() else {
            return false;
        };
        let texture = cached.texture.clone();
        let display_id = cached.display_id;
        let ts = self.still_pacing.fresh_reencode_timestamp_us();
        if force_idr {
            self.encoder.request_keyframe();
        }
        let (disc, dev_changed) = self.encode_and_dispatch(&texture, display_id, ts, is_keepalive);
        let bytes = self.encoded_scratch.len();
        if dev_changed {
            self.clear_still_cache();
        } else {
            let now = Instant::now();
            if force_idr {
                self.still_pacing.complete_idr_dispatch(false, now);
            } else if is_keepalive {
                self.still_pacing.complete_keepalive(now);
            } else {
                self.still_pacing.complete_refinement(bytes, now);
            }
        }
        disc
    }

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
                        self.pending_idr_reencode = true;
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

fn run_vram_host_loop(ctx: VramHostLoopContext) {
    let mut state = VramLoopState {
        capturer: ctx.capturer,
        encoder: ctx.encoder,
        encoded_tx: ctx.encoded_tx,
        counters: ctx.counters,
        frame_seq: ctx.config.initial_frame_seq.max(1),
        encoded_scratch: Vec::with_capacity(256 * 1024),
        cursor_tracker: CursorStateTracker::new(),
        frame_interval: target_frame_interval(ctx.config.target_fps),
        last_pipeline_shape: None,
        still_cache: None,
        still_pacing: StillPacingTracker::new(ctx.config.keepalive_interval, Instant::now()),
        pending_idr_reencode: false,
        idr_reencode_non_keyframe_attempts: 0,
    };

    while !ctx.stop_flag.load(Ordering::Acquire) {
        if state.drain_commands(&ctx.cmd_rx) {
            break;
        }
        let tick_start = Instant::now();
        match state
            .capturer
            .capture_gpu_frame(ctx.config.capture_timeout_ms)
        {
            Ok(GpuCaptureOutcome::Unchanged) => {
                state
                    .counters
                    .unchanged_polls
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(cursor) = state.capturer.take_pending_cursor()
                    && let Some(delta) = state.cursor_tracker.filter_delta(cursor)
                {
                    let _ = ctx.cursor_tx.try_send(delta);
                }
                if state.handle_unchanged_tick(&ctx.cursor_tx) {
                    break;
                }
            }
            Ok(GpuCaptureOutcome::AccessLost) => {
                state
                    .counters
                    .access_lost_events
                    .fetch_add(1, Ordering::Relaxed);
                state.clear_still_cache();
                state.pending_idr_reencode = true;
                state.encoder.request_keyframe();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(GpuCaptureOutcome::Frame(frame)) => {
                if let Some(cursor) = frame.cursor.clone()
                    && let Some(delta) = state.cursor_tracker.filter_delta(cursor)
                {
                    let _ = ctx.cursor_tx.try_send(delta);
                }
                let ts = state
                    .still_pacing
                    .next_monotonic_timestamp_us(frame.capture_timestamp_us);
                let (disconnected, device_changed) =
                    state.encode_and_dispatch(&frame.texture, frame.display_id, ts, false);
                if device_changed {
                    state.clear_still_cache();
                } else {
                    state.still_cache = Some(StillFrameCache {
                        texture: frame.texture,
                        display_id: frame.display_id,
                    });
                    state.still_pacing.on_motion_frame(Instant::now());
                    state.counters.in_keepalive.store(false, Ordering::Release);
                }
                if disconnected {
                    break;
                }
                sleep_for_frame_pacing(
                    tick_start,
                    state.frame_interval,
                    &ctx.stop_flag,
                    &ctx.cmd_rx,
                );
            }
            Err(err) => {
                warn!("VRAM 零拷贝 DXGI 采集发生错误：{err}");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn sync_capturer_device_if_changed(
    capturer: &mut DxgiScreenCapturer,
    encoder: &VramEncoderBackend,
    prev_dev_raw: usize,
) {
    if device_raw_addr(encoder.d3d11_device()) != prev_dev_raw
        && let Err(err) = capturer.rebind_shared_device(encoder.d3d11_device().cloned())
    {
        warn!("编码器设备变更后重绑 DXGI 共享设备失败：{err}");
    }
}

fn device_raw_addr(device: Option<&ID3D11Device>) -> usize {
    device.map_or(0, |dev| dev.as_raw() as usize)
}
