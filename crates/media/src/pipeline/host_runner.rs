//! 被控端专用高优先级媒体管线线程（`HostMediaRunner`）：
//! 驱动 `ScreenCapturer` → `VideoEncoder` → 有界 `crossbeam-channel` 零阻塞桥接异步发送层，
//! 支持静态画面 0fps 跳过、即时强制 IDR、热重配、切屏与按 `ShutdownDeadline` 优雅退出。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CursorInfo, EncodedFrame, EncoderConfig, ScreenCapturer, VideoEncoder,
    },
};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use tracing::{debug, warn};

use crate::{
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{elevate_current_thread_priority, join_with_deadline},
};

/// 被控端媒体管线启动参数。
#[derive(Clone, Debug)]
pub struct HostMediaConfig {
    pub initial_display_id: u16,
    pub target_fps: u16,
    pub capture_timeout_ms: u32,
    pub encoded_queue_depth: usize,
    pub cursor_queue_depth: usize,
    /// 首帧序号（默认 `1`）；热重建 `HostMediaRunner` 时延续旧实例的 `next_frame_seq()` 防止序号倒退。
    pub initial_frame_seq: u64,
}

impl Default for HostMediaConfig {
    fn default() -> Self {
        Self {
            initial_display_id: 0,
            target_fps: 60,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 16,
            initial_frame_seq: 1,
        }
    }
}

impl HostMediaConfig {
    /// 指定起始帧序号（下限钳制为 `1`），用于跨媒体运行器热重建保持单调递增序列号。
    pub fn with_initial_frame_seq(mut self, seq: u64) -> Self {
        self.initial_frame_seq = seq.max(1);
        self
    }
}

/// 异步控制层向被控端媒体线程下发的热更新指令。
#[derive(Clone, Debug)]
pub enum HostPipelineCommand {
    RequestIdr,
    Reconfigure(EncoderConfig),
    SwitchDisplay(u16),
    Stop,
}

/// 被控端媒体管线实时统计快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostMediaStats {
    pub encoded_frames: u64,
    pub keyframes: u64,
    pub unchanged_polls: u64,
    pub access_lost_events: u64,
    pub dropped_encoded_packets: u64,
    pub last_encode_time_us: u32,
}

pub(crate) struct SharedHostCounters {
    pub(crate) encoded_frames: AtomicU64,
    pub(crate) keyframes: AtomicU64,
    pub(crate) unchanged_polls: AtomicU64,
    pub(crate) access_lost_events: AtomicU64,
    pub(crate) dropped_encoded_packets: AtomicU64,
    pub(crate) last_encode_time_us: AtomicU32,
    pub(crate) next_frame_seq: AtomicU64,
}

impl SharedHostCounters {
    /// 创建初始化完成的原子计数器集合，并记录起始帧序号供热重建续接。
    pub(crate) fn new(initial_frame_seq: u64) -> Self {
        Self {
            encoded_frames: AtomicU64::new(0),
            keyframes: AtomicU64::new(0),
            unchanged_polls: AtomicU64::new(0),
            access_lost_events: AtomicU64::new(0),
            dropped_encoded_packets: AtomicU64::new(0),
            last_encode_time_us: AtomicU32::new(0),
            next_frame_seq: AtomicU64::new(initial_frame_seq.max(1)),
        }
    }

    /// 导出当前只读统计快照。
    fn snapshot(&self) -> HostMediaStats {
        HostMediaStats {
            encoded_frames: self.encoded_frames.load(Ordering::Relaxed),
            keyframes: self.keyframes.load(Ordering::Relaxed),
            unchanged_polls: self.unchanged_polls.load(Ordering::Relaxed),
            access_lost_events: self.access_lost_events.load(Ordering::Relaxed),
            dropped_encoded_packets: self.dropped_encoded_packets.load(Ordering::Relaxed),
            last_encode_time_us: self.last_encode_time_us.load(Ordering::Relaxed),
        }
    }
}

/// 被控端独立 OS 线程媒体管线运行器。
pub struct HostMediaRunner {
    cmd_tx: Sender<HostPipelineCommand>,
    encoded_rx: Receiver<EncodedFrame>,
    cursor_rx: Receiver<CursorInfo>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedHostCounters>,
    join_handle: Option<JoinHandle<()>>,
}

impl HostMediaRunner {
    /// 启动专用高优先级采集+编码 OS 线程，可选传入共享 `FrameBufferPool` 回收采集帧缓冲。
    pub fn spawn(
        capturer: Box<dyn ScreenCapturer>,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
        let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
        let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SharedHostCounters::new(config.initial_frame_seq));

        let stop_for_thread = Arc::clone(&stop_flag);
        let counters_for_thread = Arc::clone(&counters);

