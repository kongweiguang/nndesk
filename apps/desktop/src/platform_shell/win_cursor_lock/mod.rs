//! 跨平台硬件原始相对鼠标输入与窗口光标围栏引擎（`PointerLockHandle`）：
//! - **模式解耦**：
//!   - `PointerLockMode::ConfineToWindow`（桌面办公防误控本地）：仅在 Windows 使用 `0px` 内缩精确客户区
//!     `ClipCursor`，不注册 `RAWINPUT`、不回中、不隐藏系统光标，保留绝对坐标与四角/顶部悬浮栏可达性；
//!   - `PointerLockMode::RelativeRaw`（游戏 360° 视角）：在会话窗口主线程挂载 `SetWindowSubclass` 拦截 `WM_INPUT`，
//!     读取真实硬件原始增量 `(RAWMOUSE.lLastX, lLastY)` 并辅以 `8px` 内缩 `ClipCursor` + `SetCursorPos` 回中；
//! - **macOS**：`RelativeRaw` 调用 CoreGraphics `CGAssociateMouseAndMouseCursorPosition(false)` 解耦光标与物理鼠标位移，
//!   并在高刷采样线程读取 `CGGetLastMouseDelta` 真实硬件位移；`ConfineToWindow` 诚实返回 `false`；
//! - **Linux X11**：`RelativeRaw` 按需动态加载 `libX11.so.6` 与 `libXi.so.6` 订阅 `XI_RawMotion` 硬件增量并持续回中指针；
//!   `ConfineToWindow` 诚实返回 `false`；
//! - **引用计数分离**：`ACTIVE_RAW_COUNT` 与 `ACTIVE_CLIP_COUNT` 独立管理 RawInput/光标解耦与 `ClipCursor(NULL)`，
//!   确保 `RelativeRaw → ConfineToWindow` 精准卸载 `RAWINPUT` 且不断开窗口围栏；
//! - 停用、最小化、窗口失焦（`WM_ACTIVATE(WA_INACTIVE)` / `WM_KILLFOCUS`）或 `Drop` 时无条件释放约束，确保零泄漏。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};

use crate::win_window_ops::SessionWindowTarget;

#[cfg(target_os = "linux")]
#[path = "../x11_cursor_lock.rs"]
mod x11_raw;

#[cfg(target_os = "macos")]
#[path = "../macos_cursor_lock.rs"]
mod macos_raw;

#[cfg(windows)]
mod win32_clip;
#[cfg(windows)]
mod win32_raw;

/// 硬件原始鼠标相对位移回调签名 `(dx, dy)`。
pub type RawMouseDeltaCallback = Arc<dyn Fn(i16, i16) + Send + Sync>;

/// 会话窗口 OS 级指针约束模式；区分桌面绝对坐标围栏与游戏相对位移采集，避免语义混淆。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PointerLockMode {
    /// 不施加任何 OS 级光标围栏或原始相对输入采集。
    #[default]
    Off,
    /// 桌面办公窗口围栏：仅 `ClipCursor` 精确客户区（`0px` 内缩），保留绝对坐标与光标跟手。
    ConfineToWindow,
    /// FPS 游戏相对锁鼠：订阅硬件原始增量并隐藏/回中光标（`8px` 安全内缩）。
    RelativeRaw,
}

impl PointerLockMode {
    /// 将模式编码为紧凑 `u8`，供跨线程原子状态槽无锁读写。
    const fn as_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::ConfineToWindow => 1,
            Self::RelativeRaw => 2,
        }
    }

    /// 从原子槽位解码指针模式；未知值回落为 `Off` 保证安全默认。
    const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::ConfineToWindow,
            2 => Self::RelativeRaw,
            _ => Self::Off,
        }
    }

    /// 当前模式是否占用底层 RawInput / CoreGraphics 解耦 / XInput2 采样资源。
    const fn uses_raw(self) -> bool {
        matches!(self, Self::RelativeRaw)
    }

    /// 当前模式是否占用系统级 `ClipCursor` 围栏资源。
    const fn uses_clip(self) -> bool {
        matches!(self, Self::ConfineToWindow | Self::RelativeRaw)
    }
}

