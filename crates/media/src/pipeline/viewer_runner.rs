//! 主控端专用高优先级解码管线线程（`ViewerMediaRunner`）：
//! 通过有界 `crossbeam-channel` 零阻塞接收编码帧，驱动 `VideoDecoder` 写入深度=1 的 `AtomicLatestFrameSlot`；
//! 解码报错时立即触发 `on_idr_needed` 回调请求 IDR，连续解码失败 ≥3 次自动用缓存 `VPS/SPS/PPS` 参数集原地重建解码器，
//! 并同步记录单帧 `encode_time_us + decode_time_us` 供 HUD 显示真实 `ms frm.`。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{DecodedFrame, EncodedFrame, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec, compute_frame_delay_ms};
use tracing::{info, warn};

use crate::{
    codec::{DecoderFactory, annex_b::ParameterSetCache},
    frame_pool::{AtomicLatestFrameSlot, FrameBufferPool},
    pipeline::{elevate_current_thread_priority, join_with_deadline},
};

/// 连续解码报错触发解码器原地热重建的阈值（≥3 次）。
pub const DECODER_REBUILD_ERROR_THRESHOLD: u32 = 3;

/// 解码线程触发 `on_idr_needed` 回调的最小节流合并窗口（150ms），避免同一受损 GOP 制造重复 IDR 风暴。
const VIEWER_IDR_CALLBACK_COALESCE: Duration = Duration::from_millis(150);

/// 解码器需要远端立即补发 IDR 关键帧时的无耦合通知回调。
pub type ViewerIdrNeededCallback = Arc<dyn Fn() + Send + Sync>;

/// 解码器原地重建闭包签名：输入 `(codec, prefer_hardware)` 返回全新解码器实例。
pub type DecoderRebuilder =
    Box<dyn FnMut(VideoCodecKind, bool) -> Result<Box<dyn VideoDecoder>, AppError> + Send>;

/// 主控端解码线程输入指令枚举。
enum ViewerCommand {
    Packet(EncodedFrame),
    Flush,
    Stop,
}

/// 主控端解码管线运行统计快照（含单帧编码+解码微秒耗时，供 HUD 计算 `ms frm.`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewerMediaStats {
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub decoder_rebuilds: u64,
    pub dropped_input_packets: u64,
    pub overwritten_decoded_frames: u64,
    pub last_encode_time_us: u32,
    pub last_decode_time_us: u32,
}

impl ViewerMediaStats {
    /// 计算最近一帧端到端编码+解码处理耗时 `ms frm.`（毫秒）。
    pub fn frame_delay_ms(&self) -> f32 {
        compute_frame_delay_ms(self.last_encode_time_us, self.last_decode_time_us)
    }
}

struct SharedViewerCounters {
    decoded_frames: AtomicU64,
    decode_errors: AtomicU64,
    decoder_rebuilds: AtomicU64,
    dropped_input_packets: AtomicU64,
    overwritten_decoded_frames: AtomicU64,
    last_encode_time_us: AtomicU32,
    last_decode_time_us: AtomicU32,
}

impl SharedViewerCounters {
    fn new() -> Self {
        Self {
            decoded_frames: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            decoder_rebuilds: AtomicU64::new(0),
            dropped_input_packets: AtomicU64::new(0),
            overwritten_decoded_frames: AtomicU64::new(0),
            last_encode_time_us: AtomicU32::new(0),
            last_decode_time_us: AtomicU32::new(0),
        }
    }

    fn snapshot(&self) -> ViewerMediaStats {
        ViewerMediaStats {
            decoded_frames: self.decoded_frames.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            decoder_rebuilds: self.decoder_rebuilds.load(Ordering::Relaxed),
            dropped_input_packets: self.dropped_input_packets.load(Ordering::Relaxed),
            overwritten_decoded_frames: self.overwritten_decoded_frames.load(Ordering::Relaxed),
            last_encode_time_us: self.last_encode_time_us.load(Ordering::Relaxed),
            last_decode_time_us: self.last_decode_time_us.load(Ordering::Relaxed),
        }
    }
}

