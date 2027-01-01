//! 会话窗口主线程识别、跨平台本地系统光标引用计数可见性同步与控制回执类型映射（`session_bridge` 子模块）。
//!
//! 原生光标隐藏采用「确认制」：每次 Hide/Show 调用必须检查操作系统返回值，
//! 将确认结果回写供 UI 层门禁使用——已知隐藏失败时绝不绘制自定义叠加光标，彻底杜绝双光标。
//!
//! @author kongweiguang

use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, ThreadId},
};

/// Windows/macOS 专用的有符号原子计数（显示计数 delta / 隐藏深度），
/// 仅在这两个平台编译，避免 Linux CI 出现未使用导入告警。
#[cfg(any(windows, target_os = "macos"))]
use std::sync::atomic::AtomicI32;

use nndesk_application::{ControlMessage, SystemControlKind};

/// Windows `ShowCursor` 隐藏循环上限，防止极端驱动状态导致无限循环。
#[cfg(windows)]
const MAX_SHOW_CURSOR_ITERS: u32 = 64;

/// Windows `ShowCursor` 隐藏/恢复的精确算术状态机（纯函数，生产与测试共用）。
///
/// 通过注入 `show_cursor: impl FnMut(bool) -> i32` 将算法与 Win32 API 解耦：
/// 生产环境传入真实 `ShowCursor`，单元测试传入模拟计数器，两者执行完全相同的代码路径。
///
/// - 隐藏（`visible = false`）：循环 `show_cursor(false)` 直到返回值 `< 0`，
///   累计每一次真实执行的递减次数；达到 `max_iters` 上限仍未隐藏时回滚本次递减并返回失败。
/// - 恢复（`visible = true`）：若 `owned_decrements <= 0` 则**不调用** `show_cursor` 直接返回成功；
///   否则精确执行 `owned_decrements` 次 `show_cursor(true)`，以**最后一次**调用的返回值判定是否可见，
///   绝不再额外调用一次 `ShowCursor(TRUE)` 造成计数漂移。
///
/// 返回 `(本次执行的递减/递增次数, 是否确认成功)`。
pub fn run_show_cursor_visibility_op(
    visible: bool,
    owned_decrements: i32,
    max_iters: u32,
    mut show_cursor: impl FnMut(bool) -> i32,
) -> (i32, bool) {
    if visible {
        // 恢复：owned <= 0 时不做任何 OS 调用，避免无意义的 +1 漂移。
        if owned_decrements <= 0 {
            return (0, true);
        }
        let mut last_count = 0;
        for _ in 0..owned_decrements {
            last_count = show_cursor(true);
        }
        // 以最后一次递增后的计数判定可见性，不再额外调用 ShowCursor(TRUE)。
        (owned_decrements, last_count >= 0)
    } else {
        // 隐藏：循环递减直到计数 < 0，累计每一次真实执行的递减。
        let mut decrements: i32 = 0;
        for _ in 0..max_iters {
            let count = show_cursor(false);
            decrements += 1;
            if count < 0 {
                return (decrements, true);
            }
        }
        // 达到上限仍未隐藏：回滚本次已执行的递减，避免计数泄漏。
        for _ in 0..decrements {
            let _ = show_cursor(true);
        }
        (0, false)
    }
}

/// macOS `CGDisplayHideCursor`/`CGDisplayShowCursor` 深度状态机（纯函数，生产与测试共用）。
///
/// 维护单一权威的 `hide_depth`（未完成的成功 hide 次数），通过注入的
/// `hide_fn`/`show_fn`（返回 `CGError`，0 表示成功）驱动：
///
/// - 隐藏：仅当 `hide_fn()` 返回 0 时 `hide_depth += 1` 并返回 `(new_depth, true)`；
///   失败时不修改深度、返回 `(current_depth, false)` 供桥接回滚所有权声明。
/// - 恢复：循环 `while hide_depth > 0` 调用 `show_fn()`；仅当返回 0 时 `hide_depth -= 1`；
///   任一调用失败立即停止，保留剩余深度并返回 `(remaining_depth, false)`，
///   桥接据此知道释放仍挂起、GUI 线程后续重试会精确清偿剩余深度；
///   深度归零时返回 `(0, true)`。
///
/// 返回 `(操作后剩余 hide_depth, 是否完全完成请求)`。
pub fn run_macos_cursor_depth_op(
    visible: bool,
    current_depth: i32,
    mut hide_fn: impl FnMut() -> i32,
    mut show_fn: impl FnMut() -> i32,
) -> (i32, bool) {
    if visible {
        let mut depth = current_depth.max(0);
        while depth > 0 {
            if show_fn() != 0 {
                // 释放失败：保留剩余深度，返回 false 供桥接知晓释放仍挂起。
                return (depth, false);
            }
            depth -= 1;
        }
        (0, true)
    } else if hide_fn() == 0 {
        (current_depth.max(0) + 1, true)
    } else {
        (current_depth.max(0), false)
    }
}

