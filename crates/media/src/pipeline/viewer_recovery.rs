//! `ViewerMediaRunner` 的零冻结 IDR 自愈状态机、原地重建参数集预热与解码帧发布辅助子模块。
//!
//! @author kongweiguang

use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_core::ports::media::{DecodedFrame, EncodedFrame, VideoDecoder};
use nndesk_proto::VideoCodecKind;
use nndesk_proto::{FrameFlags, VideoFrameHeader, WireVideoCodec};

use crate::{
    codec::annex_b::ParameterSetCache,
    frame_pool::{AtomicLatestFrameSlot, DecodedSurface, FrameBufferPool},
    pipeline::viewer_runner::{
        SharedViewerCounters, VIEWER_IDR_STALL_RETRY_INTERVAL, ViewerIdrNeededCallback,
    },
};

/// 解码线程触发 `on_idr_needed` 回调的最小节流合并窗口（150ms），避免同一受损 GOP 制造重复 IDR 风暴。
const VIEWER_IDR_CALLBACK_COALESCE: Duration = Duration::from_millis(150);

/// 尚未收到任何 IDR 参考帧时连续非关键帧返回 `Ok(None)` 触发即时 IDR 请求的门限（2 帧）。
pub(crate) const ORPHAN_NONE_STREAK_THRESHOLD: u32 = 2;
/// 连续收到有效非空视频包却始终返回 `Ok(None)`（零输出帧）触发静默卡死重建的包数门限。
pub const DECODER_SILENT_STALL_PACKET_THRESHOLD: u32 = 12;
/// 连续收到带 IDR 关键帧的有效包却仍返回 `Ok(None)` 触发静默卡死重建的关键帧门限。
pub const DECODER_SILENT_STALL_IDR_THRESHOLD: u32 = 2;

/// 解码侧零冻结 IDR 自愈追踪器：统一覆盖报错、入站丢包、孤立 P 帧 `Ok(None)`、`Flush` 空窗及 `500ms` 周期重试。
#[derive(Default)]
pub(crate) struct ViewerIdrRecoveryState {
    pub(crate) awaiting_idr: bool,
    pub(crate) saw_idr_since_reset: bool,
    pub(crate) orphan_none_streak: u32,
    pub(crate) post_flush_deadline: Option<Instant>,
    pub(crate) last_idr_cb_at: Option<Instant>,
}

impl ViewerIdrRecoveryState {
    /// 处理切屏或重连 `Flush`：重置参考帧标志并挂载 `500ms` 无帧兜底催促计时器。
    pub(crate) fn on_flush(&mut self, now: Instant) {
        self.awaiting_idr = false;
        self.saw_idr_since_reset = false;
        self.orphan_none_streak = 0;
        self.post_flush_deadline = Some(now + VIEWER_IDR_STALL_RETRY_INTERVAL);
        self.last_idr_cb_at = None;
    }

    /// 记录成功解码出一帧真实 IDR 关键帧，彻底清除等待标志与周期催促计时器。
    pub(crate) fn on_idr_decoded(&mut self, needs_idr: &AtomicBool) {
        self.awaiting_idr = false;
        self.saw_idr_since_reset = true;
        self.orphan_none_streak = 0;
        self.post_flush_deadline = None;
        self.last_idr_cb_at = None;
        needs_idr.store(false, Ordering::Release);
    }

    /// 置位 `awaiting_idr` 并在 `150ms` 节流合并窗口内立即调用 `on_idr_needed`。
    pub(crate) fn mark_idr_needed(
        &mut self,
        needs_idr: &AtomicBool,
        on_idr_needed: &Mutex<Option<ViewerIdrNeededCallback>>,
        now: Instant,
    ) {
        self.awaiting_idr = true;
        self.saw_idr_since_reset = false;
        self.post_flush_deadline = None;
        needs_idr.store(true, Ordering::Release);
        if self
            .last_idr_cb_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < VIEWER_IDR_CALLBACK_COALESCE)
        {
            return;
        }
        if let Some(cb) = on_idr_needed.lock().ok().and_then(|g| g.clone()) {
            self.last_idr_cb_at = Some(now);
            cb();
        }
    }

    /// 在 `20ms` 轮询或包尾检查是否命中 `Flush` 超时或 `500ms` 周期催促窗口。
    pub(crate) fn poll_periodic_retry(
        &mut self,
        needs_idr: &AtomicBool,
        on_idr_needed: &Mutex<Option<ViewerIdrNeededCallback>>,
        now: Instant,
    ) {
        if let Some(deadline) = self.post_flush_deadline
            && now >= deadline
        {
            self.post_flush_deadline = None;
            self.mark_idr_needed(needs_idr, on_idr_needed, now);
            return;
        }
        if !self.awaiting_idr {
            return;
        }
        let due = self.last_idr_cb_at.is_none_or(|prev| {
            now.saturating_duration_since(prev) >= VIEWER_IDR_STALL_RETRY_INTERVAL
        });
        if due {
            needs_idr.store(true, Ordering::Release);
            if let Some(cb) = on_idr_needed.lock().ok().and_then(|g| g.clone()) {
                self.last_idr_cb_at = Some(now);
                cb();
            }
        }
    }
}