/// 主控端独立解码 OS 线程运行器。
pub struct ViewerMediaRunner {
    input_tx: Sender<ViewerCommand>,
    latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    needs_idr: Arc<AtomicBool>,
    on_idr_needed: Arc<Mutex<Option<ViewerIdrNeededCallback>>>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedViewerCounters>,
    join_handle: Option<JoinHandle<()>>,
}

impl ViewerMediaRunner {
    /// 启动高优先级解码 OS 线程；连续解码失败 ≥3 次时默认通过 `DecoderFactory::create` 原地热重建硬件/软件解码器。
    pub fn spawn(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_with_rebuilder(
            decoder,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| DecoderFactory::create(codec, prefer_hw).map(|(_, d)| d)),
        )
    }

    /// 启动带自定义原地重建工厂的高优先级解码线程（支持外置回归测试无硬件确定性注入故障与恢复校验）。
    pub fn spawn_with_rebuilder(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        let (input_tx, input_rx) = bounded::<ViewerCommand>(input_queue_depth.max(2));
        let latest_slot = Arc::new(AtomicLatestFrameSlot::<DecodedFrame>::new());
        let needs_idr = Arc::new(AtomicBool::new(false));
        let on_idr_needed = Arc::new(Mutex::new(None));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SharedViewerCounters::new());

        let ctx = ViewerLoopContext {
            decoder,
            rebuilder,
            input_rx,
            latest_slot: Arc::clone(&latest_slot),
            needs_idr: Arc::clone(&needs_idr),
            on_idr_needed: Arc::clone(&on_idr_needed),
            recycle_pool,
            stop_flag: Arc::clone(&stop_flag),
            counters: Arc::clone(&counters),
        };

        let join_handle = thread::Builder::new()
            .name("nndesk-viewer-media".to_owned())
            .spawn(move || {
                elevate_current_thread_priority();
                run_viewer_loop(ctx);
            })
            .map_err(|err| AppError::Media(format!("启动主控端解码线程失败：{err}")))?;

        Ok(Self {
            input_tx,
            latest_slot,
            needs_idr,
            on_idr_needed,
            stop_flag,
            counters,
            join_handle: Some(join_handle),
        })
    }

    /// 注册或更新解码报错时的即时 IDR 请求回调（150ms 节流合并窗口内立即异步通知发送 `RequestIdr`）。
    pub fn set_on_idr_needed(&self, callback: ViewerIdrNeededCallback) {
        if let Ok(mut guard) = self.on_idr_needed.lock() {
            *guard = Some(callback);
        }
    }

    /// 原子消费一次解码线程上报的“解码出错急需 IDR 自愈”信号。
    pub fn take_decoder_idr_request(&self) -> bool {
        self.needs_idr.swap(false, Ordering::AcqRel)
    }

    /// 零阻塞向解码线程投递一帧压缩包；若解码队列已满则返回 `false` 并计入丢弃统计。
    pub fn try_submit_encoded(&self, packet: EncodedFrame) -> bool {
        match self.input_tx.try_send(ViewerCommand::Packet(packet)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.counters
                    .dropped_input_packets
                    .fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// 通知解码器清空内部参考帧缓存与最新帧槽（用于切屏或断线重连后立即接受新 IDR）。
    pub fn request_flush(&self) {
        let _ = self.latest_slot.clear();
        let _ = self.input_tx.try_send(ViewerCommand::Flush);
    }

    /// 返回共享的深度=1 最新解码帧槽引用，供 UI 渲染线程无锁拉取最新画面。
    pub fn latest_frame_slot(&self) -> Arc<AtomicLatestFrameSlot<DecodedFrame>> {
        Arc::clone(&self.latest_slot)
    }

    /// 返回当前解码统计快照。
    pub fn stats(&self) -> ViewerMediaStats {
        self.counters.snapshot()
    }

    /// 返回最新一帧真实端到端编码+解码处理耗时 `ms frm.`（毫秒）。
    pub fn last_frame_delay_ms(&self) -> f32 {
        self.stats().frame_delay_ms()
    }

    /// 在给定 `ShutdownDeadline` 内优雅停止解码线程、唤醒所有渲染等待方并回收硬件解码器。
    pub fn shutdown(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_flag.store(true, Ordering::Release);
        self.latest_slot.close();
        let _ = self.input_tx.try_send(ViewerCommand::Stop);
        join_with_deadline(&mut self.join_handle, deadline, "nndesk-viewer-media")
    }
}

impl Drop for ViewerMediaRunner {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.latest_slot.close();
        let _ = self.input_tx.try_send(ViewerCommand::Stop);
        let _ = join_with_deadline(
            &mut self.join_handle,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            "nndesk-viewer-media",
        );
    }
}

