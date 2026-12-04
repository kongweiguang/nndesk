//! 主控端专用高优先级解码管线线程（`ViewerMediaRunner`）：
//! 通过有界 `crossbeam-channel` 零阻塞接收网络侧编码帧，在独立 OS 线程驱动 `VideoDecoder`
//! 并将最新解码帧写入深度=1 的 `AtomicLatestFrameSlot`，绝不积压渲染延迟。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{DecodedFrame, EncodedFrame, VideoDecoder},
};
use tracing::warn;

use crate::{
    frame_pool::{AtomicLatestFrameSlot, FrameBufferPool},
    pipeline::{elevate_current_thread_priority, join_with_deadline},
};

/// 主控端解码线程输入指令枚举。
enum ViewerCommand {
    Packet(EncodedFrame),
    Flush,
    Stop,
}

/// 主控端解码管线运行统计快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewerMediaStats {
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub dropped_input_packets: u64,
    pub overwritten_decoded_frames: u64,
    pub last_decode_time_us: u32,
}

struct SharedViewerCounters {
    decoded_frames: AtomicU64,
    decode_errors: AtomicU64,
    dropped_input_packets: AtomicU64,
    overwritten_decoded_frames: AtomicU64,
    last_decode_time_us: AtomicU32,
}

impl SharedViewerCounters {
    /// 创建零初始化解码统计计数器。
    fn new() -> Self {
        Self {
            decoded_frames: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            dropped_input_packets: AtomicU64::new(0),
            overwritten_decoded_frames: AtomicU64::new(0),
            last_decode_time_us: AtomicU32::new(0),
        }
    }

    /// 导出只读统计快照。
    fn snapshot(&self) -> ViewerMediaStats {
        ViewerMediaStats {
            decoded_frames: self.decoded_frames.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            dropped_input_packets: self.dropped_input_packets.load(Ordering::Relaxed),
            overwritten_decoded_frames: self.overwritten_decoded_frames.load(Ordering::Relaxed),
            last_decode_time_us: self.last_decode_time_us.load(Ordering::Relaxed),
        }
    }
}

/// 主控端独立解码 OS 线程运行器。
pub struct ViewerMediaRunner {
    input_tx: Sender<ViewerCommand>,
    latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    needs_idr: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedViewerCounters>,
    join_handle: Option<JoinHandle<()>>,
}

impl ViewerMediaRunner {
    /// 启动高优先级解码 OS 线程；解码产物直接写入深度=1 最新帧槽供 GPUI 渲染层即时消费。
    pub fn spawn(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        let (input_tx, input_rx) = bounded::<ViewerCommand>(input_queue_depth.max(2));
        let latest_slot = Arc::new(AtomicLatestFrameSlot::<DecodedFrame>::new());
        let needs_idr = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SharedViewerCounters::new());

        let slot_for_thread = Arc::clone(&latest_slot);
        let needs_idr_for_thread = Arc::clone(&needs_idr);
        let stop_for_thread = Arc::clone(&stop_flag);
        let counters_for_thread = Arc::clone(&counters);

        let join_handle = thread::Builder::new()
            .name("nndesk-viewer-media".to_owned())
            .spawn(move || {
                elevate_current_thread_priority();
                run_viewer_loop(
                    decoder,
                    input_rx,
                    slot_for_thread,
                    needs_idr_for_thread,
                    recycle_pool,
                    stop_for_thread,
                    counters_for_thread,
                );
            })
            .map_err(|err| AppError::Media(format!("启动主控端解码线程失败：{err}")))?;

        Ok(Self {
            input_tx,
            latest_slot,
            needs_idr,
            stop_flag,
            counters,
            join_handle: Some(join_handle),
        })
    }

    /// 原子消费一次解码线程上报的“解码出错急需 IDR 自愈”信号，供接收泵立即切入 `awaiting_idr` 闭环止血。
    pub fn take_decoder_idr_request(&self) -> bool {
        self.needs_idr.swap(false, Ordering::AcqRel)
    }

    /// 零阻塞向解码线程投递一帧压缩包；若解码队列已满则返回 `false` 并计入丢弃统计（不阻塞网络接收循环）。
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

/// 主控端解码线程主循环：接收编码帧 → 硬件/软件解码 → 覆写深度=1 最新帧槽并回收被淘汰帧缓冲；
/// 连续解码报错时自动 `flush()` 清空受损 DPB 并置位 `needs_idr` 通知接收泵即时切入 `awaiting_idr` 自愈。
fn run_viewer_loop(
    mut decoder: Box<dyn VideoDecoder>,
    input_rx: Receiver<ViewerCommand>,
    latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    needs_idr: Arc<AtomicBool>,
    recycle_pool: Option<FrameBufferPool>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedViewerCounters>,
) {
    let mut consecutive_errors: u32 = 0;
    while !stop_flag.load(Ordering::Acquire) {
        match input_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(ViewerCommand::Stop) => break,
            Ok(ViewerCommand::Flush) => {
                consecutive_errors = 0;
                decoder.flush();
                if let Some(old) = latest_slot.clear()
                    && let Some(pool) = &recycle_pool
                {
                    pool.recycle(old.data);
                }
            }
            Ok(ViewerCommand::Packet(packet)) => {
                match decoder.decode(&packet) {
                    Ok(Some(decoded)) => {
                        consecutive_errors = 0;
                        counters
                            .last_decode_time_us
                            .store(decoded.decode_time_us, Ordering::Relaxed);
                        counters.decoded_frames.fetch_add(1, Ordering::Relaxed);
                        if let Some(overwritten) = latest_slot.push(decoded) {
                            counters
                                .overwritten_decoded_frames
                                .fetch_add(1, Ordering::Relaxed);
                            if let Some(pool) = &recycle_pool {
                                pool.recycle(overwritten.data);
                            }
                        }
                    }
                    Ok(None) => {
                        consecutive_errors = 0;
                    }
                    Err(err) => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        counters.decode_errors.fetch_add(1, Ordering::Relaxed);
                        needs_idr.store(true, Ordering::Release);
                        if consecutive_errors >= 2 {
                            decoder.flush();
                            consecutive_errors = 0;
                        }
                        warn!("主控端单帧解码失败：{err}");
                    }
                }
                if decoder.take_idr_request() {
                    needs_idr.store(true, Ordering::Release);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    latest_slot.close();
}