/// 记录成功解码帧及其编码+解码耗时，并按消费者绑定模式原子推入 `latest_surface_slot` 或 `latest_slot`。
pub(crate) fn publish_decoded_frame(
    decoded: DecodedFrame,
    encode_time_us: u32,
    latest_slot: &AtomicLatestFrameSlot<DecodedFrame>,
    latest_surface_slot: &AtomicLatestFrameSlot<DecodedSurface>,
    surface_slot_enabled: &AtomicBool,
    recycle_pool: Option<&FrameBufferPool>,
    counters: &SharedViewerCounters,
) {
    publish_decoded_surface(
        DecodedSurface::CpuBgra(decoded),
        encode_time_us,
        latest_slot,
        latest_surface_slot,
        surface_slot_enabled,
        recycle_pool,
        counters,
    );
}

/// 统一发布零拷贝 GPU 表面或 CPU `BGRA8` 帧，并对被覆写的 CPU 缓冲执行池回收。
pub(crate) fn publish_decoded_surface(
    surface: DecodedSurface,
    encode_time_us: u32,
    latest_slot: &AtomicLatestFrameSlot<DecodedFrame>,
    latest_surface_slot: &AtomicLatestFrameSlot<DecodedSurface>,
    surface_slot_enabled: &AtomicBool,
    recycle_pool: Option<&FrameBufferPool>,
    counters: &SharedViewerCounters,
) {
    counters
        .last_encode_time_us
        .store(encode_time_us, Ordering::Relaxed);
    counters
        .last_decode_time_us
        .store(surface.decode_time_us(), Ordering::Relaxed);
    counters.decoded_frames.fetch_add(1, Ordering::Relaxed);
    let overwritten_buf = if surface_slot_enabled.load(Ordering::Acquire) {
        latest_surface_slot
            .push(surface)
            .and_then(DecodedSurface::into_recyclable_cpu_buf)
    } else {
        match surface {
            DecodedSurface::CpuBgra(decoded) => latest_slot.push(decoded).map(|old| old.data),
            #[cfg(target_os = "macos")]
            DecodedSurface::GpuMac(_) => None,
            #[cfg(windows)]
            DecodedSurface::GpuWin(_) => None,
        }
    };
    if let Some(buf) = overwritten_buf {
        counters
            .overwritten_decoded_frames
            .fetch_add(1, Ordering::Relaxed);
        if let Some(pool) = recycle_pool {
            pool.recycle(buf);
        }
    }
}

/// 计算本次原地重建应尝试的硬件偏好序列：
/// - 首次硬件解码器重建先保持硬件直通，快速自愈瞬态 TDR / DPB 错乱；
/// - 若已连续原地重建过硬件解码器仍未产出任何有效帧，优先回退软件解码器避免在故障硬件 MFT 中死循环，
///   若该编解码格式无软件实现（如 HEVC）再兜底重试硬件重建。
pub(crate) fn rebuild_hardware_preference_order(
    current_is_hardware: bool,
    consecutive_hw_rebuilds: u32,
) -> [bool; 2] {
    if current_is_hardware && consecutive_hw_rebuilds >= 1 {
        [false, true]
    } else if current_is_hardware {
        [true, false]
    } else {
        [false, false]
    }
}

/// 使用已缓存的 `VPS/SPS/PPS` 预热刚刚原地重建的新表面解码器，并在当前包自身为 IDR 时保持零拷贝重试。
pub(crate) fn prime_rebuilt_surface_decoder(
    decoder: &mut dyn crate::codec::SurfaceVideoDecoder,
    codec: VideoCodecKind,
    param_cache: &ParameterSetCache,
    current_packet: &EncodedFrame,
    current_has_idr: bool,
    surface_mode: bool,
) -> Option<DecodedSurface> {
    if !surface_mode {
        return prime_rebuilt_decoder(decoder, codec, param_cache, current_packet, current_has_idr)
            .map(DecodedSurface::CpuBgra);
    }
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
        let mut scratch = Vec::new();
        return decoder
            .decode_surface(&retry_pkt, &mut scratch)
            .ok()
            .flatten();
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
        let mut scratch = Vec::new();
        let _ = decoder.decode_surface(&ps_pkt, &mut scratch);
    }
    None
}

/// 使用已缓存的 `VPS/SPS/PPS` 预热刚刚原地重建的新解码器，并在当前包自身为 IDR 时立即重试解码。
pub(crate) fn prime_rebuilt_decoder(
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
