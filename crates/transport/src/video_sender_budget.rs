//! Plane 2 视频发送端交付反馈句柄、中继上限无锁原子编码与预算暂停中断协调辅助。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::{PathId, VarInt};
use nndesk_protocol::DatagramPacket;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{
    abr_config::RelayCapPolicy,
    multiplexer_sidecar::{MediaRoute, RouteEpochOutcome, run_until_route_epoch},
    video_delivery_feedback::{
        DeliveryFeedbackSample, DeliveryPathIdentity, DeliveryRateBounds,
        VideoDeliveryFeedbackEstimator, to_wire_epoch,
    },
    video_display_hub::DisplaySlotBackpressureHandle,
    video_gop_stream::{ActiveGopStream, DrainingGopSlot},
    video_queue::VideoFrameBacklog,
    video_sender_recovery::SenderRecoveryCoordinator,
};

/// 将 `RelayCapPolicy` 编码为无锁原子值：`0` 表示公共默认 N0（4 Mbps），非零为已归一化的自建上限（kbps）。
///
/// 设计约束：`MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS >= 1_000`，因此零值与合法自定义上限严格互斥，
/// 发送枢纽与各显示槽可零写锁共享同一 `Arc<AtomicU32>`。
pub(crate) fn encode_relay_cap_policy(policy: RelayCapPolicy) -> u32 {
    match policy {
        RelayCapPolicy::PublicDefault => 0,
        RelayCapPolicy::Custom { .. } => policy.normalized().cap_kbps(),
    }
}

/// 将无锁原子编码还原为归一化后的 `RelayCapPolicy`（`0` 回退 `PublicDefault` 4 Mbps 保护线）。
pub(crate) fn decode_relay_cap_policy(raw_kbps: u32) -> RelayCapPolicy {
    if raw_kbps == 0 {
        RelayCapPolicy::PublicDefault
    } else {
        RelayCapPolicy::Custom { cap_kbps: raw_kbps }.normalized()
    }
}

/// 供 Wave 3 `multiplexer*.rs` 注入 `FEAT_VIDEO_DELIVERY_FEEDBACK` 协商状态、反馈包与路径身份的发送端句柄。
#[derive(Clone, Debug)]
pub struct SenderFeedbackHandle {
    display_id: u16,
    estimator: Arc<StdMutex<VideoDeliveryFeedbackEstimator>>,
    relay_cap_policy_kbps: Arc<AtomicU32>,
}

impl SenderFeedbackHandle {
    /// 创建绑定到指定 `display_id` 的交付反馈句柄（初始启用态由特性位协商决定，默认公共中继 4 Mbps 上限）。
    pub fn new(display_id: u16, delivery_feedback_enabled: bool) -> Self {
        Self {
            display_id,
            estimator: Arc::new(StdMutex::new(VideoDeliveryFeedbackEstimator::new(
                delivery_feedback_enabled,
            ))),
            relay_cap_policy_kbps: Arc::new(AtomicU32::new(0)),
        }
    }

    /// 绑定由 `VideoSendHub` 统一持有的无锁中继码率上限原子槽，确保策略热更新即时透传至所有活跃与新建显示槽。
    pub(crate) fn with_relay_cap_policy(mut self, relay_cap_policy_kbps: Arc<AtomicU32>) -> Self {
        self.relay_cap_policy_kbps = relay_cap_policy_kbps;
        self
    }

    /// 更新本句柄关联的中继码率上限策略（内部归一化并编码为无锁 `AtomicU32`）。
    pub fn set_relay_cap_policy(&self, policy: RelayCapPolicy) {
        self.relay_cap_policy_kbps
            .store(encode_relay_cap_policy(policy), Ordering::Release);
    }

    /// 读取当前生效的中继码率上限策略（默认值 `0` 严格映射为 `PublicDefault`）。
    pub fn relay_cap_policy(&self) -> RelayCapPolicy {
        decode_relay_cap_policy(self.relay_cap_policy_kbps.load(Ordering::Acquire))
    }

    /// 按当前活跃中继策略、实时路径类型、RTT 与活跃显示槽数计算单屏 `policy_cap_bps`（字节/秒）。
    ///
    /// 集中维护该换算逻辑，避免发送循环 `sample_rb_bps` 与回归测试各自复制 `/ 8` 和分槽口径导致漂移。
    pub fn policy_cap_bps(
        &self,
        path_kind: nndesk_domain::TransportPathKind,
        rtt_ms: u32,
        active_slots: usize,
    ) -> u64 {
        let slots = active_slots.max(1) as u64;
        let path_cap_bps = u64::from(
            crate::abr_config::AbrConfig::default()
                .with_relay_policy(self.relay_cap_policy())
                .effective_path_bitrate_cap(path_kind, rtt_ms),
        )
        .saturating_mul(1_000)
            / 8;
        (path_cap_bps / slots).max(1)
    }

