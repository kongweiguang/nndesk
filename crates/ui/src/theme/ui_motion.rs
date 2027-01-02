//! 短过渡时长常量与减动效门禁，不持有任何业务状态、不直接调用平台 FFI。
//!
//! 统一遵守 `design.md` §3.2 的 `140ms` 过渡基准，并优先服从 GPUI 减动效偏好与应用设置。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

/// 跨主控制台与远程会话窗口共用的短过渡时长（`140ms`）。
pub const UI_TRANSITION_DURATION: Duration = Duration::from_millis(140);

/// 结合 GPUI 系统 `reduce_motion` 与用户设置判断是否允许播放非必要过渡动效。
pub const fn motion_allowed(system_reduce_motion: bool, user_reduce_motion: bool) -> bool {
    !system_reduce_motion && !user_reduce_motion
}

/// 轻量不透明度入场过渡计时器：只改变透明度，不参与布局测量或阻塞业务回执。
#[derive(Clone, Copy, Debug, Default)]
pub struct OpacityTransition {
    from: f32,
    to: f32,
    started_at: Option<Instant>,
    duration: Duration,
}

impl OpacityTransition {
    /// 启动一次短过渡；当减动效生效或目标已到位时直接落位而不请求额外帧。
    pub fn start(&mut self, from: f32, to: f32, allow_motion: bool, now: Instant) {
        let clamped_from = from.clamp(0.0, 1.0);
        let clamped_to = to.clamp(0.0, 1.0);
        if !allow_motion || (clamped_from - clamped_to).abs() <= f32::EPSILON {
            self.from = clamped_to;
            self.to = clamped_to;
            self.started_at = None;
            self.duration = Duration::ZERO;
            return;
        }
        self.from = clamped_from;
        self.to = clamped_to;
        self.started_at = Some(now);
        self.duration = UI_TRANSITION_DURATION;
    }

    /// 立即结算到目标透明度并停止动画，用于隐藏、切页或开启减动效时即时落位。
    pub fn settle(&mut self, value: f32) {
        let clamped = value.clamp(0.0, 1.0);
        self.from = clamped;
        self.to = clamped;
        self.started_at = None;
        self.duration = Duration::ZERO;
    }

    /// 计算当前时刻的三次缓出不透明度。
    pub fn value(&self, now: Instant) -> f32 {
        let Some(started_at) = self.started_at else {
            return self.to;
        };
        if self.duration.is_zero() {
            return self.to;
        }
        let elapsed = now.saturating_duration_since(started_at).as_secs_f32();
        let linear = (elapsed / self.duration.as_secs_f32()).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - linear).powi(3);
        self.from + (self.to - self.from) * eased
    }

    /// 返回过渡是否仍在运行，便于视图仅在必要时请求下一帧重绘。
    pub fn is_running(&self, now: Instant) -> bool {
        self.started_at
            .is_some_and(|started| now.saturating_duration_since(started) < self.duration)
    }
}