/// 分离维护 RawInput 与 `ClipCursor` 引用计数的纯状态机，便于脱离 Win32 API 做确定性单测。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct LockCounts {
    raw: usize,
    clip: usize,
}

impl LockCounts {
    /// 应用单个句柄从 `prev` 到 `next` 的模式迁移，返回 `(release_raw, release_clip)`。
    /// 仅当对应计数从正数归零时才发出释放信号，防止多窗口并存时误解开其他会话仍持有的系统约束。
    fn transition_mode(&mut self, prev: PointerLockMode, next: PointerLockMode) -> (bool, bool) {
        let release_raw = Self::step(&mut self.raw, prev.uses_raw(), next.uses_raw());
        let release_clip = Self::step(&mut self.clip, prev.uses_clip(), next.uses_clip());
        (release_raw, release_clip)
    }

    /// 对单项资源计数执行幂等步进，仅在 `1 -> 0` 边界返回 `true`。
    fn step(count: &mut usize, was_held: bool, now_held: bool) -> bool {
        match (was_held, now_held) {
            (false, true) => {
                *count = count.saturating_add(1);
                false
            }
            (true, false) => {
                if *count == 0 {
                    false
                } else {
                    *count -= 1;
                    *count == 0
                }
            }
            _ => false,
        }
    }
}

/// 全局活跃原始相对输入锁计数；归零时仅卸载 `RAWINPUT` 或恢复 macOS 光标关联，不动 `ClipCursor`。
static ACTIVE_RAW_COUNT: AtomicUsize = AtomicUsize::new(0);
/// 全局活跃光标围栏计数；归零时仅调用 `ClipCursor(NULL)`，不动 `RAWINPUT`。
static ACTIVE_CLIP_COUNT: AtomicUsize = AtomicUsize::new(0);
/// 保护两项全局引用计数与 `LockCounts` 迁移的轻量互斥锁，避免并发窗口切换产生计数竞态。
static LOCK_COUNT_GUARD: Mutex<()> = Mutex::new(());

/// 在全局计数锁内复用 `LockCounts::transition_mode` 执行原子迁移并同步写回两项全局计数器。
fn transition_global_counts(prev: PointerLockMode, next: PointerLockMode) -> (bool, bool) {
    let _guard = LOCK_COUNT_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    let mut counts = LockCounts {
        raw: ACTIVE_RAW_COUNT.load(Ordering::Relaxed),
        clip: ACTIVE_CLIP_COUNT.load(Ordering::Relaxed),
    };
    let result = counts.transition_mode(prev, next);
    ACTIVE_RAW_COUNT.store(counts.raw, Ordering::Release);
    ACTIVE_CLIP_COUNT.store(counts.clip, Ordering::Release);
    result
}

/// 声明当前平台是否真实支持桌面绝对坐标窗口光标围栏（仅 Windows 实现精确 `ClipCursor`）。
pub fn supports_window_confinement() -> bool {
    cfg!(windows)
}

/// 将任意 `i32` 原始硬件鼠标位移无损拆分为若干个 `i16` 步进投递给回调，防止超高 CPI 甩枪溢出截断。
pub fn emit_split_raw_delta(raw_dx: i32, raw_dy: i32, on_delta: &dyn Fn(i16, i16)) {
    let mut rem_x = raw_dx;
    let mut rem_y = raw_dy;
    while rem_x != 0 || rem_y != 0 {
        let step_x = rem_x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let step_y = rem_y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        on_delta(step_x, step_y);
        rem_x -= i32::from(step_x);
        rem_y -= i32::from(step_y);
    }
}