    /// 记录发送端刚写出的静止保活脉冲帧序号，防止反馈窗口跨越空闲静默期误压塌 `R_b`。
    pub(crate) fn note_keepalive_frame(&self, frame_seq: u64) {
        self.estimator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .note_keepalive_frame(frame_seq);
    }

    /// 记录发送端刚完整写出的线缆字节数以及写前是否存在队列积压或未偿还借债压力。
    pub(crate) fn note_sent_frame(&self, wire_bytes: usize, had_pressure: bool) {
        self.estimator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .note_sent_frame(wire_bytes, had_pressure);
    }

    /// 切换双边 `FEAT_VIDEO_DELIVERY_FEEDBACK` 协商状态；关闭时立即清空估值并回退 `R_0`。
    pub fn set_enabled(&self, delivery_feedback_enabled: bool) {
        self.estimator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_enabled(delivery_feedback_enabled);
    }

    /// 同步完整路径身份（含 native Iroh `PathId`）；任意字段变化均立即失效旧 `R_b`。
    pub fn sync_identity(
        &self,
        route_epoch: u64,
        connection_generation: u64,
        stream_incarnation: u64,
        native_path_id: Option<PathId>,
    ) -> bool {
        let identity = DeliveryPathIdentity {
            route_epoch: to_wire_epoch(route_epoch),
            connection_generation,
            stream_incarnation,
            native_path_id,
            display_id: self.display_id,
        };
        self.estimator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sync_identity(identity)
    }

    /// 返回交付反馈能力是否处于已协商启用态。
    pub(crate) fn is_enabled(&self) -> bool {
        self.estimator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_enabled()
    }

    /// 返回当前路径身份下接收端已单调确认的最大视频帧序号。
    pub(crate) fn confirmed_frame_seq(&self) -> Option<u64> {
        self.estimator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .confirmed_frame_seq()
    }

    /// 吸收接收端回传的 `DatagramPacket::VideoDeliveryFeedback` 数据包。
    pub fn ingest_datagram(&self, packet: &DatagramPacket, now: Instant) -> bool {
        self.ingest_datagram_with_wakeup(packet, now).0
    }

    /// 在同一把估计器锁内吸收反馈包并原子判定 `(rb_updated, seq_advanced)`，避免唤醒竞态。
    pub(crate) fn ingest_datagram_with_wakeup(
        &self,
        packet: &DatagramPacket,
        now: Instant,
    ) -> (bool, bool) {
        let Some(sample) = DeliveryFeedbackSample::from_datagram(packet) else {
            return (false, false);
        };
        let mut estimator = self
            .estimator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prev_seq = estimator.confirmed_frame_seq();
        let rb_updated = estimator.ingest(sample, now);
        let seq_advanced = estimator.confirmed_frame_seq() != prev_seq;
        (rb_updated, seq_advanced)
    }

    /// 主动失效当前 `R_b` 估值与历史采样基线（如显示器重启或路径代次变化）。
    pub fn invalidate(&self) {
        self.estimator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .invalidate();
    }

    /// 计算给定边界约束下的当前生效 `R_b`（字节/秒）。
    pub fn effective_rb_bps(&self, bounds: DeliveryRateBounds, now: Instant) -> u64 {
        self.estimator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .effective_rb_bps(bounds, now)
    }
}


/// 独立短命 `LOSSLESS_STILL` 无损静帧子流被抢占中止专用 `RESET_STREAM` 错误码。
/// 接收端即使在零字节头到达前收到该错误码也静默丢弃，根绝 QUIC `RESET_STREAM` 丢弃已发帧头引发的误报 `RequestIdr`。

/// 预算暂停的单调状态：暂停进入时递增 generation，恢复只清除 paused 而保留 generation。
///
/// 设计原因：watch 会合并快速连续变化，单独的 bool 可能让 `true → false` 完全不可见；
/// 单调代次确保发送协程即使只观察到最终的恢复值，也能识别并清理中间发生过的暂停。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BudgetPauseState {
    pub generation: u64,
    pub paused: bool,
}

