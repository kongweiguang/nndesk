//! 基于双单调递增队列维护 `1s` 短滑动窗口最小 RTT 与 `20s` 基线最小 RTT 的抗无线抖动追踪器。
//!
//! 设计原因与取舍：
//! - macOS Wi-Fi AWDL 每 `524ms` 周期性离信道约 `90ms`，仅抬高部分采样点的瞬时 RTT，不会抬高 `1s` 窗口内的最小 RTT；
//! - 真实链路过载引发的持续排队膨胀（Bufferbloat）在超过 `1s` 窗口后会整体抬升全部样本，使 `window_min_rtt - baseline_min_rtt`
//!   精确暴露真实驻留排队延迟；
//! - 采用双单调递增双端队列（Monotonic Deque），单次插入与过期淘汰均摊时间复杂度为 $O(1)$。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// 抗 Wi-Fi AWDL（每 524ms 离信道 ~90ms）的短滑动最小 RTT 窗口（1 秒）。
pub const SHORT_MIN_RTT_WINDOW: Duration = Duration::from_millis(1_000);

/// 链路物理传播基线最小 RTT 滑动窗口（20 秒）：淘汰陈旧极低值以适应缓慢路由漂移。
pub const BASELINE_MIN_RTT_WINDOW: Duration = Duration::from_secs(20);

/// 双窗口最小 RTT 滑动滤波器（供 `ConnectionStatsTracker` 高频采样与 `AbrController` 独立采样共同复用）。
#[derive(Clone, Debug, Default)]
pub struct SlidingMinRttTracker {
    short_window: VecDeque<(Instant, f32)>,
    baseline_window: VecDeque<(Instant, f32)>,
}

impl SlidingMinRttTracker {
    /// 创建预分配小容量双端队列的双窗口最小 RTT 追踪器。
    pub fn new() -> Self {
        Self {
            short_window: VecDeque::with_capacity(16),
            baseline_window: VecDeque::with_capacity(64),
        }
    }

    /// 在 QUIC `path_id` 或 `TransportPathKind` 切换时立即清空两个滑动窗口，
    /// 消除同为 `DirectLan`（有线切 Wi-Fi）时旧有线亚毫秒基线残留导致的 34.5 秒虚假拥塞锁死。
    pub fn reset(&mut self) {
        self.short_window.clear();
        self.baseline_window.clear();
    }

    /// 喂入单次采样时刻与微秒精度浮点毫秒 RTT，返回更新后的 `(window_min_rtt_ms, baseline_min_rtt_ms)`。
    pub fn observe(&mut self, now: Instant, rtt_ms: f32) -> (Option<f32>, Option<f32>) {
        Self::prune_expired(&mut self.short_window, now, SHORT_MIN_RTT_WINDOW);
        Self::prune_expired(&mut self.baseline_window, now, BASELINE_MIN_RTT_WINDOW);
        if rtt_ms > 0.0 && rtt_ms.is_finite() {
            Self::push_monotonic(&mut self.short_window, now, rtt_ms);
            Self::push_monotonic(&mut self.baseline_window, now, rtt_ms);
        }
        (self.window_min_rtt_ms(), self.baseline_min_rtt_ms())
    }

    /// 返回最近 `1s` 短滑动窗口内观测到的最小 RTT（毫秒）。
    pub fn window_min_rtt_ms(&self) -> Option<f32> {
        self.short_window.front().map(|&(_, rtt)| rtt)
    }

    /// 返回最近 `20s` 基线滑动窗口内观测到的最小物理基线 RTT（毫秒）。
    pub fn baseline_min_rtt_ms(&self) -> Option<f32> {
        self.baseline_window.front().map(|&(_, rtt)| rtt)
    }

    /// 返回滤除周期性无线离信道毛刺后的持续排队延迟 `max(0, window_min_rtt_ms - baseline_min_rtt_ms)`。
    pub fn standing_queue_delay_ms(&self) -> f32 {
        match (self.window_min_rtt_ms(), self.baseline_min_rtt_ms()) {
            (Some(win_min), Some(base_min)) => (win_min - base_min).max(0.0),
            _ => 0.0,
        }
    }

    /// 从单调队列头部剔除超出滑动时间窗 `window` 的过期 RTT 样本，防止陈旧极小值永久锁死最小值。
    fn prune_expired(queue: &mut VecDeque<(Instant, f32)>, now: Instant, window: Duration) {
        while let Some(&(ts, _)) = queue.front() {
            if now.saturating_duration_since(ts) > window {
                let _ = queue.pop_front();
            } else {
                break;
            }
        }
    }

    /// 按单调递增序向队尾压入新 RTT 样本：淘汰所有时间戳更早且 RTT 不小于当前值的主导劣样本，维持队首恒为窗口最小值。
    fn push_monotonic(queue: &mut VecDeque<(Instant, f32)>, now: Instant, rtt_ms: f32) {
        while let Some(&(_, back_rtt)) = queue.back() {
            if back_rtt >= rtt_ms {
                let _ = queue.pop_back();
            } else {
                break;
            }
        }
        queue.push_back((now, rtt_ms));
    }
}
