//! Plane 2 受控单帧时效写入守卫、流重置判定、跨代次 IDR 合并器与编码背压适配器。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    stats::ConnectionPathSnapshot,
    video_idr_demand::{
        DIRECT_MIN_IN_FLIGHT_BYTES, IdrNeededCallback, SenderIdrDemandState,
        compute_relay_link_pacing, estimate_gop_drain_rate_bps,
    },
    video_queue::VideoFrameBacklog,
};
use nndesk_proto::TransportPathKind;

/// 将 `read_exact` 错误精确判定为正常流尾（`false`）或流重置/半截截断（`true`）。
pub fn is_read_exact_stream_reset(
    err: &iroh::endpoint::ReadExactError,
    at_frame_boundary: bool,
) -> bool {
    use iroh::endpoint::{ReadError, ReadExactError};
    match err {
        ReadExactError::FinishedEarly(0) if at_frame_boundary => false,
        ReadExactError::FinishedEarly(_) => true,
        ReadExactError::ReadError(ReadError::Reset(_)) => true,
        ReadExactError::ReadError(ReadError::ConnectionLost(_)) => false,
        ReadExactError::ReadError(_) => true,
    }
}

/// 等待可选延迟：为 `None` 时挂起等待，供 `tokio::select!` 条件分支安全复用。
pub(crate) async fn wait_optional_delay(delay: Option<Duration>) {
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// 将发送端 GoP 参考链跳过标志原子同步至共享位以支持后置回调挂载，并在越过节流门限时触发 `on_idr_needed`。
pub(crate) fn sync_and_fire_idr_if_needed(
    idr_state: &SenderIdrDemandState,
    shared_skip_flag: &AtomicBool,
    should_fire: bool,
    on_idr_needed: &IdrNeededCallback,
) {
    shared_skip_flag.store(idr_state.is_skipping_deltas(), Ordering::Release);
    if should_fire {
        on_idr_needed();
    }
}

/// 单帧视频流发送阶段所需上下文，聚合抢占通知、时效预算与取消令牌避免过长参数列表。
pub struct VideoWriteGuard<'a> {
    pub budget: Duration,
    pub is_keyframe: bool,
    pub backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub preempt_notify: &'a Arc<Notify>,
    pub shutdown: &'a CancellationToken,
}

/// 单帧视频受控写入结果：用于驱动发送循环记录成功、`reset()` 弃旧或连接退出。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoWriteOutcome {
    Sent,
    Reset,
    ConnectionClosed,
}

/// 在单帧动态预算、队列抢占信号与取消令牌约束下执行任意异步视频写入 Future。
pub async fn execute_guarded_video_write<F, E>(
    write_fut: F,
    guard: VideoWriteGuard<'_>,
    is_connection_lost: impl Fn(&E) -> bool,
) -> VideoWriteOutcome
where
    F: std::future::Future<Output = Result<(), E>>,
{
    let deadline = tokio::time::sleep(guard.budget);
    tokio::pin!(deadline);
    tokio::pin!(write_fut);

    loop {
        let preempted = guard.preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();

        let already_preempted = guard
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_preempt_in_flight(guard.is_keyframe);
        if already_preempted {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = guard.shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            res = &mut write_fut => {
                return match res {
                    Ok(()) => VideoWriteOutcome::Sent,
                    Err(ref err) if is_connection_lost(err) => {
                        VideoWriteOutcome::ConnectionClosed
                    }
                    Err(_) => VideoWriteOutcome::Reset,
                };
            }
            _ = &mut deadline => return VideoWriteOutcome::Reset,
            _ = preempted => {
                let should_preempt = guard
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_in_flight(guard.is_keyframe);
                if should_preempt {
                    return VideoWriteOutcome::Reset;
                }
            }
        }
    }
}

/// 按 `(display_id, route_epoch)` 严格隔离并合并 IDR 请求的调度器。
///
/// 设计原因：同屏同代次的突发连丢或重复流 Reset 必须在 `150ms` 窗口内合并为单次 IDR 触发，
/// 同时不同屏幕或切换至新 `route_epoch` 的恢复请求绝不互相节流或吞没。
#[derive(Clone, Debug, Default)]
pub struct DisplayEpochIdrCoalescer {
    entries: std::collections::HashMap<(u16, u64), SenderIdrDemandState>,
}

impl DisplayEpochIdrCoalescer {
    /// 创建空的 `(display_id, route_epoch)` IDR 合并调度器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录指定屏幕与代次的断链事件，返回是否应立即发出 IDR 请求。
    pub fn on_gop_broken(&mut self, display_id: u16, route_epoch: u64, now: Instant) -> bool {
        self.entries
            .entry((display_id, route_epoch))
            .or_default()
            .on_gop_broken(now)
    }