impl BudgetPauseState {
    /// 按暂停边界规则计算下一状态：进入暂停递增代次，恢复保持代次不变。
    pub(crate) fn transition(self, next_paused: bool) -> Self {
        if self.paused == next_paused {
            return self;
        }
        Self {
            generation: if next_paused {
                self.generation.saturating_add(1)
            } else {
                self.generation
            },
            paused: next_paused,
        }
    }
}

/// 单屏幕发送协程钩子：在既有背压/码率共享状态外增加预算暂停 watch 接收端，
/// 使显示预算变化可以完整打断阻塞中的打开流、预算等待与帧写入。
pub(crate) struct SenderSlotHooks {
    pub(crate) shared_skip_flag: Arc<AtomicBool>,
    pub(crate) bp_handle: Option<Arc<DisplaySlotBackpressureHandle>>,
    pub(crate) active_slot_count: Arc<AtomicUsize>,
    pub(crate) target_bitrate_kbps: Arc<AtomicU32>,
    pub(crate) budget_pause_rx: watch::Receiver<BudgetPauseState>,
}


/// 发送操作被路由代次或预算暂停打断后的统一结果，保留原操作完成值供既有发送状态机继续处理。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SenderOperationOutcome<T> {
    Completed(T),
    RouteChanged,
    BudgetPaused,
}

/// 等待预算暂停或 generation 前进：常闭且代次未变的通道必须保持 Pending，
/// 避免旧版单元测试使用默认 state 时因发送端 dropped 而空转。
pub(crate) async fn wait_for_budget_pause(
    budget_pause_rx: &mut watch::Receiver<BudgetPauseState>,
    last_pause_generation: u64,
) {
    loop {
        let state = *budget_pause_rx.borrow_and_update();
        if state.paused || state.generation != last_pause_generation {
            return;
        }
        if budget_pause_rx.is_closed() {
            std::future::pending::<()>().await;
        }
        let _ = budget_pause_rx.changed().await;
    }
}

/// 暂停清理后等待恢复：返回最新恢复状态；取消或通道关闭时返回 `None`。
/// 调用方必须比较 generation，若等待期间又发生新暂停，应先回主循环顶部清理最新代次。
pub(crate) async fn wait_for_budget_resume(
    budget_pause_rx: &mut watch::Receiver<BudgetPauseState>,
    shutdown: &CancellationToken,
) -> Option<BudgetPauseState> {
    loop {
        let state = *budget_pause_rx.borrow_and_update();
        if !state.paused {
            return Some(state);
        }
        tokio::select! {
            _ = shutdown.cancelled() => return None,
            result = budget_pause_rx.changed() => {
                if result.is_err() {
                    return None;
                }
            }
        }
    }
}

/// 统一竞争路由代次变化与预算暂停，任何一个先发生都立即丢弃阻塞操作并回到主循环顶部处理。
/// generation 比较覆盖 watch 合并后的 `暂停 → 恢复`，避免最终 paused=false 漏掉清理。
pub(crate) async fn run_until_sender_interrupt<T, F>(
    route: &MediaRoute,
    known_epoch: u64,
    budget_pause_rx: &mut watch::Receiver<BudgetPauseState>,
    last_pause_generation: u64,
    fut: F,
) -> SenderOperationOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    let operation = run_until_route_epoch(route, known_epoch, fut);
    tokio::pin!(operation);
    tokio::select! {
        biased;
        _ = wait_for_budget_pause(budget_pause_rx, last_pause_generation) => SenderOperationOutcome::BudgetPaused,
        outcome = &mut operation => match outcome {
            RouteEpochOutcome::Completed(value) => SenderOperationOutcome::Completed(value),
            RouteEpochOutcome::RouteChanged => SenderOperationOutcome::RouteChanged,
        },
    }
}

/// 采样当前路径的生效交付速率 `R_b`（字节/秒），统一收敛身份同步、cwnd 上限与策略上限。
///
/// 由循环顶、关键帧裁决、写前等待与写后记账复用，确保各阶段借债排空速率口径严格一致。
pub(crate) fn compute_effective_rb_bps(
    fb: &SenderFeedbackHandle,
    snap: &crate::stats::ConnectionPathSnapshot,
    epoch: u64,
    slots: usize,
    slot_bps: u64,
    now: Instant,
) -> u64 {
    let _ = fb.sync_identity(epoch, 0, 0, snap.path_id);
    let cwnd_cap_bps = snap
        .path_stats
        .as_ref()
        .filter(|s| s.cwnd > 0 && !snap.rtt.is_zero())
        .map(|s| ((s.cwnd as f64) / snap.rtt.as_secs_f64().max(0.000_5)).max(1.0) as u64);
    let policy_cap_bps = fb.policy_cap_bps(snap.path_kind, snap.rtt_ms, slots);
    fb.effective_rb_bps(
        DeliveryRateBounds {
            r0_bps: slot_bps,
            policy_cap_bps,
            cwnd_cap_bps,
            aggregate_display_cap_bps: None,
        },
        now,
    )
}