struct ViewerLoopContext {
    decoder: Box<dyn VideoDecoder>,
    rebuilder: DecoderRebuilder,
    input_rx: Receiver<ViewerCommand>,
    latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    needs_idr: Arc<AtomicBool>,
    on_idr_needed: Arc<Mutex<Option<ViewerIdrNeededCallback>>>,
    recycle_pool: Option<FrameBufferPool>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedViewerCounters>,
}

/// 置位 `needs_idr` 并在 150ms 节流合并窗口内立即触发外部 `on_idr_needed` 回调。
fn signal_viewer_idr_needed(
    needs_idr: &AtomicBool,
    on_idr_needed: &Mutex<Option<ViewerIdrNeededCallback>>,
    last_fired_at: &mut Option<Instant>,
) {
    needs_idr.store(true, Ordering::Release);
    let now = Instant::now();
    if let Some(prev) = *last_fired_at
        && now.saturating_duration_since(prev) < VIEWER_IDR_CALLBACK_COALESCE
    {
        return;
    }
    let cb = on_idr_needed.lock().ok().and_then(|g| g.clone());
    if let Some(cb) = cb {
        *last_fired_at = Some(now);
        cb();
    }
}

/// 记录成功解码帧及其编码+解码耗时，并原子推入最新帧槽。
fn publish_decoded_frame(
    decoded: DecodedFrame,
    encode_time_us: u32,
    latest_slot: &AtomicLatestFrameSlot<DecodedFrame>,
    recycle_pool: Option<&FrameBufferPool>,
    counters: &SharedViewerCounters,
) {
    counters
        .last_encode_time_us
        .store(encode_time_us, Ordering::Relaxed);
    counters
        .last_decode_time_us
        .store(decoded.decode_time_us, Ordering::Relaxed);
    counters.decoded_frames.fetch_add(1, Ordering::Relaxed);
    if let Some(overwritten) = latest_slot.push(decoded) {
        counters
            .overwritten_decoded_frames
            .fetch_add(1, Ordering::Relaxed);
        if let Some(pool) = recycle_pool {
            pool.recycle(overwritten.data);
        }
    }
}

/// 使用已缓存的 `VPS/SPS/PPS` 预热刚刚原地重建的新解码器，并在当前包自身为 IDR 时立即重试解码。
fn prime_rebuilt_decoder(
    decoder: &mut dyn VideoDecoder,
    codec: VideoCodecKind,
    param_cache: &ParameterSetCache,
    current_packet: &EncodedFrame,
    current_has_idr: bool,
) -> Option<DecodedFrame> {
    let param_prefix = param_cache.to_annex_b_parameter_sets(codec);
    if current_has_idr {
        let mut retry_payload = current_packet.payload.clone();
        let summary = ParameterSetCache::new().inspect_and_update(codec, &retry_payload);
        param_cache.ensure_parameter_sets_on_idr(codec, summary, &mut retry_payload);
        let retry_pkt = EncodedFrame {
            header: VideoFrameHeader {
                payload_len: retry_payload.len() as u32,
                ..current_packet.header
            },
            payload: retry_payload,
        };
        return decoder.decode(&retry_pkt).ok().flatten();
    }
    if !param_prefix.is_empty() {
        let ps_pkt = EncodedFrame {
            header: VideoFrameHeader::new(
                0,
                current_packet.header.capture_timestamp_us,
                current_packet.header.display_id,
                WireVideoCodec::from_domain(codec),
                FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT),
                param_prefix.len() as u32,
            ),
            payload: param_prefix,
        };
        let _ = decoder.decode(&ps_pkt);
    }
    None
}