    /// 标记指定屏幕与代次已出队关键帧。
    pub fn on_keyframe_dequeued(&mut self, display_id: u16, route_epoch: u64) {
        if let Some(state) = self.entries.get_mut(&(display_id, route_epoch)) {
            state.on_keyframe_dequeued();
        }
    }

    /// 标记指定屏幕与代次已完整发送关键帧并清除等待计时。
    pub fn on_keyframe_sent(&mut self, display_id: u16, route_epoch: u64) {
        if let Some(state) = self.entries.get_mut(&(display_id, route_epoch)) {
            state.on_keyframe_sent();
        }
    }

    /// 为新代次重置该屏状态并清理严格早于 `current_epoch` 的陈旧条目，防止映射无限增长。
    pub fn reset_for_route_epoch(&mut self, display_id: u16, current_epoch: u64, now: Instant) {
        self.entries
            .retain(|&(d, epoch), _| d != display_id || epoch >= current_epoch);
        self.entries
            .entry((display_id, current_epoch))
            .or_default()
            .reset_for_route_epoch(now);
    }

    /// 轮询指定屏幕与代次的节流尾沿或 `500ms` 催促回调。
    pub fn poll_scheduled_callback(
        &mut self,
        display_id: u16,
        route_epoch: u64,
        now: Instant,
    ) -> bool {
        self.entries
            .get_mut(&(display_id, route_epoch))
            .is_some_and(|state| state.poll_scheduled_callback(now))
    }

    /// 返回当前跟踪的 `(display_id, route_epoch)` 条目数（供测试断言清理语义）。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 返回是否无活跃追踪条目。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 编码前背压准入决策：区分允许编码、持续背压抑制跳过与关键帧无条件放行。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderAdmissionDecision {
    Encode,
    SkipBackpressure,
}

/// 编码分辨率自适应阶梯（百分比 × 100）：始终独立于协商显示几何与输入坐标映射。
pub const ADAPTATION_SCALE_PERCENTS: [u32; 5] = [100, 85, 75, 62, 50];
const ADAPT_DOWNSCALE_RATIO: f64 = 1.25;
const ADAPT_UPSCALE_RATIO: f64 = 0.65;
const ADAPT_DOWNSCALE_STREAK: u8 = 6;
const ADAPT_UPSCALE_STREAK: u8 = 24;
const ADAPT_COOLDOWN: Duration = Duration::from_secs(2);
const ADAPT_SUSTAINED_DEBT_TICKS: u8 = 3;
const ADAPT_MIN_WIDTH: u32 = 640;
const ADAPT_MIN_HEIGHT: u32 = 360;

/// 面向持续背压的编码端限流与带滞回分辨率自适应状态机。
///
/// 设计原因（对应冻结架构第 3 节第 7 项）：
/// 仅靠传输丢帧与降码率无法让持续 40 KB delta 适配 742 Kbps（92.75 KB/s）链路；
/// 当未偿还视频借债 `U` 持续高于队列预算 `B` 时在编码前抑制冗余帧生产，
/// 当常规帧大小反复超过可持续单帧预算时按阶梯下调**编码分辨率**，仅在持续富裕且无拥塞时带滞回回升，
/// 全程绝不修改协商显示几何尺寸 `(native_width, native_height)` 或输入坐标映射。
#[derive(Clone, Debug)]
pub struct EncoderBackpressureAdapter {
    native_width: u32,
    native_height: u32,
    scale_index: usize,
    debt_streak: u8,
    oversize_streak: u8,
    headroom_streak: u8,
    ewma_delta_bytes: Option<f64>,
    last_scale_change_at: Option<Instant>,
    pub capture_skipped_frames: u64,
    pub encoder_skipped_frames: u64,
}

impl EncoderBackpressureAdapter {
    /// 以协商的原生显示几何尺寸初始化（初始比例 `100%`）。
    pub fn new(native_width: u32, native_height: u32) -> Self {
        Self {
            native_width: native_width.max(2),
            native_height: native_height.max(2),
            scale_index: 0,
            debt_streak: 0,
            oversize_streak: 0,
            headroom_streak: 0,
            ewma_delta_bytes: None,
            last_scale_change_at: None,
            capture_skipped_frames: 0,
            encoder_skipped_frames: 0,
        }
    }