/// macOS `CGDisplayHideCursor`/`CGDisplayShowCursor` 与 1×1 全透明 `NSCursor` 协同操作（纯函数，生产与测试共用）。
///
/// 设计约束（Issue #98）：
/// - 隐藏时先执行 `CGDisplayHideCursor(0)`，**仅当返回成功（`CGError == 0`）**才启用透明 `NSCursor`，
///   失败时严禁启用透明光标，确保上层保持 `OS_CURSOR_HIDE_FAILED = true` 诚实回退 `NativeLocal`；
/// - 恢复时先按深度配对执行 `CGDisplayShowCursor(0)`，**仅当深度归零确认成功**后，
///   才调用 `restore_arrow_fn` 恢复 `arrowCursor` 并刷新窗口 cursor-rects 交还 GPUI。
pub fn run_macos_cursor_visibility_with_transparent_op(
    visible: bool,
    current_depth: i32,
    hide_fn: impl FnMut() -> i32,
    show_fn: impl FnMut() -> i32,
    apply_transparent_fn: impl FnOnce(),
    restore_arrow_fn: impl FnOnce(),
) -> (i32, bool) {
    let (new_depth, confirmed) =
        run_macos_cursor_depth_op(visible, current_depth, hide_fn, show_fn);
    if confirmed {
        if visible {
            restore_arrow_fn();
        } else {
            apply_transparent_fn();
        }
    }
    (new_depth, confirmed)
}

/// 纯函数判定是否应在隐藏态幂等重申 macOS 1×1 全透明 `NSCursor`：
/// 仅当目标隐藏、OS 已确认应用隐藏且不存在失败标记时才允许重申，防止隐藏失败或恢复态误压制原生指针。
pub const fn should_reassert_macos_transparent_cursor(
    should_hide: bool,
    applied: bool,
    hide_failed: bool,
) -> bool {
    should_hide && applied && !hide_failed
}

/// 在 GUI 主线程且当前已确认隐藏时幂等重申 macOS 1×1 全透明 `NSCursor`；
/// 非 macOS 平台、隐藏失败或未处于隐藏态时为零开销空操作。
pub fn reassert_hidden_cursor_if_active() {
    #[cfg(target_os = "macos")]
    {
        let should_hide = HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire) > 0;
        let applied = OS_CURSOR_HIDDEN_APPLIED.load(Ordering::Acquire);
        if should_reassert_macos_transparent_cursor(should_hide, applied, native_hide_failed())
            && is_gui_thread()
        {
            nndesk_infrastructure::platform::mac_cursor::apply_transparent_nscursor();
        }
    }
}

/// 进程级当前要求隐藏本地系统光标的会话持有者计数：多会话并行时仅在 `0 <-> 1` 边缘切换系统光标。
pub(super) static HIDDEN_CURSOR_OWNERS: AtomicUsize = AtomicUsize::new(0);

/// 记录当前进程已向操作系统实际下发的系统光标隐藏态。
static OS_CURSOR_HIDDEN_APPLIED: AtomicBool = AtomicBool::new(false);

/// 记录最近一次原生光标隐藏是否已确认失败；UI 层读取此标志门禁自定义叠加绘制。
static OS_CURSOR_HIDE_FAILED: AtomicBool = AtomicBool::new(false);

/// Windows 下 nnDesk 自己通过 `ShowCursor(FALSE)` 累计执行的递减次数（正整数）。
/// 例如光标初始计数 `+2`：隐藏需执行 3 次 `ShowCursor(0)` 才到 `-1`，
/// 此处记录 `3`；恢复时精确执行 3 次 `ShowCursor(1)` 回到 `+2`，绝不暴力归零。
#[cfg(windows)]
static WIN_OWNED_HIDE_DELTA: AtomicI32 = AtomicI32::new(0);

