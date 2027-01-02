//! 主控端专用高优先级解码管线线程（`ViewerMediaRunner`）：
//! 通过有界 `crossbeam-channel` 零阻塞接收编码帧，驱动 `VideoDecoder` 写入深度=1 的
//! `AtomicLatestFrameSlot<DecodedFrame>` 或零拷贝 `AtomicLatestFrameSlot<DecodedSurface>`；
//! 解码报错、入站满队丢包、冲刷后孤立 P 帧返回 `Ok(None)` 或跨编解码器切换失败时立即触发 `on_idr_needed` 请求恢复，
//! 在未真正解出 IDR 关键帧前每 `500ms` 自动周期催促自愈，连续报错 ≥3 次自动原地热重建解码器。
//!
//! @author kongweiguang

pub(crate) mod counters;
mod spawn;

pub use counters::ViewerMediaStats;
pub(crate) use counters::{SharedCodecSwitchState, SharedViewerCounters};

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use nndesk_proto::FrameFlags;
use nndesk_proto::VideoCodecKind;
use nndesk_session_core::{
    AppError, ShutdownDeadline,
    ports::media::{DecodedFrame, EncodedFrame, VideoDecoder},
};
use tracing::warn;

use crate::{
    codec::SurfaceVideoDecoder,
    frame_pool::{AtomicLatestFrameSlot, DecodedSurface},
    pipeline::{
        join_with_deadline,
        viewer_codec_switch::{
            CodecSwitchOutcome, ViewerCommand, ViewerDecodeRuntime,
            coalesce_pending_viewer_commands,
        },
    },
};

/// 连续解码报错触发解码器原地热重建的阈值（≥3 次）。
pub const DECODER_REBUILD_ERROR_THRESHOLD: u32 = 3;

/// 解码线程进入 `awaiting_idr` 等待态后，自动周期催促 `on_idr_needed` 的间隔（500ms）。
pub const VIEWER_IDR_STALL_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// 解码器需要远端立即补发 IDR 关键帧（或重协商）时的无耦合通知回调。
pub type ViewerIdrNeededCallback = Arc<dyn Fn() + Send + Sync>;

/// 解码器原地重建闭包签名：输入 `(codec, prefer_hardware)` 返回全新解码器实例。
pub type DecoderRebuilder =
    Box<dyn FnMut(VideoCodecKind, bool) -> Result<Box<dyn VideoDecoder>, AppError> + Send>;

/// 零拷贝表面解码器原地重建闭包签名。
pub type SurfaceDecoderRebuilder =
    Box<dyn FnMut(VideoCodecKind, bool) -> Result<Box<dyn SurfaceVideoDecoder>, AppError> + Send>;

/// 主控端独立解码 OS 线程运行器。
pub struct ViewerMediaRunner {
    input_tx: Sender<ViewerCommand>,
    latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    latest_surface_slot: Arc<AtomicLatestFrameSlot<DecodedSurface>>,
    surface_slot_enabled: Arc<AtomicBool>,
    needs_idr: Arc<AtomicBool>,
    input_drop_flag: Arc<AtomicBool>,
    on_idr_needed: Arc<Mutex<Option<ViewerIdrNeededCallback>>>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedViewerCounters>,
    codec_switch_state: Arc<SharedCodecSwitchState>,
    join_handle: Option<JoinHandle<()>>,
}

impl ViewerMediaRunner {
    /// 注册或更新解码需要 IDR 时的通知回调；若绑定前已处于等待 IDR 态则立即触发一次。
    pub fn set_on_idr_needed(&self, callback: ViewerIdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        if let Ok(mut guard) = self.on_idr_needed.lock() {
            *guard = Some(callback);
        }
        if self.needs_idr.load(Ordering::Acquire) {
            immediate();
        }
    }

    /// 原子消费一次解码线程上报的“急需 IDR / 重协商自愈”信号。
    pub fn take_decoder_idr_request(&self) -> bool {
        self.needs_idr.swap(false, Ordering::AcqRel)
    }

    /// 查询当前是否因跨编解码器热切换失败而处于显式阻断恢复态（返回被阻断的目标编码类型）。
    pub fn failed_codec_switch(&self) -> Option<VideoCodecKind> {
        self.codec_switch_state.blocked_codec()
    }

    /// 返回累计发生的跨编解码器切换失败次数。
    pub fn codec_switch_failures(&self) -> u64 {
        self.codec_switch_state.failure_count()
    }