        let join_handle = thread::Builder::new()
            .name("nndesk-host-media".to_owned())
            .spawn(move || {
                elevate_current_thread_priority();
                let ctx = HostLoopContext {
                    capturer,
                    encoder,
                    config,
                    recycle_pool,
                    cmd_rx,
                    encoded_tx,
                    cursor_tx,
                    stop_flag: stop_for_thread,
                    counters: counters_for_thread,
                };
                run_host_loop(ctx);
            })
            .map_err(|err| AppError::Media(format!("启动被控端媒体线程失败：{err}")))?;

        Ok(Self {
            cmd_tx,
            encoded_rx,
            cursor_rx,
            stop_flag,
            counters,
            join_handle: Some(join_handle),
        })
    }

    /// 供平台专属显存零拷贝运行器构造 `HostMediaRunner` 实例。
    #[cfg(windows)]
    pub(crate) fn from_worker_parts(
        cmd_tx: Sender<HostPipelineCommand>,
        encoded_rx: Receiver<EncodedFrame>,
        cursor_rx: Receiver<CursorInfo>,
        stop_flag: Arc<AtomicBool>,
        counters: Arc<SharedHostCounters>,
        join_handle: JoinHandle<()>,
    ) -> Self {
        Self {
            cmd_tx,
            encoded_rx,
            cursor_rx,
            stop_flag,
            counters,
            join_handle: Some(join_handle),
        }
    }

    /// 返回零阻塞读取编码帧的 `crossbeam-channel` 接收端（可克隆交给异步发送桥接任务）。
    pub fn encoded_receiver(&self) -> &Receiver<EncodedFrame> {
        &self.encoded_rx
    }

    /// 返回去重后的光标增量事件接收端。
    pub fn cursor_receiver(&self) -> &Receiver<CursorInfo> {
        &self.cursor_rx
    }

    /// 非阻塞请求下一帧立即输出带 SPS/PPS 的 IDR 关键帧。
    pub fn request_idr(&self) {
        let _ = self.cmd_tx.try_send(HostPipelineCommand::RequestIdr);
    }

    /// 非阻塞热重配编码器码率、帧率或分辨率。
    pub fn reconfigure(&self, cfg: EncoderConfig) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::Reconfigure(cfg))
            .map_err(|err| AppError::Media(format!("下发编码器重配指令失败：{err}")))
    }

    /// 非阻塞切换目标采集显示器，并自动触发下一帧 IDR 同步。
    pub fn switch_display(&self, display_id: u16) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::SwitchDisplay(display_id))
            .map_err(|err| AppError::Media(format!("下发切屏指令失败：{err}")))
    }

    /// 返回当前管线统计快照。
    pub fn stats(&self) -> HostMediaStats {
        self.counters.snapshot()
    }

    /// 返回下一次待分配的单调递增帧序号，供运行器热重建时无断层续接帧序号。
    pub fn next_frame_seq(&self) -> u64 {
        self.counters.next_frame_seq.load(Ordering::Acquire).max(1)
    }

    /// 在给定 `ShutdownDeadline` 内优雅停止采集与编码线程并回收全部硬件资源。
    pub fn shutdown(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(HostPipelineCommand::Stop);
        join_with_deadline(&mut self.join_handle, deadline, "nndesk-host-media")
    }
}

impl Drop for HostMediaRunner {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(HostPipelineCommand::Stop);
        let _ = join_with_deadline(
            &mut self.join_handle,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            "nndesk-host-media",
        );
    }
}

/// 被控端媒体线程运行上下文，集中持有采集器、编码器与跨线程通信通道。
struct HostLoopContext {
    capturer: Box<dyn ScreenCapturer>,
    encoder: Box<dyn VideoEncoder>,
    config: HostMediaConfig,
    recycle_pool: Option<FrameBufferPool>,
    cmd_rx: Receiver<HostPipelineCommand>,
    encoded_tx: Sender<EncodedFrame>,
    cursor_tx: Sender<CursorInfo>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedHostCounters>,
}

/// 画面从动态转为静止后自动补编的最大细化 P 帧数量：
/// 允许最多 6 轮细化彻底洗清中/低码率运动末帧的残留模糊，并结合残差字节收敛检测提前归零停帧。
pub(crate) const STILL_FRAME_REFINEMENT_COUNT: u8 = 6;
/// 静帧细化补帧的最小时间间隔（45ms），加速文字锐度收敛而不造成队列积压。
pub(crate) const STILL_FRAME_REFINEMENT_INTERVAL: Duration = Duration::from_millis(45);
/// 静帧细化提前收敛门槛（字节）：当细化 P 帧载荷已缩减至 <= 2 KiB 时表明画面残差已充分收敛，
/// 立即提前结束剩余细化恢复 0fps 静默，避免高码率局域网做多余空编。
pub(crate) const STILL_REFINEMENT_CONVERGED_BYTES: usize = 2_048;