/// macOS 下 `CGDisplayHideCursor` 成功执行且尚未配对 show 的次数（单一权威深度计数）。
#[cfg(target_os = "macos")]
static MAC_HIDE_DEPTH: AtomicI32 = AtomicI32::new(0);

/// 记录 GPUI 前台主线程 ID，用于在跨线程 Drop 会话或 UI 桥接调用时精确识别主渲染线程。
static GUI_THREAD_ID: Mutex<Option<ThreadId>> = Mutex::new(None);

/// 记录当前线程为 GPUI 主 UI 线程（在 `run_native_windows` 入口调用）。
pub fn record_gui_thread() {
    *GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner()) = Some(thread::current().id());
}

/// 判断当前线程是否属于已登记的 GPUI 主 UI 线程；若尚未登记（如纯后台单元测试），默认返回 `true` 以兼容光标测试。
pub fn is_gui_thread() -> bool {
    match *GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner()) {
        Some(gui_id) => thread::current().id() == gui_id,
        None => true,
    }
}

/// 严格判断当前线程是否为真实已启动的 GPUI 主窗口渲染线程（未启动窗口系统的无头测试线程返回 `false`）。
pub fn is_real_gui_thread() -> bool {
    (*GUI_THREAD_ID.lock().unwrap_or_else(|p| p.into_inner())) == Some(thread::current().id())
}

/// 返回当前进程级正在隐藏本地系统光标的活跃会话数量。
pub fn hidden_cursor_owner_count() -> usize {
    HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire)
}

/// 返回最近一次原生光标隐藏是否已确认失败。
pub fn native_hide_failed() -> bool {
    OS_CURSOR_HIDE_FAILED.load(Ordering::Acquire)
}

/// P2-01：GUI 线程执行 `sync_system_cursor_visibility` 后回写的最新原生可见性结果。
///
/// 由于 `WindowCommand::SyncSystemCursorVisibility` 是无载荷单元变体（定义于
/// `runtime_types.rs`，不在本 worker 文件所有权范围内），这里用进程级结果槽承载
/// GUI 线程的真实执行结果，供桥接层的重试任务与 `set_local_cursor_hidden` 查询：
/// - `(should_hide, succeeded, sequence)`：最近一次 GUI 同步的目标状态、真实结果与单调序号。
/// - 桥接层通过比对 `sequence` 判断是否有「新于自己上次派发」的 GUI 完成回报到达。
pub static LAST_NATIVE_CURSOR_VISIBILITY_RESULT: Mutex<Option<(bool, bool, u64)>> =
    Mutex::new(None);

/// P2-01：GUI 线程处理器在执行 `sync_system_cursor_visibility` 后调用，回报真实结果。
///
/// `sequence` 由调用方（GUI 线程）单调递增，桥接层据此识别「本次派发对应的完成回报」。
pub fn record_native_cursor_visibility_result(should_hide: bool, succeeded: bool, sequence: u64) {
    *LAST_NATIVE_CURSOR_VISIBILITY_RESULT
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some((should_hide, succeeded, sequence));
}

