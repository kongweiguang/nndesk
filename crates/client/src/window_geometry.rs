//! 零 UI 依赖的远程会话窗口逻辑像素矩形、夹紧求解器与尺寸观测状态机。
//!
//! 设计约束：全屏态与紧凑迷你窗属于临时形态，绝不污染常规窗口尺寸或最大化状态记忆。
//!
//! @author kongweiguang

use super::window_bounds::RememberedWindowSize;

/// 零 UI 依赖的逻辑像素矩形。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl WindowRect {
    /// 判断矩形原点与宽高是否均为有限值且宽高严格为正。
    pub fn is_valid_area(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }
}

/// 零 UI 依赖的窗口形态观测输入。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WindowGeometryState {
    Windowed(WindowRect),
    Maximized(WindowRect),
    Fullscreen(WindowRect),
}

fn sanitize_min_extent(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

fn extract_valid_normal_size(rect: WindowRect, min_w: f32, min_h: f32) -> Option<(f32, f32)> {
    let min_w = sanitize_min_extent(min_w);
    let min_h = sanitize_min_extent(min_h);
    if rect.width.is_finite()
        && rect.height.is_finite()
        && rect.width > 0.0
        && rect.height > 0.0
        && rect.width >= min_w
        && rect.height >= min_h
    {
        Some((rect.width, rect.height))
    } else {
        None
    }
}

/// 计算新会话窗口初始矩形与是否最大化（无 GPUI 类型依赖）。
pub fn resolve_window_rect(
    saved: Option<RememberedWindowSize>,
    work_area: Option<WindowRect>,
    min_w: f32,
    min_h: f32,
    default_w: f32,
    default_h: f32,
) -> (WindowRect, bool) {
    let valid_saved = saved.filter(|item| item.is_valid());
    let (target_w, target_h, maximized) = match valid_saved {
        Some(item) => (item.width_px, item.height_px, item.maximized),
        None => (
            sanitize_min_extent(default_w),
            sanitize_min_extent(default_h),
            false,
        ),
    };
    let raw_min_w = sanitize_min_extent(min_w);
    let raw_min_h = sanitize_min_extent(min_h);

    let rect = match work_area.filter(|area| area.is_valid_area()) {
        Some(area) => {
            let eff_min_w = raw_min_w.min(area.width);
            let eff_min_h = raw_min_h.min(area.height);
            let w = target_w.clamp(eff_min_w, area.width);
            let h = target_h.clamp(eff_min_h, area.height);
            WindowRect {
                x: area.x + (area.width - w) * 0.5,
                y: area.y + (area.height - h) * 0.5,
                width: w,
                height: h,
            }
        }
        None => WindowRect {
            x: 0.0,
            y: 0.0,
            width: target_w.max(raw_min_w),
            height: target_h.max(raw_min_h),
        },
    };
    (rect, maximized)
}

/// 单个远程会话窗口生命周期内的尺寸观测状态机（无 GPUI 依赖）。
#[derive(Clone, Debug)]
pub struct TrackedWindowSize {
    baseline: RememberedWindowSize,
    normal_width_px: f32,
    normal_height_px: f32,
    maximized: bool,
    has_recorded_normal: bool,
    dirty: bool,
}

impl TrackedWindowSize {
    /// 以初始记忆尺寸与实际默认尺寸建立变更基线，未调整直接关闭时避免无效落盘。
    pub fn new(initial: Option<RememberedWindowSize>, default_w: f32, default_h: f32) -> Self {
        let initial = initial.filter(|item| item.is_valid());
        let (normal_width_px, normal_height_px, maximized, has_recorded_normal) = match initial {
            Some(item) => (item.width_px, item.height_px, item.maximized, true),
            None => (
                sanitize_min_extent(default_w),
                sanitize_min_extent(default_h),
                false,
                false,
            ),
        };
        let baseline = RememberedWindowSize {
            width_px: normal_width_px,
            height_px: normal_height_px,
            maximized,
        };
        Self {
            baseline,
            normal_width_px,
            normal_height_px,
            maximized,
            has_recorded_normal,
            dirty: false,
        }
    }

    /// 吸收一次窗口几何观测；迷你窗、最小化与过小矩形均被忽略。
    pub fn record_observation(
        &mut self,
        state: WindowGeometryState,
        is_mini_mode: bool,
        min_w: f32,
        min_h: f32,
    ) {
        if is_mini_mode {
            return;
        }
        let accepted = match state {
            WindowGeometryState::Windowed(rect) => {
                if let Some((w, h)) = extract_valid_normal_size(rect, min_w, min_h) {
                    self.normal_width_px = w;
                    self.normal_height_px = h;
                    self.maximized = false;
                    self.has_recorded_normal = true;
                    true
                } else {
                    false
                }
            }
            WindowGeometryState::Maximized(restore) => {
                self.maximized = true;
                if let Some((w, h)) = extract_valid_normal_size(restore, min_w, min_h) {
                    self.normal_width_px = w;
                    self.normal_height_px = h;
                    self.has_recorded_normal = true;
                }
                true
            }
            WindowGeometryState::Fullscreen(restore) => {
                if !self.has_recorded_normal
                    && let Some((w, h)) = extract_valid_normal_size(restore, min_w, min_h)
                {
                    self.normal_width_px = w;
                    self.normal_height_px = h;
                    self.has_recorded_normal = true;
                    true
                } else {
                    false
                }
            }
        };
        if accepted {
            let current = self.current();
            self.dirty = current.is_valid() && !current.approx_eq(self.baseline);
        }
    }

    /// 若当前尺寸或最大化状态相对基线已发生实质变化且合法，返回待落盘快照。
    pub fn snapshot_if_changed(&self) -> Option<RememberedWindowSize> {
        self.dirty
            .then_some(self.current())
            .filter(|s| s.is_valid())
    }

    /// 标记当前快照已成功持久化并推进基线，避免重复写盘。
    pub fn mark_persisted(&mut self, saved: RememberedWindowSize) {
        self.baseline = saved;
        self.dirty = false;
    }

    fn current(&self) -> RememberedWindowSize {
        RememberedWindowSize {
            width_px: self.normal_width_px,
            height_px: self.normal_height_px,
            maximized: self.maximized,
        }
    }
}