fn run_viewer_loop(ctx: ViewerLoopContext) {
    let ViewerLoopContext {
        mut decoder,
        mut rebuilder,
        input_rx,
        latest_slot,
        needs_idr,
        on_idr_needed,
        recycle_pool,
        stop_flag,
        counters,
    } = ctx;

    let mut consecutive_errors: u32 = 0;
    let mut param_cache = ParameterSetCache::new();
    let mut last_idr_cb_at: Option<Instant> = None;

    while !stop_flag.load(Ordering::Acquire) {
        match input_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(ViewerCommand::Stop) => break,
            Ok(ViewerCommand::Flush) => {
                consecutive_errors = 0;
                last_idr_cb_at = None;
                decoder.flush();
                if let Some(old) = latest_slot.clear()
                    && let Some(pool) = &recycle_pool
                {
                    pool.recycle(old.data);
                }
            }
            Ok(ViewerCommand::Packet(packet)) => {
                let pkt_codec = packet
                    .header
                    .codec_kind()
                    .unwrap_or_else(|_| decoder.kind());
                if pkt_codec != decoder.kind() {
                    param_cache.clear();
                    if let Ok(switched) = rebuilder(pkt_codec, decoder.is_hardware()) {
                        decoder = switched;
                        counters.decoder_rebuilds.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let au_summary = param_cache.inspect_and_update(pkt_codec, &packet.payload);

                match decoder.decode(&packet) {
                    Ok(Some(decoded)) => {
                        consecutive_errors = 0;
                        if au_summary.has_idr {
                            last_idr_cb_at = None;
                        }
                        publish_decoded_frame(
                            decoded,
                            packet.header.encode_time_us,
                            &latest_slot,
                            recycle_pool.as_ref(),
                            &counters,
                        );
                    }
                    Ok(None) => {
                        consecutive_errors = 0;
                    }
                    Err(err) => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        counters.decode_errors.fetch_add(1, Ordering::Relaxed);
                        warn!(
                            consecutive_errors,
                            frame_seq = packet.header.frame_seq,
                            "主控端单帧解码失败：{err}"
                        );
                        signal_viewer_idr_needed(&needs_idr, &on_idr_needed, &mut last_idr_cb_at);

                        if consecutive_errors >= DECODER_REBUILD_ERROR_THRESHOLD {
                            let prefer_hw = decoder.is_hardware();
                            match rebuilder(pkt_codec, prefer_hw) {
                                Ok(new_dec) => {
                                    decoder = new_dec;
                                    consecutive_errors = 0;
                                    counters.decoder_rebuilds.fetch_add(1, Ordering::Relaxed);
                                    info!(
                                        ?pkt_codec,
                                        prefer_hw,
                                        "连续解码报错达阈值，已完成解码器原地重建并注入缓存参数集"
                                    );
                                    if let Some(recovered) = prime_rebuilt_decoder(
                                        decoder.as_mut(),
                                        pkt_codec,
                                        &param_cache,
                                        &packet,
                                        au_summary.has_idr,
                                    ) {
                                        publish_decoded_frame(
                                            recovered,
                                            packet.header.encode_time_us,
                                            &latest_slot,
                                            recycle_pool.as_ref(),
                                            &counters,
                                        );
                                    }
                                }
                                Err(rebuild_err) => {
                                    warn!("原地重建解码器失败，回退 flush 清空 DPB：{rebuild_err}");
                                    decoder.flush();
                                    consecutive_errors = 0;
                                }
                            }
                        }
                    }
                }
                if decoder.take_idr_request() {
                    signal_viewer_idr_needed(&needs_idr, &on_idr_needed, &mut last_idr_cb_at);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    latest_slot.close();
}
