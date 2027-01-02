//! 单应用窗口输入的坐标系映射、危险组合键拦截与 Win32 目标校验边界。
//!
//! 设计原因：将 `WindowInputSystem` 抽象、前台/几何/遮挡/UIPI 校验集中在独立模块，
//! 使回归测试可替换确定性系统事实而不触碰真实桌面。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{
    DiscoveredWindow as Window, DiscoveredWindowRect as Rect, WindowDiscoveryPort,
    WindowInstanceToken,
};
use nndesk_protocol::{
    AppWindowInputEvent as Event, AppWindowPauseReason as Pause, ModifierFlags as Mods,
    NormalizedCoord,
};
use windows::Win32::{
    Foundation::{HWND, POINT},
    UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetForegroundWindow, IsIconic, WindowFromPoint,
    },
};

use super::{
    CheckKind, InputBlockReason, UipiTargetProbe, WindowInputOutcome, outcome_from_pause,
    query_virtual_desktop_bounds, resolve_inspection,
};
use crate::{
    capture::win_wgc_popup::native::{bounds, hwnd},
    input::{VirtualDesktopBounds, win_sendinput::ResolvedWinKey},
};

/// 以物理像素中心反推绝对坐标，禁止夹紧到其他屏幕上的邻接窗口。
pub fn map_point(
    rect: Rect,
    pos: NormalizedCoord,
    desktop: VirtualDesktopBounds,
) -> Option<((i32, i32), (i32, i32))> {
    if rect.width <= 0 || rect.height <= 0 {
        return None;
    }
    let (left, top) = pos.to_pixel(rect.width as u32, rect.height as u32);
    let pixel = (
        rect.x.checked_add(left as i32)?,
        rect.y.checked_add(top as i32)?,
    );
    Some((pixel, absolute_from_pixel(pixel, desktop)?))
}

/// 将已可信的物理像素转换为虚拟桌面绝对坐标，供几何降级时的配对鼠标释放复用。
pub(super) fn absolute_from_pixel(
    pixel: (i32, i32),
    desktop: VirtualDesktopBounds,
) -> Option<(i32, i32)> {
    let axis = |screen: i32, origin: i32, size: u32| {
        let offset = i64::from(screen) - i64::from(origin);
        (size > 0 && size <= 65536 && (0..i64::from(size)).contains(&offset))
            .then(|| (((offset * 2 + 1) * 32768) / i64::from(size)) as i32)
    };
    Some((
        axis(pixel.0, desktop.left, desktop.width)?,
        axis(pixel.1, desktop.top, desktop.height)?,
    ))
}

/// 仅以最终扫描码判定，不能用伪造的 HID 或空修饰位绕过系统切换限制。
pub fn blocked_key(key: ResolvedWinKey, mods: Mods) -> bool {
    if mods.contains(Mods::META) {
        return true;
    }
    let ResolvedWinKey::Scancode { code, .. } = key else {
        return true;
    };
    matches!(code, 0x5b | 0x5c | 0x5e..=u16::MAX)
        || (mods.contains(Mods::ALT) && matches!(code, 0x0f | 0x01 | 0x3e | 0x53))
        || (mods.contains(Mods::CTRL)
            && matches!(code, 0x01 | 0x53)
            && (code == 1 || mods.contains(Mods::ALT)))
}

/// 将原生句柄数值转换为 Windows HWND，仅在系统适配层使用。
pub(super) fn raw_hwnd(handle: u64) -> HWND {
    HWND(handle as usize as *mut std::ffi::c_void)
}

/// 窗口输入的系统查询边界；生产使用 Win32，回归可在同一调用链注入确定性事实。
pub trait WindowInputSystem: Send + Sync {
    fn is_iconic(&self, handle: u64) -> bool;
    fn foreground_window(&self) -> u64;
    fn bounds(&self, token: &WindowInstanceToken, extended_frame: bool) -> Option<Rect>;
    fn check_foreground_integrity(&self) -> Result<(), WindowInputOutcome>;
    fn check_point_integrity(&self, point: (i32, i32)) -> Result<(), WindowInputOutcome>;
    fn window_root_at(&self, point: (i32, i32)) -> u64;
    fn virtual_desktop_bounds(&self) -> VirtualDesktopBounds;
}

