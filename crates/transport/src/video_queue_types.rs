//! Plane 2 视频零积压调度队列的配置、指标与入出队结果类型定义。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use bytes::Bytes;
use nndesk_protocol::{FrameFlags, VideoFrameHeader};

/// 默认视频待发队列上限：最多保留 4 帧（容忍 30fps 下约 130ms 瞬时抖动，避免误丢 P 帧破坏参考链）。
pub const DEFAULT_MAX_PENDING_VIDEO_FRAMES: usize = 4;
/// 默认单帧视频发送超时预算（毫秒），超时触发流 `reset()` 防止陈旧帧阻塞新帧。
pub const DEFAULT_VIDEO_FRAME_TIMEOUT: Duration = Duration::from_millis(120);

pub(crate) const MAX_DELTA_BUDGET: Duration = Duration::from_millis(2_500);
pub(crate) const RELAY_MIN_KEYFRAME_BUDGET: Duration = Duration::from_millis(2_500);
pub(crate) const FIRST_FRAME_SLOW_LINK_MIN_BUDGET: Duration = Duration::from_millis(6_000);
pub(crate) const MAX_KEYFRAME_BUDGET: Duration = Duration::from_secs(8);
pub(crate) const SLOW_LINK_RTT_THRESHOLD: Duration = Duration::from_millis(40);
/// 触发按帧字节体积动态放宽传输预算的大关键帧门槛（64 KiB），保护 4K / 高纹理 IDR 不被窄预算腰斩。
pub(crate) const LARGE_KEYFRAME_THRESHOLD_BYTES: usize = 64 * 1024;
pub(crate) const LAN_CONSERVATIVE_IDR_KBPS: u64 = 8_000;
pub(crate) const WAN_CONSERVATIVE_IDR_KBPS: u64 = 4_000;
pub(crate) const RELAY_CONSERVATIVE_IDR_KBPS: u64 = 1_500;
pub(crate) const LAN_AWDL_KEYFRAME_MARGIN: Duration = Duration::from_millis(180);

/// Plane 2 视频零积压队列配置。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoQueueConfig {
    pub max_pending_frames: usize,
    pub frame_timeout: Duration,
    pub keyframe_timeout_multiplier: u32,
}

impl Default for VideoQueueConfig {
    /// 返回面向低延迟桌面串流的默认配置（深度 4 帧、120ms 超时、关键帧 2 倍保护预算）。
    fn default() -> Self {
        Self {
            max_pending_frames: DEFAULT_MAX_PENDING_VIDEO_FRAMES,
            frame_timeout: DEFAULT_VIDEO_FRAME_TIMEOUT,
            keyframe_timeout_multiplier: 2,
        }
    }
}

/// Plane 2 视频队列运行期可观测指标，供 ABR 反馈与拥塞测试精确断言。
///
/// 严格区分真实拥塞丢帧（积压溢出、超时过期、慢流中止）、新 IDR 主动替换旧参考链的正常清理
/// （`superseded_by_keyframe_frames`）与 1~2fps 静态保活脉冲帧（`sent_keepalive_frames`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VideoQueueMetrics {
    pub enqueued_frames: u64,
    pub sent_frames: u64,
    pub sent_keepalive_frames: u64,
    pub dropped_backlog_frames: u64,
    pub dropped_expired_frames: u64,
    pub reset_in_flight_streams: u64,
    pub superseded_by_keyframe_frames: u64,
    pub received_reset_streams: u64,
    /// 独立的参考链断裂事件数（每段断链仅计 1 次，避免把级联抑制的依赖 P 帧误计为多次网络丢包）。
    pub gop_chain_incidents: u64,
    /// 参考链断裂后被抑制/丢弃的依赖 P 帧数。
    pub dependent_skipped_frames: u64,
    /// 持续背压下在采集阶段主动跳过的帧数（与网络丢包严格分离）。
    pub capture_skipped_frames: u64,
    /// 持续背压下在编码前主动跳过的帧数（与网络丢包严格分离）。
    pub encoder_skipped_frames: u64,
}

impl VideoQueueMetrics {
    /// 返回发送侧因真实拥塞（队列溢出、超时过期或慢流中断）丢弃的视频帧总数，供 ABR 感知拥塞背压；
    /// 刻意不包含新 IDR 主动淘汰旧 P 帧的正常参考链刷新计数。
    pub fn total_send_drops(&self) -> u64 {
        self.dropped_backlog_frames
            .saturating_add(self.dropped_expired_frames)
            .saturating_add(self.reset_in_flight_streams)
    }