    /// 零阻塞向解码线程投递一帧压缩包；队列满时计入丢弃并置位 IDR 恢复标志。
    pub fn try_submit_encoded(&self, packet: EncodedFrame) -> bool {
        match self.input_tx.try_send(ViewerCommand::Packet(packet)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.counters
                    .dropped_input_packets
                    .fetch_add(1, Ordering::Relaxed);
                self.input_drop_flag.store(true, Ordering::Release);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// 通知解码器清空内部参考帧缓存与最新帧槽。
    pub fn request_flush(&self) {
        let _ = self.latest_slot.clear();
        let _ = self.latest_surface_slot.clear();
        let _ = self.input_tx.try_send(ViewerCommand::Flush);
    }

    /// 返回共享的深度=1 最新解码帧槽引用。
    ///
    /// 约束：与 `latest_surface_slot()` 互斥；未绑定表面槽时零拷贝直写本槽。
    pub fn latest_frame_slot(&self) -> Arc<AtomicLatestFrameSlot<DecodedFrame>> {
        Arc::clone(&self.latest_slot)
    }

    /// 返回共享的深度=1 零拷贝 `DecodedSurface` 最新帧槽引用。
    ///
    /// 设计原因：调用方绑定本槽后，解码线程直接将输出零拷贝路由至本槽（CPU 解码封装为
    /// `DecodedSurface::CpuBgra`），避免对 4K BGRA 缓冲做双份克隆；与 `latest_frame_slot()` 互斥。
    pub fn latest_surface_slot(&self) -> Arc<AtomicLatestFrameSlot<DecodedSurface>> {
        self.surface_slot_enabled.store(true, Ordering::Release);
        Arc::clone(&self.latest_surface_slot)
    }

    /// 非阻塞取走最新一帧 `DecodedSurface`（首次调用自动启用表面槽零拷贝路由）。
    pub fn take_latest_surface(&self) -> Option<DecodedSurface> {
        self.surface_slot_enabled.store(true, Ordering::Release);
        self.latest_surface_slot.take_latest()
    }

    /// 停用零拷贝表面槽并切回 `latest_frame_slot()`（连续原生呈现失败后动态降级 `CpuBgra`）。
    pub fn disable_surface_slot(&self) {
        self.surface_slot_enabled.store(false, Ordering::Release);
        let _ = self.latest_surface_slot.clear();
    }

    /// 返回当前解码统计快照。
    pub fn stats(&self) -> ViewerMediaStats {
        self.counters.snapshot()
    }

    /// 返回最新一帧真实端到端编码+解码处理耗时 `ms frm.`（毫秒）。
    pub fn last_frame_delay_ms(&self) -> f32 {
        self.stats().frame_delay_ms()
    }

    /// 在给定 `ShutdownDeadline` 内优雅停止解码线程并回收硬件解码器。
    pub fn shutdown(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_runner(deadline)
    }

    /// 向解码工作线程发送停机信号并在截止时间预算内等待其汇合退出。
    fn stop_runner(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_flag.store(true, Ordering::Release);
        self.latest_slot.close();
        self.latest_surface_slot.close();
        let _ = self.input_tx.try_send(ViewerCommand::Stop);
        join_with_deadline(&mut self.join_handle, deadline, "nndesk-viewer-media")
    }
}

impl Drop for ViewerMediaRunner {
    /// 析构兜底：确保未显式调用 `shutdown` 时也在有界超时内关闭主控端解码线程。
    fn drop(&mut self) {
        let _ = self.stop_runner(ShutdownDeadline::from_timeout(Duration::from_secs(2)));
    }
}

struct ViewerLoopContext {
    input_rx: Receiver<ViewerCommand>,
    input_drop_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    runtime: ViewerDecodeRuntime,
}

/// 主控端独立解码工作线程主事件循环：合并队列追平、阻断异构编码包、驱动解码与 IDR 自愈闭环。
fn run_viewer_loop(ctx: ViewerLoopContext) {
    let ViewerLoopContext {
        input_rx,
        input_drop_flag,
        stop_flag,
        mut runtime,
    } = ctx;

    let mut pending_cmds: VecDeque<ViewerCommand> = VecDeque::with_capacity(16);

    while !stop_flag.load(Ordering::Acquire) {
        if input_drop_flag.swap(false, Ordering::AcqRel) {
            runtime.idr_guard.mark_idr_needed(
                &runtime.needs_idr,
                &runtime.on_idr_needed,
                Instant::now(),
            );
        }
        while let Ok(cmd) = input_rx.try_recv() {
            pending_cmds.push_back(cmd);
        }
        if pending_cmds.is_empty() {
            match input_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(cmd) => {
                    pending_cmds.push_back(cmd);
                    while let Ok(more) = input_rx.try_recv() {
                        pending_cmds.push_back(more);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    runtime.idr_guard.poll_periodic_retry(
                        &runtime.needs_idr,
                        &runtime.on_idr_needed,
                        Instant::now(),
                    );
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        coalesce_pending_viewer_commands(&mut pending_cmds);
        let Some(next_cmd) = pending_cmds.pop_front() else {
            continue;
        };
        match next_cmd {
            ViewerCommand::Stop => break,
            ViewerCommand::Flush => runtime.handle_flush(),
            ViewerCommand::Packet(packet) => {
                // 在解码器匹配/重建与参数集缓存更新之前拦截 `LOSSLESS_STILL`，避免拆建硬件解码器或污染 DPB。
                if packet
                    .header
                    .frame_flags()
                    .is_ok_and(FrameFlags::is_lossless_still)
                {
                    runtime.handle_lossless_still(&packet);
                    continue;
                }
                let pkt_codec = match packet.header.codec_kind() {
                    Ok(kind) => kind,
                    Err(err) => {
                        runtime
                            .counters
                            .decode_errors
                            .fetch_add(1, Ordering::Relaxed);
                        warn!(
                            frame_seq = packet.header.frame_seq,
                            "丢弃未知编码类型帧：{err}"
                        );
                        runtime.idr_guard.mark_idr_needed(
                            &runtime.needs_idr,
                            &runtime.on_idr_needed,
                            Instant::now(),
                        );
                        continue;
                    }
                };
                let pkt_flags = packet.header.frame_flags().unwrap_or_default();
                let header_is_key = pkt_flags.is_key_frame();
                if !pkt_flags.is_still_keepalive() {
                    runtime.lossless_still_active = false;
                    runtime.last_lossless_still_dims = None;
                }

                if matches!(
                    runtime.ensure_matching_decoder(pkt_codec, header_is_key),
                    CodecSwitchOutcome::BlockedForeignPacket
                ) {
                    continue;
                }

                let au_summary = runtime
                    .param_cache
                    .inspect_and_update(pkt_codec, &packet.payload);
                let pkt_is_idr = au_summary.has_idr || header_is_key;
                if pkt_is_idr {
                    runtime.idr_guard.saw_idr_since_reset = true;
                    runtime.idr_guard.orphan_none_streak = 0;
                }

                let Some(decoder) = runtime.decoder.as_mut() else {
                    runtime
                        .counters
                        .decode_errors
                        .fetch_add(1, Ordering::Relaxed);
                    warn!(
                        frame_seq = packet.header.frame_seq,
                        "解码器尚未就绪，跳过本帧并等待下一次重协商"
                    );
                    continue;
                };
                let surface_mode = runtime.surface_slot_enabled.load(Ordering::Acquire);
                let decode_result = if surface_mode {
                    if decoder.supports_zero_copy_surface() {
                        // 原生 GPU 表面热路径：仅在驱动回退时按需分配临时缓冲，0 池争用 / 0 CPU 拷贝。
                        let mut fallback_scratch = Vec::new();
                        decoder.decode_surface(&packet, &mut fallback_scratch)
                    } else if let Some(pool) = &runtime.recycle_pool {
                        let mut pooled = pool.acquire_reusable_len(0);
                        decoder.decode_surface(&packet, pooled.as_vec_mut())
                    } else {
                        let mut scratch = Vec::new();
                        decoder.decode_surface(&packet, &mut scratch)
                    }
                } else if let Some(pool) = &runtime.recycle_pool {
                    let mut pooled = pool.acquire_reusable_len(0);
                    decoder
                        .decode_into(&packet, pooled.as_vec_mut())
                        .map(|opt| opt.map(DecodedSurface::CpuBgra))
                } else {
                    decoder
                        .decode(&packet)
                        .map(|opt| opt.map(DecodedSurface::CpuBgra))
                };
                if let Some(reason) =
                    runtime.evaluate_decode_result(decode_result, &packet, pkt_is_idr)
                {
                    runtime.clear_streaks();
                    runtime.rebuild_same_codec_on_fault(reason, pkt_codec, &packet, pkt_is_idr);
                }
                if runtime
                    .decoder
                    .as_mut()
                    .is_some_and(|decoder| decoder.take_idr_request())
                {
                    runtime.idr_guard.mark_idr_needed(
                        &runtime.needs_idr,
                        &runtime.on_idr_needed,
                        Instant::now(),
                    );
                }
                runtime.idr_guard.poll_periodic_retry(
                    &runtime.needs_idr,
                    &runtime.on_idr_needed,
                    Instant::now(),
                );
            }
        }
    }
    runtime.latest_slot.close();
    runtime.latest_surface_slot.close();
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use nndesk_proto::{VideoFrameHeader, WireVideoCodec};
    use nndesk_session_core::ports::media::PixelFormat;

    struct CountingSurfaceDecoder {
        surface_calls: Arc<AtomicUsize>,
        cpu_calls: Arc<AtomicUsize>,
    }

    impl VideoDecoder for CountingSurfaceDecoder {
        fn kind(&self) -> VideoCodecKind {
            VideoCodecKind::H264
        }

        fn is_hardware(&self) -> bool {
            true
        }

        fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
            let mut buf = Vec::new();
            self.decode_into(packet, &mut buf)
        }

        fn decode_into(
            &mut self,
            packet: &EncodedFrame,
            dst_bgra: &mut Vec<u8>,
        ) -> Result<Option<DecodedFrame>, AppError> {
            self.cpu_calls.fetch_add(1, Ordering::Relaxed);
            dst_bgra.resize(16, 1);
            Ok(Some(DecodedFrame {
                frame_seq: packet.header.frame_seq,
                capture_timestamp_us: 0,
                decode_time_us: 5,
                width: 2,
                height: 2,
                stride: 8,
                pixel_format: PixelFormat::Bgra8,
                data: std::mem::take(dst_bgra),
            }))
        }

        fn flush(&mut self) {}
    }

    impl SurfaceVideoDecoder for CountingSurfaceDecoder {
        fn supports_zero_copy_surface(&self) -> bool {
            true
        }

        fn decode_surface(
            &mut self,
            packet: &EncodedFrame,
            _dst_bgra: &mut Vec<u8>,
        ) -> Result<Option<DecodedSurface>, AppError> {
            self.surface_calls.fetch_add(1, Ordering::Relaxed);
            Ok(Some(DecodedSurface::CpuBgra(DecodedFrame {
                frame_seq: packet.header.frame_seq,
                capture_timestamp_us: 0,
                decode_time_us: 3,
                width: 2,
                height: 2,
                stride: 8,
                pixel_format: PixelFormat::Bgra8,
                data: vec![2; 16],
            })))
        }
    }

    fn key_pkt(seq: u64) -> EncodedFrame {
        EncodedFrame {
            header: VideoFrameHeader::new(
                seq,
                seq * 1000,
                0,
                WireVideoCodec::H264,
                FrameFlags::empty().with(FrameFlags::KEY_FRAME),
                4,
            ),
            payload: vec![0, 0, 0, 1],
        }
    }

    /// 校验绑定 `latest_surface_slot` 时优先直驱 `decode_surface()` 且 `flush` 清空表面槽。
    #[test]
    fn surface_runner_routes_to_decode_surface_and_flushes_cleanly() {
        let surface_calls = Arc::new(AtomicUsize::new(0));
        let cpu_calls = Arc::new(AtomicUsize::new(0));
        let dec = CountingSurfaceDecoder {
            surface_calls: Arc::clone(&surface_calls),
            cpu_calls: Arc::clone(&cpu_calls),
        };
        let mut runner = ViewerMediaRunner::spawn_surface_with_rebuilder(
            Box::new(dec),
            4,
            None,
            Box::new(|_, _| Err(AppError::Media("no rebuild".to_owned()))),
        )
        .expect("spawn_surface");
        let slot = runner.latest_surface_slot();
        assert!(runner.try_submit_encoded(key_pkt(1)));
        let deadline = Instant::now() + Duration::from_secs(2);
        let got = loop {
            if let Some(s) = slot.take_latest() {
                break s;
            }
            assert!(Instant::now() < deadline, "timed out waiting for surface");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(got.frame_seq(), 1);
        assert_eq!(surface_calls.load(Ordering::Relaxed), 1);
        assert_eq!(cpu_calls.load(Ordering::Relaxed), 0);
        assert!(runner.try_submit_encoded(key_pkt(2)));
        let deadline = Instant::now() + Duration::from_secs(2);
        while runner.stats().decoded_frames < 2 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        runner.request_flush();
        assert!(slot.take_latest().is_none());
        runner
            .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .expect("shutdown");
        assert!(slot.is_closed());
    }
}