/// 单个远控会话窗口持有的跨平台指针锁句柄；支持三种模式平滑切换并在 `Drop` 时自动解除全部系统约束。
pub struct PointerLockHandle {
    mode: AtomicU8,
    hardware_raw_active: AtomicBool,
    win32_hwnd: AtomicIsize,
    x11_window: AtomicU64,
    on_delta: Option<RawMouseDeltaCallback>,
    worker_stop: Mutex<Option<Arc<AtomicBool>>>,
    /// 串行化同一句柄的模式切换，锁序严格为 `mode_guard -> LOCK_COUNT_GUARD`。
    mode_guard: Mutex<()>,
}

impl PointerLockHandle {
    /// 在 GPUI 主线程绑定精确会话窗口目标；Windows 下无条件挂载子类化过程以支持无回调的 `ConfineToWindow`。
    pub fn attach_window_on_gui_thread(&self, target: &SessionWindowTarget) {
        if let Some(hwnd) = target.win32_hwnd.filter(|h| *h != 0) {
            self.win32_hwnd.store(hwnd, Ordering::Release);
            #[cfg(windows)]
            win32_raw::install_subclass_on_gui_thread(hwnd, self.on_delta.clone());
        }
        if let Some(xid) = target.x11_window.filter(|w| *w != 0) {
            self.x11_window.store(xid, Ordering::Release);
        }
    }

    /// 返回当前是否已由底层 OS RawInput / CoreGraphics / XInput2 直接接管相对位移采集；
    /// 为 `true` 时上层桥接必须忽略普通窗口 `MouseMove` 坐标差分，避免 `SetCursorPos` 回中引发反向抵消或双倍位移。
    pub fn delivers_hardware_deltas(&self) -> bool {
        self.hardware_raw_active.load(Ordering::Acquire)
    }

    /// 读取当前句柄已生效的 OS 级指针约束模式。
    pub fn current_mode(&self) -> PointerLockMode {
        PointerLockMode::from_u8(self.mode.load(Ordering::Acquire))
    }

    /// 兼容旧开关接口：映射为 `RelativeRaw` 或 `Off`。
    pub fn set_active(&self, active: bool) {
        let _ = self.set_mode(if active {
            PointerLockMode::RelativeRaw
        } else {
            PointerLockMode::Off
        });
    }

    /// 切换当前会话窗口的 OS 级指针约束模式，并在平台能力不满足或激活失败时回落到 `Off` 以保持状态诚实。
    ///
    /// 返回是否确实处于目标模式，供上层在异步全屏/前台切换尚未落地时诚实重试而非误以为已锁定。
    pub fn set_mode(&self, next: PointerLockMode) -> bool {
        let _guard = self.mode_guard.lock().unwrap_or_else(|p| p.into_inner());
        let prev = self.current_mode();
        match next {
            PointerLockMode::Off => {
                if prev != PointerLockMode::Off {
                    self.release_to_off(prev);
                }
            }
            PointerLockMode::ConfineToWindow => {
                // 先退出旧的原始相对采样，避免从 `RelativeRaw` 切回办公围栏后继续回中或上报原始增量。
                self.hardware_raw_active.store(false, Ordering::Release);
                self.stop_worker_thread();
                if self.activate_confine_on_platform() {
                    self.mode.store(next.as_u8(), Ordering::Release);
                    let (release_raw, release_clip) = transition_global_counts(prev, next);
                    release_global_platform_lock(release_raw, release_clip);
                } else {
                    self.release_to_off(prev);
                }
            }
            PointerLockMode::RelativeRaw => {
                if self.activate_platform_raw_lock() {
                    self.hardware_raw_active.store(true, Ordering::Release);
                    self.mode.store(next.as_u8(), Ordering::Release);
                    let (release_raw, release_clip) = transition_global_counts(prev, next);
                    release_global_platform_lock(release_raw, release_clip);
                } else {
                    self.release_to_off(prev);
                }
            }
        }
        self.current_mode() == next
    }

    /// 激活当前平台的桌面绝对坐标窗口围栏；非 Windows 平台严格返回 `false`，绝不伪造成功态。
    fn activate_confine_on_platform(&self) -> bool {
        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            win32_raw::activate_confine_for_hwnd(hwnd)
        }

        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 激活当前平台的底层原始鼠标采集与光标锁定，成功返回 `true`。
    fn activate_platform_raw_lock(&self) -> bool {
        let Some(cb) = &self.on_delta else {
            return false;
        };

        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            win32_raw::activate_relative_for_hwnd(hwnd, Arc::clone(cb))
        }