/// P2-01：读取最近一次 GUI 线程回报的原生可见性结果。
pub fn last_native_cursor_visibility_result() -> Option<(bool, bool, u64)> {
    *LAST_NATIVE_CURSOR_VISIBILITY_RESULT
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// P2-01：进程级 GUI 同步序号生成器，每次派发 `SyncSystemCursorVisibility` 时递增。
pub static NATIVE_CURSOR_VISIBILITY_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// P2-01：分配下一个 GUI 同步序号。
pub fn next_native_cursor_visibility_sequence() -> u64 {
    NATIVE_CURSOR_VISIBILITY_SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1
}

/// 返回当前平台是否支持可靠的原生光标隐藏。
///
/// Linux 下仅 X11 会话支持（通过 XFixes 隐藏指针），Wayland 无全局隐藏 API 诚实返回 `false`。
pub fn native_hide_supported() -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// 在 GPUI 主线程依据进程级 `HIDDEN_CURSOR_OWNERS` 幂等对齐本地系统光标可见性。
///
/// 返回操作系统是否确认接受本次可见性请求；失败时置位 `OS_CURSOR_HIDE_FAILED`。
///
/// 关键约束：`OS_CURSOR_HIDDEN_APPLIED` 仅在 native hide/show **成功后**才提交，
/// 绝不在调用前预写，避免失败时留下「已应用」的幻影状态。
///
/// P2-01：每次执行（含幂等 fast-path）均分配新的单调序号，并将真实结果
/// `(should_hide, succeeded, sequence)` 写入 `LAST_NATIVE_CURSOR_VISIBILITY_RESULT`，
/// 使同步 GUI 调用与异步 `WindowCommand::SyncSystemCursorVisibility` 均被序号精确记录。
pub fn sync_system_cursor_visibility() -> bool {
    let should_hide = HIDDEN_CURSOR_OWNERS.load(Ordering::Acquire) > 0;
    let prev_applied = OS_CURSOR_HIDDEN_APPLIED.load(Ordering::Acquire);
    let succeeded = if prev_applied == should_hide {
        let ok = !should_hide || !native_hide_failed();
        if should_reassert_macos_transparent_cursor(should_hide, prev_applied, native_hide_failed())
        {
            reassert_hidden_cursor_if_active();
        }
        ok
    } else {
        let confirmed = set_system_cursor_visible(!should_hide);
        if confirmed {
            // 仅在 OS 确认后才提交已应用状态。
            OS_CURSOR_HIDDEN_APPLIED.store(should_hide, Ordering::Release);
        }
        OS_CURSOR_HIDE_FAILED.store(should_hide && !confirmed, Ordering::Release);
        confirmed
    };
    let sequence = next_native_cursor_visibility_sequence();
    record_native_cursor_visibility_result(should_hide, succeeded, sequence);
    succeeded
}

/// 原子递减进程级光标隐藏持有者计数并返回递减前数值。
pub(super) fn decrement_hidden_cursor_owners() -> usize {
    HIDDEN_CURSOR_OWNERS
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            Some(current.saturating_sub(1))
        })
        .unwrap_or(0)
}

/// 将需要被控端回执的 `ControlMessage` 映射到对应 `SystemControlKind`（供指令发送失败本地兜底回执使用）。
pub(super) fn control_message_to_system_kind(
    message: &ControlMessage,
) -> Option<SystemControlKind> {
    match message {
        ControlMessage::PrivacyScreen { .. } | ControlMessage::SetPrivacyMode { .. } => {
            Some(SystemControlKind::PrivacyScreen)
        }
        ControlMessage::LockRemoteInput { .. } | ControlMessage::TrackedLockRemoteInput { .. } => {
            Some(SystemControlKind::LockRemoteInput)
        }
        ControlMessage::TrackedSetPrivacyMode { .. } => Some(SystemControlKind::PrivacyScreen),
        ControlMessage::MuteHostAudio { .. } => Some(SystemControlKind::MuteHostAudio),
        ControlMessage::RequestVirtualDisplay { .. }
        | ControlMessage::AttachVirtualDisplay { .. } => Some(SystemControlKind::VirtualDisplay),
        ControlMessage::DetachVirtualDisplay { .. } => {
            Some(SystemControlKind::DetachVirtualDisplay)
        }
        ControlMessage::RestoreDisplays => Some(SystemControlKind::RestoreDisplays),
        ControlMessage::PowerAction(action) => Some(SystemControlKind::PowerAction(*action)),
        ControlMessage::SetMicPassthrough { .. } => Some(SystemControlKind::MicPassthrough),
        ControlMessage::SetVoiceIntercom { .. } => Some(SystemControlKind::VoiceIntercom),
        ControlMessage::SetDisplayMode { .. } => Some(SystemControlKind::DisplayMode),
        ControlMessage::SetDisplayScale { .. } | ControlMessage::SetDisplayDpiScale { .. } => {
            Some(SystemControlKind::DisplayScale)
        }
        ControlMessage::LaunchRemoteApp { .. } => Some(SystemControlKind::LaunchApp),
        ControlMessage::SetHardwareCodec { .. } => Some(SystemControlKind::HardwareCodec),
        ControlMessage::RequestInputElevation => Some(SystemControlKind::EnableHostService),
        _ => None,
    }
}

