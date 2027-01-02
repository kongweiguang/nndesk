//! macOS 原生 `CGEvent` 键鼠输入注入器与跨平台纯坐标/Unicode 分块策略。
//!
//! - 跨平台纯函数层（无平台 `cfg` 门控）：Retina 逻辑点坐标换算、双击/三击 `clickState` 状态机、
//!   权威 `CGEventFlags` 防污染计算、滚轮 `Pixel`/`Line` 与 `Shift+Scroll` 换算、
//!   Grapheme 簇感知且单次不超过 20 个 UTF-16 码元的 Unicode 分块器；
//! - macOS 平台层：纯 Rust `extern "C"` 薄 FFI 对接 `CoreGraphics`/`CoreFoundation`。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::ports::media::DisplayInfo;
use nndesk_protocol::MouseButton;

mod keyboard;
mod mouse;
mod text_and_wheel;

pub use keyboard::*;
pub use mouse::*;
pub use text_and_wheel::*;

/// 默认 macOS 双击/三击最大时间间隔（500ms）。
pub const DEFAULT_MAC_DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// 判定连击（双击/三击）允许的最大逻辑点位移半径（5.0 pt）。
pub const DEFAULT_MAC_DOUBLE_CLICK_RADIUS_PT: f64 = 5.0;


/// 单个显示器在 macOS 全局逻辑点（Quartz Points）坐标系中的矩形边界。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MacLogicalDisplayRect {
    pub origin_x: f64,
    pub origin_y: f64,
    pub logical_width: f64,
    pub logical_height: f64,
}

impl MacLogicalDisplayRect {
    /// 由 `DisplayInfo`（物理分辨率 + 逻辑原点 + `scale_percent`）精确还原 macOS 逻辑点边界：
    /// 例如 2x Retina 2560×1600 (`scale_percent = 200`) 还原为 1280.0 × 800.0 逻辑点。
    pub fn from_display_info(info: &DisplayInfo) -> Self {
        let scale = f64::from(info.scale_percent.max(100)) / 100.0;
        let logical_width = (f64::from(info.width.max(1)) / scale).max(1.0);
        let logical_height = (f64::from(info.height.max(1)) / scale).max(1.0);
        Self {
            origin_x: f64::from(info.x),
            origin_y: f64::from(info.y),
            logical_width,
            logical_height,
        }
    }
}

/// 将目标显示器内的归一化绝对坐标（`0..=65535`）映射为 macOS `CGEvent` 所需的全局逻辑点坐标；
/// 严格夹紧在 `[origin, origin + max(0, logical_size - 1)]` 内，避免 Retina 边缘越界漂移至相邻屏幕。
pub fn map_normalized_to_mac_logical_point(
    display: MacLogicalDisplayRect,
    x_norm: u16,
    y_norm: u16,
) -> (f64, f64) {
    let span_x = (display.logical_width - 1.0).max(0.0);
    let span_y = (display.logical_height - 1.0).max(0.0);
    let u = f64::from(x_norm) / f64::from(u16::MAX);
    let v = f64::from(y_norm) / f64::from(u16::MAX);
    let x = (display.origin_x + u * span_x).clamp(display.origin_x, display.origin_x + span_x);
    let y = (display.origin_y + v * span_y).clamp(display.origin_y, display.origin_y + span_y);
    (x, y)
}

/// macOS 鼠标连击（单击/双击/三击）`kCGMouseEventClickState` 追踪器。
#[derive(Clone, Debug)]
pub struct MacClickStateTracker {
    interval: Duration,
    max_radius_pt: f64,
    last_button: Option<MouseButton>,
    last_time: Option<Instant>,
    last_pos: Option<(f64, f64)>,
    click_count: i64,
}

impl Default for MacClickStateTracker {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAC_DOUBLE_CLICK_INTERVAL,
            DEFAULT_MAC_DOUBLE_CLICK_RADIUS_PT,
        )
    }
}

impl MacClickStateTracker {
    /// 以指定双击时间窗与逻辑点半径创建连击追踪器。
    pub fn new(interval: Duration, max_radius_pt: f64) -> Self {
        Self {
            interval,
            max_radius_pt: max_radius_pt.max(0.0),
            last_button: None,
            last_time: None,
            last_pos: None,
            click_count: 1,
        }
    }

    /// 在鼠标按下时更新并返回本次应写入 `kCGMouseEventClickState` 的连击计数（1/2/3...）。
    pub fn on_mouse_down(&mut self, button: MouseButton, pos: (f64, f64), now: Instant) -> i64 {
        let is_consecutive = self.last_button == Some(button)
            && self
                .last_time
                .is_some_and(|prev| now.saturating_duration_since(prev) <= self.interval)
            && self.last_pos.is_some_and(|(px, py)| {
                let dx = pos.0 - px;
                let dy = pos.1 - py;
                (dx * dx + dy * dy).sqrt() <= self.max_radius_pt
            });

        if is_consecutive {
            self.click_count = self.click_count.saturating_add(1);
        } else {
            self.click_count = 1;
        }
        self.last_button = Some(button);
        self.last_time = Some(now);
        self.last_pos = Some(pos);
        self.click_count
    }

    /// 返回与最近一次同按键按下配对的 `clickState`，用于 `MouseUp` 对称回填。
    pub fn current_click_state(&self, button: MouseButton) -> i64 {
        if self.last_button == Some(button) {
            self.click_count.max(1)
        } else {
            1
        }
    }

    /// 重置连击状态（用于切屏或释放所有状态时）。
    pub fn reset(&mut self) {
        self.last_button = None;
        self.last_time = None;
        self.last_pos = None;
        self.click_count = 1;
    }
}

#[cfg(target_os = "macos")]
mod platform;

#[cfg(target_os = "macos")]
pub use platform::MacCgEventInjector;
