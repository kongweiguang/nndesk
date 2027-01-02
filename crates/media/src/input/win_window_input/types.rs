//! 单应用窗口输入的结果分类、归属枚举、持键账本与纯决策函数。
//!
//! 设计原因：集中维护无系统副作用的枚举、路由描述与释放豁免/巡检优先级规则，
//! 供目标校验、引擎、协调器及单测共享单一真值。
//!
//! @author kongweiguang

use super::InputTarget;
use nndesk_application::{AppError, DiscoveredWindowRect as Rect};
use nndesk_domain::SessionId;
use nndesk_protocol::{AppWindowInputEvent as Event, AppWindowPauseReason as Pause, KeyState};

/// 窗口输入被阻止的软原因，不解除视频流也不销毁解码器。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputBlockReason {
    FocusLost,
    Occluded,
    IntegrityDenied,
}

/// 单次窗口输入校验/注入的结构化结果；区分可恢复软阻塞与必须停流的硬屏障。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowInputOutcome {
    Injected,
    Ignored,
    GeometryChanged,
    InputBlocked(InputBlockReason),
    HardPause(Pause),
}

impl WindowInputOutcome {
    /// 按线缆协议语义映射软阻塞（UIPI 仍归为遮挡，避免误报安全桌面）。
    pub fn wire_pause(self) -> Option<Pause> {
        match self {
            Self::InputBlocked(InputBlockReason::FocusLost) => Some(Pause::FocusLost),
            Self::InputBlocked(InputBlockReason::Occluded | InputBlockReason::IntegrityDenied) => {
                Some(Pause::Occluded)
            }
            Self::HardPause(reason) => Some(reason),
            Self::Injected | Self::Ignored | Self::GeometryChanged => None,
        }
    }

    /// 是否已经真正写入系统输入队列。
    pub const fn injected(self) -> bool {
        matches!(self, Self::Injected)
    }
}

/// 将旧暂停枚举归类为软输入阻塞或硬视频屏障。
pub(super) fn outcome_from_pause(reason: Pause) -> WindowInputOutcome {
    match reason {
        Pause::FocusLost => WindowInputOutcome::InputBlocked(InputBlockReason::FocusLost),
        Pause::Occluded => WindowInputOutcome::InputBlocked(InputBlockReason::Occluded),
        Pause::Minimized
        | Pause::UacOrSecureDesktop
        | Pause::Locked
        | Pause::BudgetSuspended
        | Pause::CaptureError => WindowInputOutcome::HardPause(reason),
    }
}

/// 释放校验只豁免几何变化，窗口实例、桌面、权限和归属错误仍原样返回。
pub(super) fn release_validation(
    result: Result<(), WindowInputOutcome>,
    is_release: bool,
) -> Result<(), WindowInputOutcome> {
    match result {
        Err(WindowInputOutcome::GeometryChanged) if is_release => Ok(()),
        other => other,
    }
}

/// 判断事件是否可能申请输入归属：被动悬停、抬起、空滚轮与强制释放永不抢归属。
pub fn claims_input_ownership(event: &Event) -> bool {
    match event {
        Event::Pointer { .. } | Event::ReleaseAll => false,
        Event::Key { state, .. } | Event::Button { state, .. } => *state == KeyState::Pressed,
        Event::Text { text } => !text.is_empty(),
        Event::Wheel {
            delta_x, delta_y, ..
        } => *delta_x != 0 || *delta_y != 0,
    }
}


/// 需要执行的目标校验类型。
#[derive(Clone, Copy)]
pub(super) enum CheckKind {
    Keyboard,
    Positional(Option<(i32, i32)>),
}

/// 最终输入线程上的校验闭包，测试 guard 与生产 worker 共用同一类型。
pub(super) type WindowGuard = Box<dyn FnOnce() -> Result<(), WindowInputOutcome> + Send + 'static>;

/// 一次窗口输入的完整路由和事件，避免参数列表随身份字段继续膨胀。
pub struct InputDispatch {
    pub target: InputTarget,
    pub slot: u16,
    pub generation: u64,
    pub input_epoch: u64,
    pub event: Event,
}


