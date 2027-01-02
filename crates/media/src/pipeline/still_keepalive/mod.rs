//! 被控端画面动转静 30fps 画质收敛、1~2fps 超低体积静态保活脉冲 P 帧状态机
//! 与首帧 `WAIT_TIMEOUT` 初始桌面快照兜底合成模块（已拆分为 `counters` / `dispatch` / `core` 子模块）。
//!
//! @author kongweiguang

pub(crate) mod core;
mod counters;
mod dispatch;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nndesk_session_core::ports::media::{CapturedFrame, DisplayInfo, PixelFormat, ScreenCapturer};

pub(crate) use self::core::HostMediaCore;
pub use self::counters::HostMediaStats;
pub(crate) use self::counters::SharedHostCounters;
pub(crate) use self::dispatch::{
    EncoderPipelineShape, LosslessStillDispatchInput, PacketDispatchInput, PacketDispatchOutcome,
    dispatch_encoded_packet, dispatch_lossless_still_packet,
    pin_reconfigure_to_captured_dimensions, sleep_for_frame_pacing, target_frame_interval,
};
use crate::frame_pool::FrameBufferPool;

/// 画面从动态转为静止后自动补编的最大细化 P 帧数量。
pub const STILL_FRAME_REFINEMENT_COUNT: u8 = 6;
/// 画面由动转静后的 30fps 文字清晰度 QP 收敛间隔（33ms）。
pub const STILL_FRAME_REFINEMENT_INTERVAL: Duration = Duration::from_millis(33);
/// 静帧细化提前收敛门槛（字节）。
pub const STILL_REFINEMENT_CONVERGED_BYTES: usize = 2_048;
/// 默认静态保活重复 P 帧发送间隔（750ms ≈ 1.33fps）。
pub const DEFAULT_STILL_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(750);

/// 结合两级稀疏缓存行指纹与脏矩形包围盒比对两帧像素是否完全一致（100x+ 提速）。
pub fn frames_visually_identical(prev: &CapturedFrame, curr: &CapturedFrame) -> bool {
    crate::capture::dirty_region::frames_visually_identical_fast(prev, curr)
}

/// 采集返回 `Unchanged` 时媒体循环应执行的动作决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnchangedEncodeAction {
    /// 启动、切屏或 `AccessLost` 后尚无静帧缓存，立即合成初始快照并强制编码首帧 IDR。
    BootstrapInitialSnapshotIdr,
    /// 静止期间收到 `RequestIdr`，立即复用现有静帧缓存 `0ms` 重编 IDR 关键帧。
    ImmediateIdrFromCache,
    /// 动转静初期按 30fps 补编常规细化 P 帧。
    RefinementPFrame,
    /// 细化收敛后按 1~2fps 发送带 `FrameFlags::STILL_KEEPALIVE` 的重复 P 帧。
    KeepalivePFrame,
    /// 当前无需补编，继续低功耗休眠。
    IdleNoop,
}

/// 跨帧维护动转静细化、静态保活节拍与单调递增微秒时间戳的状态机。
#[derive(Clone, Debug)]
pub struct StillPacingTracker {
    has_emitted_initial_frame: bool,
    refinements_left: u8,
    in_keepalive: bool,
    keepalive_interval: Duration,
    last_encoded_at: Instant,
    last_timestamp_us: u64,
}

impl StillPacingTracker {
    /// 创建指定保活周期的静帧收敛与脉冲保活状态机。
    pub fn new(keepalive_interval: Duration, now: Instant) -> Self {
        Self {
            has_emitted_initial_frame: false,
            refinements_left: 0,
            in_keepalive: false,
            keepalive_interval,
            last_encoded_at: now,
            last_timestamp_us: 0,
        }
    }

    /// 返回当前是否已收敛进入 1~2fps 静态保活脉冲阶段。
    pub const fn is_in_keepalive(&self) -> bool {
        self.in_keepalive
    }

    /// 推进并返回严格单调递增的帧微秒时间戳。
    pub fn next_monotonic_timestamp_us(&mut self, candidate_us: u64) -> u64 {
        let base = if candidate_us == 0 {
            now_unix_micros_fallback()
        } else {
            candidate_us
        };
        let next = if base <= self.last_timestamp_us {
            self.last_timestamp_us.saturating_add(1_000)
        } else {
            base
        };
        self.last_timestamp_us = next;
        next
    }

    /// 生成用于重编缓存静帧的新鲜单调微秒时间戳。
    pub fn fresh_reencode_timestamp_us(&mut self) -> u64 {
        self.next_monotonic_timestamp_us(now_unix_micros_fallback())
    }

    /// 记录成功编码了一帧真实动态桌面帧，重置 30fps 细化轮数并退出保活态。
    pub fn on_motion_frame(&mut self, now: Instant) {
        self.has_emitted_initial_frame = true;
        self.refinements_left = STILL_FRAME_REFINEMENT_COUNT;
        self.in_keepalive = false;
        self.last_encoded_at = now;
    }