    /// 同步原生协商几何尺寸（如切换显示器或系统分辨率变化时重置缩放阶梯，绝不反向改写显示几何）。
    pub fn set_native_geometry(&mut self, native_width: u32, native_height: u32) {
        let w = native_width.max(2);
        let h = native_height.max(2);
        if self.native_width != w || self.native_height != h {
            self.native_width = w;
            self.native_height = h;
            self.scale_index = 0;
            self.oversize_streak = 0;
            self.headroom_streak = 0;
            self.ewma_delta_bytes = None;
            self.last_scale_change_at = None;
        }
    }

    /// 返回不可被自适应篡改的协商原生显示几何尺寸。
    pub fn native_geometry(&self) -> (u32, u32) {
        (self.native_width, self.native_height)
    }

    /// 返回当前生效的编码分辨率比例（百分比，例如 `100` / `85` / `75` / `62` / `50`）。
    pub fn current_scale_percent(&self) -> u32 {
        ADAPTATION_SCALE_PERCENTS[self.scale_index]
    }

    /// 计算当前阶梯对应的偶数对齐编码分辨率（不小于 `640×360` 或原生尺寸）。
    pub fn current_encode_dimensions(&self) -> (u32, u32) {
        let pct = self.current_scale_percent();
        if pct >= 100 {
            return (self.native_width, self.native_height);
        }
        let min_w = ADAPT_MIN_WIDTH.min(self.native_width);
        let min_h = ADAPT_MIN_HEIGHT.min(self.native_height);
        let raw_w = ((u64::from(self.native_width) * u64::from(pct)) / 100) as u32;
        let raw_h = ((u64::from(self.native_height) * u64::from(pct)) / 100) as u32;
        let w = (raw_w.max(min_w) & !1).max(2);
        let h = (raw_h.max(min_h) & !1).max(2);
        (w, h)
    }

    /// 评估采集/编码前是否因持续未偿还借债 `U` 而抑制冗余帧生产。
    ///
    /// 约束：关键帧永不被常规背压抑制；`U > 2*B` 立即抑制，`U > B` 连续达到阈值后抑制。
    pub fn admit_before_encode(
        &mut self,
        outstanding_debt_bytes: u64,
        queue_budget_bytes: u64,
        is_keyframe: bool,
        is_capture_stage: bool,
    ) -> EncoderAdmissionDecision {
        if is_keyframe {
            return EncoderAdmissionDecision::Encode;
        }
        let budget = queue_budget_bytes.max(1);
        if outstanding_debt_bytes > budget.saturating_mul(2) {
            self.debt_streak = self.debt_streak.saturating_add(1);
            self.record_skip(is_capture_stage);
            return EncoderAdmissionDecision::SkipBackpressure;
        }
        if outstanding_debt_bytes > budget {
            self.debt_streak = self.debt_streak.saturating_add(1);
            if self.debt_streak >= ADAPT_SUSTAINED_DEBT_TICKS {
                self.record_skip(is_capture_stage);
                return EncoderAdmissionDecision::SkipBackpressure;
            }
        } else {
            self.debt_streak = 0;
        }
        EncoderAdmissionDecision::Encode
    }

    fn record_skip(&mut self, is_capture_stage: bool) {
        if is_capture_stage {
            self.capture_skipped_frames = self.capture_skipped_frames.saturating_add(1);
        } else {
            self.encoder_skipped_frames = self.encoder_skipped_frames.saturating_add(1);
        }
    }

    /// 喂入常规编码 delta 帧平均字节数与可持续服务速率，按滞回规则返回是否需要切换编码分辨率。
    pub fn observe_encoded_delta(
        &mut self,
        avg_delta_bytes: u64,
        service_bps: u64,
        target_fps: u16,
        is_backpressured: bool,
        now: Instant,
    ) -> Option<(u32, u32)> {
        if avg_delta_bytes == 0 || service_bps == 0 {
            return None;
        }
        let fps = f64::from(target_fps.max(1));
        let sustainable_per_frame = (service_bps as f64 / fps).max(1.0);
        let sample = avg_delta_bytes as f64;
        let ewma = match self.ewma_delta_bytes {
            None => sample,
            Some(prev) => prev * 0.65 + sample * 0.35,
        };
        self.ewma_delta_bytes = Some(ewma);

        let cooldown_ready = self
            .last_scale_change_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= ADAPT_COOLDOWN);

