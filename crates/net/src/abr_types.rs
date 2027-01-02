//! 自适应码率控制器（ABR）共享值对象与决策上下文类型。
//!
//! @author kongweiguang

use std::time::Instant;

use iroh::endpoint::PathId;
use nndesk_session_core::ports::transport::PeerConnectionStats;

/// 采样到的实时链路拥塞等级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CongestionLevel {
    Healthy,
    Mild,
    Severe,
}

/// 单次 ABR 决策的主要原因，便于遥测日志与性能面板归因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbrAdjustmentReason {
    Initial,
    Throttled,
    PathChanged,
    SevereCongestion,
    MildCongestion,
    QueueBackpressure,
    AdditiveRecovery,
    /// 桌面静止或仅发送 1~2fps 静态保活脉冲帧时冻结加性探测，防止静置期间盲目推满码率。
    IdleHold,
    Steady,
}

/// 喂给 ABR 控制器的单次实时网络与队列观测样本。
#[derive(Clone, Debug, PartialEq)]
pub struct AbrSample {
    pub stats: PeerConnectionStats,
    pub dropped_video_frames: u64,
    pub sampled_at: Instant,
}

/// 喂给 ABR 控制器的高精度微秒浮点 RTT、滑动最小 RTT 窗口、QUIC `PathId` 与媒体发送活跃度上下文。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AbrLinkActivity {
    pub rtt_ms_f32: Option<f32>,
    pub window_min_rtt_ms: Option<f32>,
    pub baseline_min_rtt_ms: Option<f32>,
    /// 产生 `window_min_rtt_ms` / `baseline_min_rtt_ms` 时的原始采样 RTT（用于识别 WebRTC P2P 外部覆写 `rtt_ms_f32`）。
    pub windows_source_rtt_ms: Option<f32>,
    pub quic_path_id: Option<PathId>,
    pub window_sent_packets: Option<u64>,
    pub regular_video_frames_sent: u64,
    pub keepalive_frames_sent: u64,
    pub delta_stream_resets: u64,
}

impl AbrLinkActivity {
    /// 构造常规活跃运动窗口的采样上下文。
    pub const fn active_motion(
        rtt_ms_f32: f32,
        window_sent_packets: u64,
        regular_video_frames_sent: u64,
    ) -> Self {
        Self {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_min_rtt_ms: None,
            baseline_min_rtt_ms: None,
            windows_source_rtt_ms: None,
            quic_path_id: None,
            window_sent_packets: Some(window_sent_packets),
            regular_video_frames_sent,
            keepalive_frames_sent: 0,
            delta_stream_resets: 0,
        }
    }

    /// 构造完全静默或仅含 1~2fps 静态保活脉冲帧的空闲窗口上下文。
    pub const fn idle_or_keepalive(
        rtt_ms_f32: f32,
        window_sent_packets: u64,
        keepalive_frames_sent: u64,
    ) -> Self {
        Self {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_min_rtt_ms: None,
            baseline_min_rtt_ms: None,
            windows_source_rtt_ms: None,
            quic_path_id: None,
            window_sent_packets: Some(window_sent_packets),
            regular_video_frames_sent: 0,
            keepalive_frames_sent,
            delta_stream_resets: 0,
        }
    }

    /// 链式附加当前活跃 QUIC 路径标识（用于在同 `TransportPathKind` 物理网卡切换时立即重置 RTT 基线）。
    pub const fn with_quic_path_id(mut self, path_id: PathId) -> Self {
        self.quic_path_id = Some(path_id);
        self
    }

    /// 链式附加高频采样器计算的 `1s` 短窗最小 RTT 与 `20s` 基线最小 RTT，并锚定采样源 RTT。
    pub const fn with_rtt_windows(
        mut self,
        window_min_rtt_ms: f32,
        baseline_min_rtt_ms: f32,
    ) -> Self {
        self.window_min_rtt_ms = Some(window_min_rtt_ms);
        self.baseline_min_rtt_ms = Some(baseline_min_rtt_ms);
        self.windows_source_rtt_ms = self.rtt_ms_f32;
        self
    }
}

/// ABR 控制器输出的平滑码率与帧率建议。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AbrDecision {
    pub recommended_bitrate_kbps: u32,
    pub recommended_fps: u16,
    pub congestion_level: CongestionLevel,
    pub should_request_idr: bool,
    pub reason: AbrAdjustmentReason,
}

pub(crate) struct CongestionSignals {
    pub(crate) standing_queue_delay_ms: f32,
    pub(crate) instant_loss_pct: f32,
    pub(crate) delta_dropped: u64,
    pub(crate) delta_stream_resets: u64,
    pub(crate) is_idle_window: bool,
}

pub(crate) struct BitrateEvalCtx<'a> {
    pub(crate) congestion: CongestionLevel,
    pub(crate) signals: &'a CongestionSignals,
    pub(crate) path_changed: bool,
    pub(crate) path_upgraded: bool,
    pub(crate) sampled_at: Instant,
    pub(crate) cap_kbps: f32,
    pub(crate) effective_rtt_u32: u32,
}