/// 默认 Win32 系统实现，保留原有 DWM、前台、UIPI 和命中测试语义。
pub struct Win32InputSystem;

impl WindowInputSystem for Win32InputSystem {
    /// 读取真实最小化状态。
    fn is_iconic(&self, handle: u64) -> bool {
        unsafe { IsIconic(raw_hwnd(handle)) }.as_bool()
    }

    /// 读取当前真实前台窗口。
    fn foreground_window(&self) -> u64 {
        unsafe { GetForegroundWindow() }.0 as u64
    }

    /// 读取已验证实例的最新外框。
    fn bounds(&self, token: &WindowInstanceToken, extended_frame: bool) -> Option<Rect> {
        bounds(token, extended_frame)
    }

    /// 在前台执行 UIPI 完整性检查。
    fn check_foreground_integrity(&self) -> Result<(), WindowInputOutcome> {
        let mut probe = UipiTargetProbe::new();
        probe
            .check_foreground()
            .map_err(|_| WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied))
    }

    /// 在指定像素执行 UIPI 完整性检查。
    fn check_point_integrity(&self, point: (i32, i32)) -> Result<(), WindowInputOutcome> {
        let mut probe = UipiTargetProbe::new();
        probe
            .check_point(point.0, point.1)
            .map_err(|_| WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied))
    }

    /// 返回指定像素的根窗口；空命中返回 0，祖先查询失败时保留原始窗口。
    fn window_root_at(&self, point: (i32, i32)) -> u64 {
        let raw = unsafe {
            WindowFromPoint(POINT {
                x: point.0,
                y: point.1,
            })
        };
        if raw.0.is_null() {
            return 0;
        }
        let root = unsafe { GetAncestor(raw, GA_ROOT) };
        if root.0.is_null() {
            raw.0 as u64
        } else {
            root.0 as u64
        }
    }

    /// 读取真实虚拟桌面原点和尺寸，供所有坐标映射共用。
    fn virtual_desktop_bounds(&self) -> VirtualDesktopBounds {
        query_virtual_desktop_bounds()
    }
}

#[derive(Clone)]
pub struct InputTarget {
    pub discovery: Arc<dyn WindowDiscoveryPort>,
    pub window: Window,
    pub owned: Vec<WindowInstanceToken>,
    pub desktop: Arc<dyn Fn() -> Result<(), Pause> + Send + Sync>,
    pub system: Arc<dyn WindowInputSystem>,
}

impl InputTarget {
    /// 仅目标自身和实时强归属瞬态可继承输入；模态、弱浮层和无关兄弟窗口一律拒绝。
    pub fn allows(&self, handle: HWND) -> bool {
        let parent = hwnd(&self.window.token);
        if handle == parent {
            return self.discovery.validate(&self.window.token);
        }
        self.owned.iter().any(|token| {
            hwnd(token) == handle && self.discovery.validate_owned(&self.window.token, token)
        })
    }

    /// 先核验安全桌面、实例令牌与最小化等硬屏障，确保安全失败优先于几何重扫。
    pub(super) fn check_environment(&self) -> Result<(), WindowInputOutcome> {
        (self.desktop)().map_err(outcome_from_pause)?;
        let token = &self.window.token;
        if !self.discovery.validate(token) {
            return Err(WindowInputOutcome::HardPause(Pause::CaptureError));
        }
        if self.system.is_iconic(token.handle.0) {
            return Err(WindowInputOutcome::HardPause(Pause::Minimized));
        }
        Ok(())
    }