        #[cfg(target_os = "macos")]
        {
            self.stop_worker_thread();
            macos_raw::activate(Arc::clone(cb), &self.worker_stop)
        }

        #[cfg(target_os = "linux")]
        {
            self.stop_worker_thread();
            let x11_win = self.x11_window.load(Ordering::Acquire);
            x11_raw::activate(x11_win, Arc::clone(cb), &self.worker_stop)
        }

        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = cb;
            false
        }
    }

    /// 将当前句柄彻底释放至 `Off`，停用槽位与后台线程并按归零信号分别释放全局 Raw 与 Clip 资源。
    fn release_to_off(&self, prev: PointerLockMode) {
        self.hardware_raw_active.store(false, Ordering::Release);
        self.stop_worker_thread();

        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                win32_raw::deactivate_for_hwnd(hwnd);
            }
        }

        self.mode
            .store(PointerLockMode::Off.as_u8(), Ordering::Release);
        let (release_raw, release_clip) = transition_global_counts(prev, PointerLockMode::Off);
        release_global_platform_lock(release_raw, release_clip);
    }

    /// 通知非 Windows 平台的锁鼠采样线程立即退出。
    fn stop_worker_thread(&self) {
        if let Some(stop) = self
            .worker_stop
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            stop.store(true, Ordering::Release);
        }
    }
}

impl Drop for PointerLockHandle {
    /// 句柄销毁时无条件解除锁鼠或光标围栏约束并清理窗口槽位映射，防止窗口关闭或异常退出导致系统鼠标被困。
    fn drop(&mut self) {
        let _ = self.set_mode(PointerLockMode::Off);
        #[cfg(windows)]
        {
            let hwnd = self.win32_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                win32_raw::unregister_slot(hwnd);
            }
        }
    }
}

/// 创建一个未绑定回调的占位锁鼠句柄（适用于仅需 `ConfineToWindow` 或状态切换的轻量场景）。
pub fn new_pointer_lock_handle() -> PointerLockHandle {
    PointerLockHandle {
        mode: AtomicU8::new(PointerLockMode::Off.as_u8()),
        hardware_raw_active: AtomicBool::new(false),
        win32_hwnd: AtomicIsize::new(0),
        x11_window: AtomicU64::new(0),
        on_delta: None,
        worker_stop: Mutex::new(None),
        mode_guard: Mutex::new(()),
    }
}

/// 创建绑定原始硬件位移回调的锁鼠句柄，供会话桥接将 `(dx, dy)` 零损直推 Plane 1 Datagram 发送队列。
pub fn new_pointer_lock_handle_with_callback(on_delta: RawMouseDeltaCallback) -> PointerLockHandle {
    PointerLockHandle {
        mode: AtomicU8::new(PointerLockMode::Off.as_u8()),
        hardware_raw_active: AtomicBool::new(false),
        win32_hwnd: AtomicIsize::new(0),
        x11_window: AtomicU64::new(0),
        on_delta: Some(on_delta),
        worker_stop: Mutex::new(None),
        mode_guard: Mutex::new(()),
    }
}

/// 按独立引用计数归零结果释放全局平台级 RawInput/关联与 `ClipCursor`，保证两者互不误伤。
fn release_global_platform_lock(release_raw: bool, release_clip: bool) {
    if release_raw {
        #[cfg(windows)]
        win32_raw::release_global_raw_only();

        #[cfg(target_os = "macos")]
        macos_raw::release_association();
    }
    if release_clip {
        #[cfg(windows)]
        win32_raw::release_global_clip_only();
    }
    #[cfg(not(windows))]
    let _ = release_clip;
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = release_raw;
}

#[cfg(test)]
#[path = "../../../tests/units/win_cursor_lock.rs"]
mod tests;
