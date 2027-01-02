//! 统一被控端媒体核心状态机（`HostMediaCore`）：
//! 收敛 `host_runner`、`win_vram_host` 与 `mac_vram_host` 中重复维护的
//! 帧间隔限速、静帧保活、IDR 武装、光标采集代次与尺寸签名状态。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use super::{
    StillPacingTracker,
    dispatch::{EncoderPipelineShape, target_frame_interval, track_captured_dimensions},
};
use crate::pipeline::still_refinement::StillRefinementTracker;

/// 跨 CPU / WinVRAM / MacVRAM 三条管线复用的核心媒体节奏与代次状态。
pub(crate) struct HostMediaCore {
    pub(crate) frame_interval: Duration,
    pub(crate) captured_dimensions: Option<(u32, u32)>,
    pub(crate) last_pipeline_shape: Option<EncoderPipelineShape>,
    pub(crate) cursor_capture_epoch: u64,
    pub(crate) awaiting_cursor_epoch_frame: bool,
    pub(crate) pending_idr_reencode: bool,
    pub(crate) idr_non_keyframe_attempts: u8,
    pub(crate) still_pacing: StillPacingTracker,
    pub(crate) still_refinement: StillRefinementTracker,
}

impl HostMediaCore {
    /// 构造与指定目标帧率、保活周期、无损补帧冷却及初始光标代次对齐的核心状态机。
    pub(crate) fn new(
        target_fps: u16,
        keepalive_interval: Duration,
        still_refinement_cooldown: Duration,
        initial_cursor_epoch: u64,
        now: Instant,
    ) -> Self {
        Self {
            frame_interval: target_frame_interval(target_fps),
            captured_dimensions: None,
            last_pipeline_shape: None,
            cursor_capture_epoch: initial_cursor_epoch,
            awaiting_cursor_epoch_frame: false,
            pending_idr_reencode: true,
            idr_non_keyframe_attempts: 0,
            still_pacing: StillPacingTracker::new(keepalive_interval, now),
            still_refinement: StillRefinementTracker::new(still_refinement_cooldown, now),
        }
    }

    /// 以初始编码器管线形状预填 `last_pipeline_shape`（如 macOS 零拷贝初始化）。
    #[cfg(target_os = "macos")]
    pub(crate) fn with_initial_shape(mut self, shape: EncoderPipelineShape) -> Self {
        self.last_pipeline_shape = Some(shape);
        self
    }

    /// 武装下一帧强制 IDR 回补。
    pub(crate) fn arm_idr(&mut self) {
        self.pending_idr_reencode = true;
        self.idr_non_keyframe_attempts = 0;
    }

    /// 切入新的光标采集代次：清空待编缓存节奏并等待真实新帧。
    pub(crate) fn begin_cursor_epoch(&mut self, epoch: u64, now: Instant) {
        self.cursor_capture_epoch = epoch;
        self.awaiting_cursor_epoch_frame = true;
        self.still_pacing.on_reset();
        self.still_refinement.on_reset(now);
        self.arm_idr();
    }

    /// 复位切屏涉及的旧尺寸、静帧节奏并武装 IDR。
    pub(crate) fn reset_display_switch(&mut self, now: Instant) {
        self.captured_dimensions = None;
        self.still_pacing.on_reset();
        self.still_refinement.on_reset(now);
        self.arm_idr();
    }

    /// 记录实测帧尺寸并在发生流中跳变时自动武装 IDR。
    pub(crate) fn observe_dimensions(&mut self, width: u32, height: u32) -> bool {
        let changed = track_captured_dimensions(
            &mut self.captured_dimensions,
            &mut self.last_pipeline_shape,
            width,
            height,
        );
        if changed {
            self.still_pacing.on_reset();
            self.arm_idr();
        }
        changed
    }

    /// 记录真实动态运动帧落地，刷新静帧收敛与无损补帧计时器。
    pub(crate) fn on_motion_frame(&mut self, now: Instant) {
        self.awaiting_cursor_epoch_frame = false;
        self.still_pacing.on_motion_frame(now);
        self.still_refinement.on_motion_frame(now);
    }

    /// 更新目标帧率对应的期望帧间隔。
    #[allow(dead_code)]
    pub(crate) fn set_target_fps(&mut self, target_fps: u16) {
        self.frame_interval = target_frame_interval(target_fps);
    }
}