/// 被控端媒体线程跨帧可变运行状态，聚合帧序、节拍、静帧画质收敛与编码暂存缓冲，避免长参数列表。
struct HostLoopState {
    capturer: Box<dyn ScreenCapturer>,
    encoder: Box<dyn VideoEncoder>,
    recycle_pool: Option<FrameBufferPool>,
    encoded_tx: Sender<EncodedFrame>,
    counters: Arc<SharedHostCounters>,
    active_display_id: u16,
    frame_seq: u64,
    encoded_scratch: Vec<u8>,
    cursor_tracker: CursorStateTracker,
    frame_interval: Duration,
    last_pipeline_shape: Option<EncoderPipelineShape>,
    still_frame: Option<nndesk_application::ports::media::CapturedFrame>,
    still_refinements_left: u8,
    pending_idr_reencode: bool,
    idr_reencode_non_keyframe_attempts: u8,
    last_encoded_at: Instant,
}

impl HostLoopState {
    /// 清空静帧细化缓存并将帧像素缓冲安全归还至 `FrameBufferPool`。
    fn clear_still_frame(&mut self) {
        if let Some(prev) = self.still_frame.take()
            && let Some(pool) = &self.recycle_pool
        {
            pool.recycle(prev.data);
        }
        self.still_refinements_left = 0;
    }