    /// 核验目标或其验证归属弹层仍在前台且未被 UIPI 拦截，独立于几何缓存。
    pub(super) fn check_foreground(&self) -> Result<(), WindowInputOutcome> {
        if !self.allows(raw_hwnd(self.system.foreground_window())) {
            return Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost,
            ));
        }
        self.system.check_foreground_integrity()?;
        Ok(())
    }

    /// 读取最新 DWM 外框判断缓存几何是否已过期，供拖拽巡检只触发重扫而不释放持键。
    pub(super) fn geometry_changed(&self) -> bool {
        self.system.bounds(&self.window.token, true) != Some(self.window.rect)
    }

    /// 注入前用最新已验证外框刷新映射矩形；刷新失败返回 GeometryChanged 以保留持键状态。
    pub(super) fn refresh_geometry(&mut self) -> Result<bool, WindowInputOutcome> {
        self.check_environment()?;
        let Some(actual) = self.system.bounds(&self.window.token, true) else {
            return Err(WindowInputOutcome::GeometryChanged);
        };
        if actual == self.window.rect {
            Ok(false)
        } else {
            self.window.rect = actual;
            Ok(true)
        }
    }

    /// 键盘/文本只核验环境、前台归属与前台 UIPI，不因窗口中心被遮挡而拒绝键盘。
    pub(super) fn check_keyboard(&self) -> Result<(), WindowInputOutcome> {
        self.check_environment()?;
        self.check_foreground()?;
        classify_geometry(
            self.system.bounds(&self.window.token, true),
            self.window.rect,
        )
    }

    /// 位置类事件按真实目标像素命中测试，仅接受目标根窗及其已验证子控件/受控弹层。
    pub(super) fn check_positional(
        &self,
        pixel: Option<(i32, i32)>,
    ) -> Result<(), WindowInputOutcome> {
        self.check_environment()?;
        self.check_foreground()?;
        let client = self.window.client_rect;
        let (left, top) = pixel.unwrap_or_else(|| {
            (
                client.x.saturating_add(client.width / 2),
                client.y.saturating_add(client.height / 2),
            )
        });
        classify_geometry(
            self.system.bounds(&self.window.token, true),
            self.window.rect,
        )?;
        self.system.check_point_integrity((left, top))?;
        let root = self.system.window_root_at((left, top));
        if root == 0 {
            return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
        }
        if !self.allows(raw_hwnd(root)) {
            return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
        }
        Ok(())
    }

    /// 巡检持键/拖拽：安全失败优先，几何变化相对上次映射矩形时也只返回重扫而不释放输入。
    pub(super) fn inspect_held(
        &self,
        point: Option<(i32, i32)>,
        mapped_rect: Option<Rect>,
        keyboard_only: bool,
    ) -> Result<(), WindowInputOutcome> {
        resolve_inspection(
            self.check_environment(),
            self.check_foreground(),
            self.geometry_changed() || mapped_rect.is_some_and(|rect| rect != self.window.rect),
            keyboard_only,
            || self.check_positional(point),
        )
    }
}

/// 几何与缓存外框不一致只归类为需要重新发现，不能误报遮挡或暂停视频。
pub(super) fn classify_geometry(
    actual: Option<Rect>,
    expected: Rect,
) -> Result<(), WindowInputOutcome> {
    if actual == Some(expected) {
        Ok(())
    } else {
        Err(WindowInputOutcome::GeometryChanged)
    }
}

impl InputTarget {
    /// 按事件类型运行对应校验并返回实际目标像素。
    pub(super) fn check_event(
        &self,
        event: &Event,
    ) -> Result<(CheckKind, Option<(i32, i32)>), WindowInputOutcome> {
        match event {
            Event::Key { .. } | Event::Text { .. } => {
                self.check_keyboard()?;
                Ok((CheckKind::Keyboard, None))
            }
            Event::Pointer { pos } | Event::Button { pos, .. } | Event::Wheel { pos, .. } => {
                let point = map_point(self.window.rect, *pos, self.system.virtual_desktop_bounds())
                    .map(|(pixel, _)| pixel);
                if point.is_none() {
                    return Err(WindowInputOutcome::InputBlocked(InputBlockReason::Occluded));
                }
                self.check_positional(point)?;
                Ok((CheckKind::Positional(point), point))
            }
            Event::ReleaseAll => Ok((CheckKind::Keyboard, None)),
        }
    }

    /// 供最终注入线程复核的闭包使用，保持同类校验与真实目标像素一致。
    pub(super) fn verify_kind(&self, kind: CheckKind) -> Result<(), WindowInputOutcome> {
        match kind {
            CheckKind::Keyboard => self.check_keyboard(),
            CheckKind::Positional(point) => self.check_positional(point),
        }
    }
}