/// 同窗几何/DPI 换代或槽位重绑时传给输入账本的完整改绑描述。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowInputRebind {
    /// 保持不变的逻辑窗口编号。
    pub window_id: u64,
    /// 改绑前的流槽位。
    pub old_slot: u16,
    /// 改绑前的目录代次。
    pub old_generation: u64,
    /// 改绑后的新流槽位。
    pub new_slot: u16,
    /// 改绑后的新目录代次。
    pub new_generation: u64,
    /// 必须一致的最新原生 HWND 句柄，身份变化一律拒绝改绑。
    pub handle: u64,
    /// 连续重绑前后必须相同；终止边界不允许通过改绑保留持键。
    pub input_epoch: u64,
}

/// 当前持键/拖拽的完整账本，额外携带原生 HWND 身份防止跨实例重绑偷带旧按下状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HeldInput {
    pub(super) window_id: u64,
    pub(super) stream_slot: u16,
    pub(super) generation: u64,
    pub(super) handle: u64,
    pub(super) input_epoch: u64,
    pub(super) point: Option<(i32, i32)>,
    pub(super) mapped_rect: Rect,
}

impl HeldInput {
    /// 返回协议绑定三元组，供宿主与输入归属匹配。
    pub(super) fn binding(&self) -> (u64, u16, u64) {
        (self.window_id, self.stream_slot, self.generation)
    }
}

/// 判断一次注入结果是否必须立即释放持键；几何重扫与被动忽略不得合成抬起。
pub(super) fn outcome_requires_release(outcome: WindowInputOutcome) -> bool {
    matches!(
        outcome,
        WindowInputOutcome::InputBlocked(_) | WindowInputOutcome::HardPause(_)
    )
}

/// 综合巡检结果：安全/前台失败立即返回释放原因，仅几何变化优先返回重扫而不做命中判定。
pub(super) fn resolve_inspection(
    environment: Result<(), WindowInputOutcome>,
    foreground: Result<(), WindowInputOutcome>,
    geometry_changed: bool,
    keyboard_only: bool,
    positional: impl FnOnce() -> Result<(), WindowInputOutcome>,
) -> Result<(), WindowInputOutcome> {
    environment?;
    foreground?;
    if geometry_changed {
        return Err(WindowInputOutcome::GeometryChanged);
    }
    if keyboard_only { Ok(()) } else { positional() }
}

/// 当前唯一的前台输入归属；同一时刻只有该归属允许注入并持有按键/鼠标按下账本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputOwner {
    None,
    Desktop {
        session_id: SessionId,
        generation: u64,
    },
    AppWindow {
        session_id: SessionId,
        window_id: u64,
        generation: u64,
    },
}

impl InputOwner {
    /// 单应用会话回收与巡检只影响属于该连接的窗口归属，不扰动并存桌面。
    pub fn is_app_window_of(&self, session_id: SessionId) -> bool {
        matches!(
            self,
            Self::AppWindow {
                session_id: owner,
                ..
            } if *owner == session_id
        )
    }

    /// 仅匹配同一会话内的指定窗口，确保单窗口暂停不会误清同会话其他窗口持键。
    pub fn is_app_window_of_window(&self, session_id: SessionId, window_id: u64) -> bool {
        matches!(
            self,
            Self::AppWindow {
                session_id: owner,
                window_id: owner_window,
                ..
            } if *owner == session_id && *owner_window == window_id
        )
    }
}


/// 将 worker 屏障错误转回普通 AppError，保持释放重试路径兼容。
pub(super) fn outcome_to_app_error(outcome: WindowInputOutcome) -> AppError {
    match outcome {
        WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied) => {
            AppError::PermissionDenied("窗口输入被系统完整性隔离拦截".into())
        }
        other => AppError::Media(format!("窗口输入未完成：{other:?}")),
    }
}

/// 释放失败只在无法归还旧归属时升级为硬屏障，绝不误报安全桌面。
pub(super) fn release_error_outcome(error: AppError) -> WindowInputOutcome {
    match error {
        AppError::PermissionDenied(_) => {
            WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied)
        }
        _ => WindowInputOutcome::HardPause(Pause::CaptureError),
    }
}