/// 采样当前发送槽是否存在排队积压或未偿还序列化借债，供交付反馈区分应用受限与真实链路饱和。
pub(crate) fn sample_send_pressure(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    active_gop: Option<&ActiveGopStream>,
    now: Instant,
    slot_bps: u64,
) -> bool {
    let backlog_non_empty = !backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_empty();
    let unsent = active_gop.map_or(0, |gop| gop.estimator.estimated_unsent_bytes(now, slot_bps));
    backlog_non_empty || unsent > 0
}

/// 预算打断时立即 reset 当前活跃 GOP，并保留已出队关键帧的恢复需求。
///
/// 设计约束：即使 `open_uni` 尚未创建 `active_gop`，当前帧是关键帧也必须记录 reset 需求；
/// 不能让“尚未写出修复 IDR”在恢复准备阶段被误判为无需恢复。
pub(crate) fn reset_active_gop_for_budget_pause(
    active_gop: &mut Option<ActiveGopStream>,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    reset_code: VarInt,
    frame_is_keyframe: bool,
) {
    let had_active_gop = if let Some(old) = active_gop.take() {
        old.reset_corrupted(reset_code);
        true
    } else {
        false
    };
    if had_active_gop || frame_is_keyframe {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_budget_pause_reset();
    }
}

/// 分组活跃/排空 GOP 的可变引用，避免预算清理入口因代次参数而膨胀到难以调用的程度。
type BudgetPauseGops<'a> = (&'a mut Option<ActiveGopStream>, &'a mut DrainingGopSlot);

/// 预算暂停的统一清理：reset 旧活跃/排空 GOP、清理旧代次队列与 deferred/IDR 状态，并归零背压滞留。
/// hub 已武装恢复时保留水印后的新帧，直接 sender 路径则完整清空并锁定暂停水印。
pub(crate) fn cleanup_budget_pause(
    gops: BudgetPauseGops<'_>,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    recovery: &mut SenderRecoveryCoordinator,
    shared_skip_flag: &AtomicBool,
    bp_handle: Option<&Arc<DisplaySlotBackpressureHandle>>,
    reset_code: VarInt,
    target_generation: u64,
) {
    let (active_gop, draining_gop) = gops;
    reset_active_gop_for_budget_pause(active_gop, backlog, reset_code, false);
    draining_gop.reset_on_shutdown(reset_code);
    backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .cleanup_budget_pause_for_generation(target_generation);
    recovery.on_budget_paused(shared_skip_flag);
    if let Some(bp) = bp_handle {
        bp.report_lag(Duration::ZERO);
    }
}

/// 预算恢复的统一重建：只有尚未消费的暂停水印才在这里补武装，避免覆盖 hub 已固定的历史阈值。
///
/// 设计约束：已经存在修复 IDR 或参考链已经恢复时不重置需求状态；仍需恢复且尚未进入跳过态时才
/// 重置并唤醒一次 IDR 需求，重复恢复通知不会产生回调风暴。hub 的恢复帧保护标记留给主循环顶部
/// 核对最新 generation；直接 sender 自行武装后无需再修改 hub 的代次绑定标记。
pub(crate) fn prepare_budget_resume(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    recovery: &mut SenderRecoveryCoordinator,
    shared_skip_flag: &AtomicBool,
    now: Instant,
) {
    let recovery_needed = {
        let mut guard = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let had_paused_watermark = guard.has_paused_watermark();
        let reset_demand = guard.take_drop_idr_demand();
        if had_paused_watermark {
            guard.arm_resume_reference_chain();
        } else if reset_demand {
            // reset 后补断链但不抬高已有阈值，避免早到修复 IDR 被自己抬高的 max_seen 误杀。
            guard.arm_budget_reset_reference_chain();
        }
        let needed = guard.needs_resume_keyframe();
        let _ = guard.take_drop_idr_demand();
        needed
    };
    if recovery_needed {
        if recovery.idr_state().is_skipping_deltas() {
            shared_skip_flag.store(true, Ordering::Release);
        } else {
            recovery.on_budget_resumed(now, shared_skip_flag);
        }
    }
}