    /// 编码单帧并投递至输出通道；当下游通道已断开时返回 `true`。
    fn encode_and_dispatch(
        &mut self,
        frame: &nndesk_application::ports::media::CapturedFrame,
    ) -> bool {
        let encode_res = self.encoder.encode(frame, &mut self.encoded_scratch);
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
                    frame.capture_timestamp_us,
                    frame.display_id,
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
                        false
                    }
                    Err(TrySendError::Full(_)) => {
                        self.counters
                            .dropped_encoded_packets
                            .fetch_add(1, Ordering::Relaxed);
                        self.encoder.request_keyframe();
                        self.pending_idr_reencode = true;
                        self.idr_reencode_non_keyframe_attempts = 0;
                        false
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        debug!("被控端编码输出通道已关闭，主动结束媒体线程");
                        true
                    }
                }
            }
            Ok(_) => false,
            Err(err) => {
                warn!("被控端单帧编码失败：{err}");
                self.encoder.request_keyframe();
                self.pending_idr_reencode = true;
                self.idr_reencode_non_keyframe_attempts = 0;
                false
            }
        }
    }

    /// 非阻塞排空所有待处理控制指令；若收到 `Stop` 返回 `true`。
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
                    if let Err(err) = self.encoder.reconfigure(&cfg) {
                        warn!("热重配编码器失败：{err}");
                    }
                    // 仅当分辨率/色度/位深变化时才补发 IDR；ABR 纯调码率与帧率不强插关键帧。
                    if shape_changed {
                        self.encoder.request_keyframe();
                        self.pending_idr_reencode = true;
                        self.idr_reencode_non_keyframe_attempts = 0;
                    }
                }
                HostPipelineCommand::SwitchDisplay(display_id) => {
                    if let Err(err) = self.capturer.select_display(display_id) {
                        warn!("切换采集显示器 #{display_id} 失败：{err}");
                    } else {
                        self.active_display_id = display_id;
                        self.clear_still_frame();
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

/// 被控端媒体专用线程主循环：处理控制指令 → 采集画面 → 编码输出 → 静帧画质收敛与帧内存回收。
fn run_host_loop(ctx: HostLoopContext) {
    let HostLoopContext {
        capturer,
        encoder,
        config,
        recycle_pool,
        cmd_rx,
        encoded_tx,
        cursor_tx,
        stop_flag,
        counters,
    } = ctx;
    let initial_seq = config.initial_frame_seq.max(1);
    let mut state = HostLoopState {
        capturer,
        encoder,
        recycle_pool,
        encoded_tx,
        counters,
        active_display_id: config.initial_display_id,
        frame_seq: initial_seq,
        encoded_scratch: Vec::with_capacity(256 * 1024),
        cursor_tracker: CursorStateTracker::new(),
        frame_interval: target_frame_interval(config.target_fps),
        last_pipeline_shape: None,
        still_frame: None,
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
        match state.capturer.capture_next(config.capture_timeout_ms) {
            Ok(CaptureOutcome::Unchanged) => {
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
                // 静止画面收到 RequestIdr（如主控端丢包/解码错误请求关键帧）时，
                // 立即复用缓存的最近一帧重编 IDR 关键帧，根治静帧场景永久黑屏/卡死。
                if state.pending_idr_reencode
                    && let Some(cached) = state.still_frame.take()
                {
                    state.encoder.request_keyframe();
                    let disconnected = state.encode_and_dispatch(&cached);
                    state.last_encoded_at = Instant::now();
                    if !disconnected {
                        state.still_frame = Some(cached);
                    } else if let Some(pool) = &state.recycle_pool {
                        pool.recycle(cached.data);
                    }
                    if disconnected {
                        break;
                    }
                } else if state.still_refinements_left > 0
                    && state.last_encoded_at.elapsed() >= STILL_FRAME_REFINEMENT_INTERVAL
                    && let Some(cached) = state.still_frame.take()
                {
                    let disconnected = state.encode_and_dispatch(&cached);
                    let refined_bytes = state.encoded_scratch.len();
                    state.last_encoded_at = Instant::now();
                    if refined_bytes <= STILL_REFINEMENT_CONVERGED_BYTES {
                        // 细化帧体积已极小（画面与编码参考帧完全一致），立即结束细化恢复 0fps 静默。
                        state.still_refinements_left = 0;
                    } else {
                        state.still_refinements_left =
                            state.still_refinements_left.saturating_sub(1);
                    }
                    // 保留最近一帧静帧缓冲以响应后续静止桌面上的 RequestIdr，直至新帧/切屏/退出再回收。
                    if !disconnected {
                        state.still_frame = Some(cached);
                    } else if let Some(pool) = &state.recycle_pool {
                        pool.recycle(cached.data);
                    }
                    if disconnected {
                        break;
                    }
                }
            }
            Ok(CaptureOutcome::AccessLost) => {
                state
                    .counters
                    .access_lost_events
                    .fetch_add(1, Ordering::Relaxed);
                state.clear_still_frame();
                state.encoder.request_keyframe();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(CaptureOutcome::Frame(frame)) => {
                if let Some(cursor) = frame.cursor.clone()
                    && let Some(delta) = state.cursor_tracker.filter_delta(cursor)
                {
                    let _ = cursor_tx.try_send(delta);
                }
                let disconnected = state.encode_and_dispatch(&frame);
                state.last_encoded_at = Instant::now();
                state.clear_still_frame();
                if !disconnected {
                    state.still_frame = Some(frame);
                    state.still_refinements_left = STILL_FRAME_REFINEMENT_COUNT;
                } else {
                    if let Some(pool) = &state.recycle_pool {
                        pool.recycle(frame.data);
                    }
                    break;
                }

                sleep_for_frame_pacing(tick_start, state.frame_interval, &stop_flag, &cmd_rx);
            }
            Err(err) => {
                warn!("被控端采集发生错误：{err}");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    state.clear_still_frame();
    let _ = state.active_display_id;
}

/// 编码管线结构签名（分辨率/色度/位深）：仅当该签名变化时热重配才需刷新 IDR，
/// 纯 ABR 码率/帧率调节保持平滑连续 P 帧，避免每 250ms 触发超大关键帧风暴冲垮中继带宽。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EncoderPipelineShape {
    width: u32,
    height: u32,
    chroma: nndesk_domain::ChromaSubsampling,
    color_depth: nndesk_domain::ColorDepth,
}

impl EncoderPipelineShape {
    /// 从 `EncoderConfig` 提取影响编码器会话重建的结构签名。
    pub(crate) fn from_config(cfg: &EncoderConfig) -> Self {
        Self {
            width: cfg.width,
            height: cfg.height,
            chroma: cfg.chroma,
            color_depth: cfg.color_depth,
        }
    }
}

/// 按目标帧间隔分片睡眠限速，确保 ABR 降至 30/20/15 fps 时真正按对应周期采集编码；
/// 以 4ms 短片循环同时监听 `stop_flag` 与控制指令通道，兼顾精准帧率节流与毫秒级退出/切屏响应。
pub(crate) fn sleep_for_frame_pacing(
    tick_start: Instant,
    frame_interval: Duration,
    stop_flag: &AtomicBool,
    cmd_rx: &Receiver<HostPipelineCommand>,
) {
    while !stop_flag.load(Ordering::Acquire) && cmd_rx.is_empty() {
        let elapsed = tick_start.elapsed();
        if elapsed >= frame_interval {
            break;
        }
        let step = (frame_interval - elapsed).min(Duration::from_millis(4));
        thread::sleep(step);
    }
}

/// 根据目标帧率计算期望帧间隔（限制在 1..=240 Hz 合法区间）。
pub(crate) fn target_frame_interval(target_fps: u16) -> Duration {
    let fps = u64::from(target_fps.clamp(1, 240));
    Duration::from_micros(1_000_000 / fps)
}