    /// 在切屏、设备重建或 `AccessLost` 时重置状态。
    pub fn on_reset(&mut self) {
        self.has_emitted_initial_frame = false;
        self.refinements_left = 0;
        self.in_keepalive = false;
    }

    /// 在采集返回 `Unchanged` 时裁决本轮应当执行的编码动作。
    pub fn poll_unchanged_action(
        &self,
        pending_idr: bool,
        has_cached_frame: bool,
        now: Instant,
    ) -> UnchangedEncodeAction {
        if !has_cached_frame {
            return if !self.has_emitted_initial_frame || pending_idr {
                UnchangedEncodeAction::BootstrapInitialSnapshotIdr
            } else {
                UnchangedEncodeAction::IdleNoop
            };
        }
        if pending_idr {
            return UnchangedEncodeAction::ImmediateIdrFromCache;
        }
        let elapsed = now.saturating_duration_since(self.last_encoded_at);
        if self.refinements_left > 0 {
            return if elapsed >= STILL_FRAME_REFINEMENT_INTERVAL {
                UnchangedEncodeAction::RefinementPFrame
            } else {
                UnchangedEncodeAction::IdleNoop
            };
        }
        if !self.keepalive_interval.is_zero() && elapsed >= self.keepalive_interval {
            return UnchangedEncodeAction::KeepalivePFrame;
        }
        UnchangedEncodeAction::IdleNoop
    }

    /// 记录完成了初始桌面快照 IDR 或静止期缓存 IDR 重编。
    pub fn complete_idr_dispatch(&mut self, start_refinement: bool, now: Instant) {
        self.has_emitted_initial_frame = true;
        self.last_encoded_at = now;
        if start_refinement {
            self.refinements_left = STILL_FRAME_REFINEMENT_COUNT;
            self.in_keepalive = false;
        } else if self.refinements_left == 0 {
            self.in_keepalive = true;
        }
    }

    /// 记录完成了一次 30fps 静帧细化 P 帧。
    pub fn complete_refinement(&mut self, encoded_bytes: usize, now: Instant) {
        self.last_encoded_at = now;
        if encoded_bytes <= STILL_REFINEMENT_CONVERGED_BYTES || self.refinements_left <= 1 {
            self.refinements_left = 0;
            self.in_keepalive = true;
        } else {
            self.refinements_left = self.refinements_left.saturating_sub(1);
        }
    }

    /// 记录完成了一次 1~2fps 静态保活重复 P 帧。
    pub fn complete_keepalive(&mut self, now: Instant) {
        self.in_keepalive = true;
        self.last_encoded_at = now;
    }
}

/// 为通用 `ScreenCapturer` 在首帧 `Unchanged` 时合成初始兜底 BGRA8 帧。
pub fn synthesize_initial_bgra_snapshot(
    capturer: &dyn ScreenCapturer,
    display_id: u16,
    fallback_width: u32,
    fallback_height: u32,
    pool: Option<&FrameBufferPool>,
) -> CapturedFrame {
    let displays = capturer.displays().unwrap_or_default();
    let matched: Option<&DisplayInfo> = displays
        .iter()
        .find(|d| d.id == display_id)
        .or_else(|| displays.iter().find(|d| d.is_primary))
        .or_else(|| displays.first());

    #[cfg(windows)]
    if let Some(info) = matched {
        let temp_pool;
        let active_pool = match pool {
            Some(p) => p,
            None => {
                temp_pool = FrameBufferPool::new(4, 32 * 1024 * 1024);
                &temp_pool
            }
        };
        return crate::capture::win_dxgi_bridge::capture_gdi_desktop_snapshot_bgra(
            info,
            active_pool,
        );
    }

    let raw_w = matched
        .map(|d| d.width)
        .filter(|&w| w > 0)
        .unwrap_or(fallback_width.max(320));
    let raw_h = matched
        .map(|d| d.height)
        .filter(|&h| h > 0)
        .unwrap_or(fallback_height.max(240));
    let (width, height) = ((raw_w & !1).max(2), (raw_h & !1).max(2));
    let stride = width * 4;
    let total_bytes = (stride as usize) * (height as usize);
    let mut data = match pool {
        Some(p) => p.acquire_sized(total_bytes).into_vec(),
        None => vec![0u8; total_bytes],
    };
    for px in data.as_chunks_mut::<4>().0 {
        *px = [24, 26, 30, 255];
    }
    CapturedFrame {
        display_id: matched.map_or(display_id, |d| d.id),
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: now_unix_micros_fallback(),
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

fn now_unix_micros_fallback() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| (d.as_micros() as u64).max(1))
}
