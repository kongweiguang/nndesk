//! 桌面端 GPUI 窗口几何适配器：复用零 UI 依赖的 `nndesk-client-runtime::window_bounds` 持久化与求解器。
//!
//! @author kongweiguang

use gpui_kit::{Bounds, Pixels, Size, WindowBounds, point, px, size};
pub use nndesk_client_runtime::window_bounds::{
    MAX_REMEMBERED_WINDOW_ENTRIES, PersistedScaleMode, PersistedSessionWindowEntry,
    RememberedWindowSize, SessionWindowBoundsStore, SessionWindowSlot, WindowGeometryState,
    WindowRect, resolve_window_rect,
};

/// 将界面层 `ScaleMode` 转换为稳定落盘枚举 `PersistedScaleMode`。
pub fn scale_mode_from_ui(mode: nndesk_ui::ScaleMode) -> PersistedScaleMode {
    match mode {
        nndesk_ui::ScaleMode::Fit => PersistedScaleMode::Fit,
        nndesk_ui::ScaleMode::NativeOneToOne => PersistedScaleMode::NativeOneToOne,
    }
}

/// 将稳定落盘枚举 `PersistedScaleMode` 还原为界面层 `ScaleMode`。
pub fn scale_mode_to_ui(mode: PersistedScaleMode) -> nndesk_ui::ScaleMode {
    match mode {
        PersistedScaleMode::Fit => nndesk_ui::ScaleMode::Fit,
        PersistedScaleMode::NativeOneToOne => nndesk_ui::ScaleMode::NativeOneToOne,
    }
}

/// 扩展 `PersistedScaleMode` 的 UI 转换方法，兼容既有调用点。
pub trait PersistedScaleModeUiExt {
    fn from_ui(mode: nndesk_ui::ScaleMode) -> Self;
    fn to_ui(self) -> nndesk_ui::ScaleMode;
}

impl PersistedScaleModeUiExt for PersistedScaleMode {
    fn from_ui(mode: nndesk_ui::ScaleMode) -> Self {
        scale_mode_from_ui(mode)
    }

    fn to_ui(self) -> nndesk_ui::ScaleMode {
        scale_mode_to_ui(self)
    }
}

fn rect_from_gpui(bounds: Bounds<Pixels>) -> WindowRect {
    WindowRect {
        x: bounds.origin.x.as_f32(),
        y: bounds.origin.y.as_f32(),
        width: bounds.size.width.as_f32(),
        height: bounds.size.height.as_f32(),
    }
}

fn gpui_from_rect(rect: WindowRect) -> Bounds<Pixels> {
    Bounds {
        origin: point(px(rect.x), px(rect.y)),
        size: size(px(rect.width), px(rect.height)),
    }
}

/// 根据记忆尺寸、目标工作区、最小尺寸与默认尺寸计算新会话窗口的初始 GPUI `WindowBounds`。
pub fn resolve_session_window_bounds(
    saved: Option<RememberedWindowSize>,
    work_area: Option<Bounds<Pixels>>,
    min_size: Size<Pixels>,
    default_size: Size<Pixels>,
) -> WindowBounds {
    let (rect, maximized) = resolve_window_rect(
        saved,
        work_area.map(rect_from_gpui),
        min_size.width.as_f32(),
        min_size.height.as_f32(),
        default_size.width.as_f32(),
        default_size.height.as_f32(),
    );
    let bounds = gpui_from_rect(rect);
    if maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    }
}

/// 单个远程会话窗口生命周期内的 GPUI 尺寸观测适配器。
#[derive(Clone, Debug)]
pub struct TrackedSessionWindowSize(nndesk_client_runtime::window_bounds::TrackedWindowSize);

impl TrackedSessionWindowSize {
    /// 以打开窗口时的初始记忆值与实际默认尺寸初始化跟踪器。
    pub fn new(initial: Option<RememberedWindowSize>, default_size: Size<Pixels>) -> Self {
        Self(
            nndesk_client_runtime::window_bounds::TrackedWindowSize::new(
                initial,
                default_size.width.as_f32(),
                default_size.height.as_f32(),
            ),
        )
    }

    /// 吸收一次来自 GPUI 的窗口几何观测；迷你窗与最小化/低于最小尺寸的矩形会被静默忽略。
    pub fn record_observation(
        &mut self,
        bounds: WindowBounds,
        is_mini_mode: bool,
        min_size: Size<Pixels>,
    ) {
        let state = match bounds {
            WindowBounds::Windowed(rect) => WindowGeometryState::Windowed(rect_from_gpui(rect)),
            WindowBounds::Maximized(rect) => WindowGeometryState::Maximized(rect_from_gpui(rect)),
            WindowBounds::Fullscreen(rect) => WindowGeometryState::Fullscreen(rect_from_gpui(rect)),
        };
        self.0.record_observation(
            state,
            is_mini_mode,
            min_size.width.as_f32(),
            min_size.height.as_f32(),
        );
    }

    /// 若当前窗口尺寸/最大化状态已相对初始基线发生实质变化且合法，返回待落盘快照。
    pub fn snapshot_if_changed(&self) -> Option<RememberedWindowSize> {
        self.0.snapshot_if_changed()
    }

    /// 标记当前快照已成功持久化并推进基线，避免重复写盘。
    pub fn mark_persisted(&mut self, saved: RememberedWindowSize) {
        self.0.mark_persisted(saved);
    }
}