/// 切换本地系统光标可见性并返回操作系统确认结果。
///
/// - **Windows**：隐藏时循环 `ShowCursor(0)` 并精确计数每一次递减，恢复时按相同次数执行
///   `ShowCursor(1)`，实现精确算术还原（初始 `+2` → 隐藏 3 次到 `-1` → 恢复 3 次回 `+2`）。
/// - **macOS**：仅在 `CGDisplayHideCursor(0) == 0` 时递增深度，仅在 `CGDisplayShowCursor(0) == 0`
///   时递减；释放失败的 show 次数滞留为待恢复，所有权计数与 OS 状态始终如实。
/// - **Linux X11**：通过持有的常驻 X11 连接调用 XFixes 隐藏/显示指针；
///   Wayland 无全局隐藏 API 时诚实返回 `false`。
fn set_system_cursor_visible(visible: bool) -> bool {
    #[cfg(windows)]
    {
        win32_set_cursor_visible(visible)
    }
    #[cfg(target_os = "macos")]
    {
        macos_set_cursor_visible(visible)
    }
    #[cfg(target_os = "linux")]
    {
        // Wayland 无全局隐藏 API，诚实返回 false。
        if std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_none() {
            return false;
        }
        super::x11_cursor::x11_set_cursor_visible(visible)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = visible;
        false
    }
}

/// Windows 下按精确算术隐藏/恢复系统光标。
///
/// 委托给 `run_show_cursor_visibility_op` 纯状态机，生产环境注入真实 `ShowCursor`，
/// 与单元测试执行完全相同的算法路径，彻底消除恢复时多余 `ShowCursor(TRUE)` 的计数漂移。
#[cfg(windows)]
fn win32_set_cursor_visible(visible: bool) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShowCursor(b_show: i32) -> i32;
    }
    // SAFETY: `ShowCursor` 为线程安全的用户态 API，返回值即调用后的显示计数。
    let show_cursor = |b_show: bool| unsafe { ShowCursor(i32::from(b_show)) };
    if visible {
        // 原子交换出本进程累计的递减次数，精确执行相同次数的递增。
        let owned = WIN_OWNED_HIDE_DELTA.swap(0, Ordering::AcqRel);
        let (_, confirmed) =
            run_show_cursor_visibility_op(true, owned, MAX_SHOW_CURSOR_ITERS, show_cursor);
        confirmed
    } else {
        let (decrements, confirmed) =
            run_show_cursor_visibility_op(false, 0, MAX_SHOW_CURSOR_ITERS, show_cursor);
        if confirmed {
            WIN_OWNED_HIDE_DELTA.fetch_add(decrements, Ordering::AcqRel);
        }
        confirmed
    }
}

/// macOS 下按单一权威深度计数隐藏/恢复系统光标。
///
/// 委托给 `run_macos_cursor_depth_op` 纯状态机：仅在 `CGError == 0` 时推进深度，
/// 释放失败时保留剩余深度并返回 `false`，供桥接知晓释放仍挂起、后续重试精确清偿。
#[cfg(target_os = "macos")]
fn macos_set_cursor_visible(visible: bool) -> bool {
    const K_CG_NULL_DIRECT_DISPLAY: u32 = 0;
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayHideCursor(display: u32) -> i32;
        fn CGDisplayShowCursor(display: u32) -> i32;
    }
    // SAFETY: 返回 `CGError`，0 表示成功。
    let hide_fn = || unsafe { CGDisplayHideCursor(K_CG_NULL_DIRECT_DISPLAY) };
    let show_fn = || unsafe { CGDisplayShowCursor(K_CG_NULL_DIRECT_DISPLAY) };
    let current_depth = MAC_HIDE_DEPTH.load(Ordering::Acquire);
    let (new_depth, confirmed) = run_macos_cursor_visibility_with_transparent_op(
        visible,
        current_depth,
        hide_fn,
        show_fn,
        nndesk_infrastructure::platform::mac_cursor::apply_transparent_nscursor,
        nndesk_infrastructure::platform::mac_cursor::restore_arrow_and_invalidate_cursor_rects,
    );
    MAC_HIDE_DEPTH.store(new_depth, Ordering::Release);
    confirmed
}