    /// 返回面向 ABR 的独立网络拥塞/断链信号数：以 `gop_chain_incidents` 与 `reset_in_flight_streams`
    /// 为准，绝不把级联抑制的 `dependent_skipped_frames`、采集/编码跳过或 IDR 正常替代放大为网络丢包。
    pub fn total_network_loss_signals(&self) -> u64 {
        self.gop_chain_incidents
            .saturating_add(self.reset_in_flight_streams)
    }

    /// 返回累计发送成功的常规运动视频帧数（总已发帧扣除静态保活脉冲帧）。
    pub fn regular_sent_frames(&self) -> u64 {
        self.sent_frames.saturating_sub(self.sent_keepalive_frames)
    }

    /// 饱和累加另一组指标：多屏分槽发送时把各屏幕（含已退役屏幕）计数聚合成连接级单调指标，
    /// 保证 ABR 游标增量永不因槽位回收而倒退。
    pub fn accumulate(&mut self, other: &VideoQueueMetrics) {
        self.enqueued_frames = self.enqueued_frames.saturating_add(other.enqueued_frames);
        self.sent_frames = self.sent_frames.saturating_add(other.sent_frames);
        self.sent_keepalive_frames = self
            .sent_keepalive_frames
            .saturating_add(other.sent_keepalive_frames);
        self.dropped_backlog_frames = self
            .dropped_backlog_frames
            .saturating_add(other.dropped_backlog_frames);
        self.dropped_expired_frames = self
            .dropped_expired_frames
            .saturating_add(other.dropped_expired_frames);
        self.reset_in_flight_streams = self
            .reset_in_flight_streams
            .saturating_add(other.reset_in_flight_streams);
        self.superseded_by_keyframe_frames = self
            .superseded_by_keyframe_frames
            .saturating_add(other.superseded_by_keyframe_frames);
        self.received_reset_streams = self
            .received_reset_streams
            .saturating_add(other.received_reset_streams);
        self.gop_chain_incidents = self
            .gop_chain_incidents
            .saturating_add(other.gop_chain_incidents);
        self.dependent_skipped_frames = self
            .dependent_skipped_frames
            .saturating_add(other.dependent_skipped_frames);
        self.capture_skipped_frames = self
            .capture_skipped_frames
            .saturating_add(other.capture_skipped_frames);
        self.encoder_skipped_frames = self
            .encoder_skipped_frames
            .saturating_add(other.encoder_skipped_frames);
    }
}

/// 发送循环周期维护结果：单次队列锁内完成过期修剪、断链需求消费与调度快照采集。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SenderQueueMaintenance {
    /// 本次维护后是否存在需要驱动恢复回调的参考链断裂需求。
    pub chain_broken: bool,
    pub is_empty: bool,
    pub oldest_pending_lag: Duration,
    pub first_idr_stream_draining: bool,
}

/// 发送侧一次原子出队的结果：同时给出帧、断链恢复裁决与最新排队滞留快照。
#[derive(Clone, Debug)]
pub struct SenderDequeueOutcome {
    /// 本次弹出的待发帧（队列为空或全部过期时为 `None`）。
    pub frame: Option<(QueuedVideoFrame, bool)>,
    /// 本次出队或过期修剪产生了新的断链需求且弹出的关键帧不足以修复链时为 `true`；
    /// 调用方必须疏散在途 GoP 并向发送端 IDR 需求状态机报告断链。
    pub chain_broken: bool,
    /// 弹出的关键帧是否真正满足修复阈值并已确认清除队列断链状态。
    pub keyframe_repairs_chain: bool,
    /// 出队完成后队首最旧待发帧的当前滞留时长。
    pub oldest_pending_lag: Duration,
}

/// 队列中等待发送的单帧编码视频数据。
#[derive(Clone, Debug)]
pub struct QueuedVideoFrame {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
    pub enqueued_at: Instant,
}

impl QueuedVideoFrame {
    /// 判断该待发帧是否为需要优先保护的 IDR 关键帧。
    pub fn is_keyframe(&self) -> bool {
        (self.header.flags & FrameFlags::KEY_FRAME) != 0
    }

    /// 判断该待发帧是否携带协议层 `FrameFlags::STILL_KEEPALIVE` 静态保活重复 P 帧标志。
    pub fn is_still_keepalive(&self) -> bool {
        (self.header.flags & FrameFlags::STILL_KEEPALIVE) != 0
    }

    /// 判断该待发帧是否为非参考无损静态补帧（可被新运动帧无损抢占且绝不标断链）。
    pub fn is_lossless_still(&self) -> bool {
        (self.header.flags & FrameFlags::LOSSLESS_STILL) != 0
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PendingVideoEntry {
    pub(crate) frame: QueuedVideoFrame,
    pub(crate) is_keepalive: bool,
    /// 入队时所属的路由代次，供路由切换时精准淘汰旧 epoch 待发帧。
    pub(crate) route_epoch: u64,
}