        if ewma > sustainable_per_frame * ADAPT_DOWNSCALE_RATIO {
            self.oversize_streak = self.oversize_streak.saturating_add(1);
            self.headroom_streak = 0;
            if cooldown_ready
                && self.oversize_streak >= ADAPT_DOWNSCALE_STREAK
                && self.scale_index + 1 < ADAPTATION_SCALE_PERCENTS.len()
            {
                self.scale_index += 1;
                self.oversize_streak = 0;
                self.last_scale_change_at = Some(now);
                return Some(self.current_encode_dimensions());
            }
        } else if !is_backpressured && ewma < sustainable_per_frame * ADAPT_UPSCALE_RATIO {
            self.headroom_streak = self.headroom_streak.saturating_add(1);
            self.oversize_streak = 0;
            if cooldown_ready
                && self.headroom_streak >= ADAPT_UPSCALE_STREAK
                && self.scale_index > 0
            {
                self.scale_index -= 1;
                self.headroom_streak = 0;
                self.last_scale_change_at = Some(now);
                return Some(self.current_encode_dimensions());
            }
        } else {
            self.oversize_streak = 0;
            self.headroom_streak = 0;
        }
        None
    }
}

/// 单帧落盘所需的完整速率耦合解析结果：排空速率与预算等待门限必须同源，避免两套速率错配。
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResolvedVideoPacing {
    pub(crate) slot_bps: u64,
    pub(crate) budget_bytes: u64,
    pub(crate) effective_kbps: u32,
    pub(crate) strict_relay_pacing: bool,
}

/// 按当前链路快照与目标码率解析统一发送策略：
/// Relay / Connecting 使用速率耦合 80ms 字节预算且不设 16 KiB 地板；DirectLan / DirectWan 保持既有字节窗口与排空调优。
pub(crate) fn resolve_video_pacing(
    link_snap: &ConnectionPathSnapshot,
    active_display_slots: usize,
    configured_target_kbps: u32,
) -> ResolvedVideoPacing {
    let slots = active_display_slots.max(1);
    let slots_u64 = u64::try_from(slots).unwrap_or(u64::MAX);
    let cwnd_bytes = link_snap.path_stats.as_ref().map(|stats| stats.cwnd);
    let is_relay_like = matches!(
        link_snap.path_kind,
        TransportPathKind::Relay | TransportPathKind::Connecting
    );
    let (slot_bps, budget_bytes) = if is_relay_like {
        let pacing = compute_relay_link_pacing(
            link_snap.path_kind,
            link_snap.rtt,
            cwnd_bytes,
            slots,
            configured_target_kbps,
        );
        (pacing.slot_bps, pacing.budget_bytes)
    } else {
        let slot_bps =
            estimate_gop_drain_rate_bps(link_snap.path_kind, link_snap.rtt, cwnd_bytes, slots);
        let (_, max_bytes) = in_flight_budget_for_link(link_snap.path_kind, link_snap.rtt_ms);
        let budget_bytes = ((max_bytes as u64) / slots_u64).max(DIRECT_MIN_IN_FLIGHT_BYTES);
        (slot_bps, budget_bytes)
    };
    let slot_kbps = ((slot_bps.saturating_mul(8)) / 1_000).clamp(1, u64::from(u32::MAX)) as u32;
    let effective_kbps = if configured_target_kbps > 0 {
        nndesk_proto::domain::stream::display_bitrate_kbps(configured_target_kbps, slots)
            .min(slot_kbps)
    } else if is_relay_like || link_snap.path_stats.is_some() {
        slot_kbps
    } else {
        0
    };
    ResolvedVideoPacing {
        slot_bps,
        budget_bytes,
        effective_kbps,
        strict_relay_pacing: is_relay_like,
    }
}

/// 按当前活跃链路路径与实时 RTT 计算 Plane 2 允许的最大并发在途流数与最大未出网字节水位。
///
/// DirectLan / DirectWan 保持既有字节水位；Relay / Connecting 字节水位由默认 ABR 路径上限
/// 代入统一速率耦合策略的 80ms 窗口派生，彻底移除旧 192~384 KiB 固定字节档位。
pub fn in_flight_budget_for_link(path: TransportPathKind, rtt_ms: u32) -> (usize, usize) {
    match path {
        TransportPathKind::DirectLan => (6, 2_048 * 1024),
        TransportPathKind::DirectWan => (5, 768 * 1024),
        TransportPathKind::Relay | TransportPathKind::Connecting => {
            let streams = if rtt_ms >= 400 {
                2
            } else if rtt_ms >= 150 {
                3
            } else {
                4
            };
            let pacing = compute_relay_link_pacing(
                path,
                Duration::from_millis(u64::from(rtt_ms)),
                None,
                1,
                0,
            );
            let budget_bytes = usize::try_from(pacing.budget_bytes).unwrap_or(usize::MAX);
            (streams, budget_bytes)
        }
    }
}
