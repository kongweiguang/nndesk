//! Windows 独立应用窗口前台激活、线程输入队列附着与遮挡采样实现（`standalone_activation` 子模块）。
//!
//! @author kongweiguang

use super::{
    ActivationExecutor, ActivationHooks, ActivationOutcome, ActivationTask, ActivationValidator,
    ActivationWindowInstance, OcclusionHit, SampleRect, ThreadInputAttach,
    TopmostRecoveryCoordinator, TopmostRecoveryOps, ZOrderBackend, ZOrderOutcome, failure_reason,
    intersect_sample_rect, is_occluded_from_hits, is_verified_owned_transient,
    occlusion_sample_points, z_order_round_trip,
};
use nndesk_session_core::{ForegroundFacts, is_owned_effective_foreground};
use std::{
    ffi::c_void,
    mem::size_of,
    sync::{Arc, OnceLock},
    time::Instant,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HWND, POINT, RECT},
    System::Threading::{
        AttachThreadInput, GetCurrentThreadId, GetProcessTimes, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::WindowsAndMessaging::{
        BringWindowToTop, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW,
        GetForegroundWindow, GetSystemMetrics, GetWindow, GetWindowLongW, GetWindowRect,
        GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsHungAppWindow, IsIconic,
        IsWindow, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SetForegroundWindow, SetWindowPos, ShowWindowAsync, WS_EX_TOPMOST, WindowFromPoint,
    },
};

/// 扩展 DWM 窗口外框属性编号，避免依赖额外 feature 或手写 ABI 结构。
const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;

#[link(name = "dwmapi")]
unsafe extern "system" {
    // 读取 DWM 扩展外框，失败时退回普通窗口矩形。
    pub(super) fn DwmGetWindowAttribute(
        hwnd: HWND,
        attribute: u32,
        value: *mut c_void,
        len: u32,
    ) -> i32;
}

/// 将已验证的原生句柄转换为 windows-sys 句柄，仅在系统钩子内部使用。
fn hwnd(handle: u64) -> HWND {
    handle as usize as HWND
}

/// 原始前台观测快照，持有窗口类别字符串以构造不分配共享判定输入。
struct RawForeground {
    owner: Option<u64>,
    pid: u32,
    visible: bool,
    minimized: bool,
    owner_disabled: bool,
    class_name: String,
    popup_style: bool,
    tool_or_no_activate: bool,
}

/// 读取当前前台窗口的原始归属与样式事实，供共享前台策略统一判定。
fn foreground_facts(fg: HWND) -> Option<RawForeground> {
    if fg.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(fg, &mut pid);
    }
    let owner = unsafe { GetWindow(fg, GW_OWNER) };
    let style = unsafe { GetWindowLongW(fg, GWL_STYLE) } as u32;
    let extended = unsafe { GetWindowLongW(fg, GWL_EXSTYLE) } as u32;
    let mut class = [0u16; 256];
    let len = unsafe { GetClassNameW(fg, class.as_mut_ptr(), class.len() as i32) };
    let class_name = if len > 0 {
        String::from_utf16_lossy(&class[..len as usize])
    } else {
        String::new()
    };
    Some(RawForeground {
        owner: (!owner.is_null()).then_some(owner as usize as u64),
        pid,
        visible: unsafe { IsWindowVisible(fg) } != 0,
        minimized: unsafe { IsIconic(fg) } != 0,
        owner_disabled: !owner.is_null() && unsafe { IsWindowEnabled(owner) } == 0,
        class_name,
        popup_style: style & 0x8000_0000 != 0,
        tool_or_no_activate: extended & (0x0800_0000 | 0x0000_0080) != 0,
    })
}

/// 目标自身或其同进程可见未最小化的归属瞬态菜单浮层位于前台时，绝不抢走菜单焦点。
fn is_foreground(handle: u64) -> bool {
    let window = hwnd(handle);
    if window.is_null() {
        return false;
    }
    let fg = unsafe { GetForegroundWindow() };
    let Some(raw) = foreground_facts(fg) else {
        return false;
    };
    let mut target_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(window, &mut target_pid);
    }
    let facts = ForegroundFacts {
        handle: fg as usize as u64,
        owner: raw.owner,
        pid: raw.pid,
        visible: raw.visible,
        minimized: raw.minimized,
        owner_disabled: raw.owner_disabled,
        class_name: &raw.class_name,
        popup_style: raw.popup_style,
        tool_or_no_activate: raw.tool_or_no_activate,
    };
    is_owned_effective_foreground(handle, target_pid, &facts)
}

/// 查询目标是否处于最小化状态，用于 Restore 的前置观察。
fn is_iconic(handle: u64) -> bool {
    unsafe { IsIconic(hwnd(handle)) != 0 }
}

/// 只异步发出一次最小化恢复，不等待窗口消息循环或阻塞会话泵。
fn show_restore(handle: u64) {
    unsafe {
        let _ = ShowWindowAsync(hwnd(handle), SW_RESTORE);
    }
}

/// 将 `WS_POPUP` 与工具/不激活样式转换为共享瞬态浮层判据所需的布尔位。
fn transient_popup_style(style: u32, extended: u32) -> (bool, bool) {
    (
        style & 0x8000_0000 != 0,
        extended & (0x0800_0000 | 0x0000_0080) != 0,
    )
}

/// 判断命中窗口是否为目标的归属瞬态菜单浮层，供多点遮挡采样将其视为非遮挡。
fn is_owned_transient_popup(window: HWND, target_pid: u32, candidate: HWND) -> bool {
    if candidate.is_null() || target_pid == 0 {
        return false;
    }
    let owner = unsafe { GetWindow(candidate, GW_OWNER) };
    if owner != window {
        return false;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(candidate, &mut pid);
    }
    if pid != target_pid
        || unsafe { IsWindowVisible(candidate) } == 0
        || unsafe { IsIconic(candidate) } != 0
    {
        return false;
    }
    let style = unsafe { GetWindowLongW(candidate, GWL_STYLE) } as u32;
    let extended = unsafe { GetWindowLongW(candidate, GWL_EXSTYLE) } as u32;
    let mut class = [0u16; 256];
    let len = unsafe { GetClassNameW(candidate, class.as_mut_ptr(), class.len() as i32) };
    let class_name = if len > 0 {
        String::from_utf16_lossy(&class[..len as usize])
    } else {
        String::new()
    };
    let (popup_style, tool_or_no_activate) = transient_popup_style(style, extended);
    let owner_disabled = unsafe { IsWindowEnabled(window) } == 0;
    is_verified_owned_transient(
        &class_name,
        owner_disabled,
        popup_style,
        tool_or_no_activate,
    )
}

/// 实时查询目标窗口当前所属的完整进程实例身份，窗口销毁或进程失效时返回 `None`。
fn query_window_instance(handle: u64) -> Option<ActivationWindowInstance> {
    let window = hwnd(handle);
    if window.is_null() || unsafe { IsWindow(window) } == 0 {
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(window, &mut pid);
    }
    if pid == 0 {
        return None;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok =
        unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) } != 0;
    unsafe {
        CloseHandle(process);
    }
    if !ok {
        return None;
    }
    let process_create_time_100ns =
        (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    (process_create_time_100ns != 0).then_some(ActivationWindowInstance {
        handle,
        pid,
        process_create_time_100ns,
    })
}

/// 残留置顶清理 `SetWindowPos` 标志：必须携带 `SWP_ASYNCWINDOWPOS`，防止无响应窗口同步阻塞调用线程。
pub(super) const CLEAR_TOPMOST_SWP_FLAGS: u32 =
    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;

struct Win32TopmostOps;

impl TopmostRecoveryOps for Win32TopmostOps {
    /// 仅在目标仍存在且 `(pid, process_create_time_100ns)` 完全匹配时返回 `true`。
    fn is_same_alive_instance(&self, instance: ActivationWindowInstance) -> bool {
        query_window_instance(instance.handle) == Some(instance)
    }

    /// 读取当前 `WS_EX_TOPMOST` 样式位。
    fn is_topmost(&self, handle: u64) -> bool {
        let extended = unsafe { GetWindowLongW(hwnd(handle), GWL_EXSTYLE) } as u32;
        extended & WS_EX_TOPMOST != 0
    }

    /// 主动尝试执行一次异步 `HWND_NOTOPMOST` 降级，避免无响应窗口同步卡住调用线程。
    fn try_clear_topmost(&self, handle: u64) -> bool {
        unsafe {
            SetWindowPos(
                hwnd(handle),
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                CLEAR_TOPMOST_SWP_FLAGS,
            ) != 0
        }
    }
}

/// 进程级残留置顶主动恢复协调器；降级失败后自动调度有界退避后台恢复任务。
pub(super) fn topmost_recovery() -> &'static TopmostRecoveryCoordinator {
    static RECOVERY: OnceLock<TopmostRecoveryCoordinator> = OnceLock::new();
    RECOVERY.get_or_init(|| TopmostRecoveryCoordinator::new(Arc::new(Win32TopmostOps)))
}

/// Windows 实际的 Z 序操作后端，统一检查 `SetWindowPos` 返回值、`WS_EX_TOPMOST` 样式与实例身份。
struct WindowsZOrder;

impl ZOrderBackend for WindowsZOrder {
    /// 对目标执行置顶或取消置顶，并返回系统调用是否成功。
    fn set_topmost(&mut self, handle: u64, topmost: bool, async_window_pos: bool) -> bool {
        const FLAGS: u32 = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let flags = if async_window_pos {
            FLAGS | SWP_ASYNCWINDOWPOS
        } else {
            FLAGS
        };
        let after = if topmost {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        unsafe { SetWindowPos(hwnd(handle), after, 0, 0, 0, 0, flags) != 0 }
    }

    /// 查询当前扩展样式是否确实置顶，供降级回滚核对而非仅信任系统返回值。
    fn is_topmost(&self, handle: u64) -> bool {
        Win32TopmostOps.is_topmost(handle)
    }

    /// 核对窗口仍存活且实例身份一致，防止 HWND 复用造成误清理。
    fn window_alive_and_same_instance(&self, instance: ActivationWindowInstance) -> bool {
        Win32TopmostOps.is_same_alive_instance(instance)
    }

    /// 降级失败后登记完整窗口实例身份，并立即调度有界退避后台主动恢复任务。
    fn defer_cleanup(&mut self, instance: ActivationWindowInstance, original_topmost: bool) {
        topmost_recovery().defer_cleanup(instance, original_topmost);
    }

    /// 查询绑定同一实例身份的残留记录，HWND 复用时不冒充旧窗口残留。
    fn cleanup_pending(&self, instance: ActivationWindowInstance) -> bool {
        topmost_recovery().cleanup_pending(instance)
    }

    /// 校验实例身份后主动尝试一次 `HWND_NOTOPMOST` 清理，窗口销毁或身份变更时直接淘汰记录。
    fn confirm_cleanup(&mut self, instance: ActivationWindowInstance) -> bool {
        topmost_recovery().confirm_cleanup(instance)
    }
}

/// 进程级按目标隔离执行器；Session 只调用其非阻塞 submit/take_result。
pub(super) fn global() -> &'static ActivationExecutor {
    static EXECUTOR: OnceLock<ActivationExecutor> = OnceLock::new();
    EXECUTOR.get_or_init(|| ActivationExecutor::new(Arc::new(execute_activation)))
}

/// worker 内执行完整激活并在同一线程采集失败原因，主循环不做阻塞式遮挡查询。
fn execute_activation(task: ActivationTask) -> ActivationOutcome {
    if set_foreground_inner(&task) {
        return ActivationOutcome::succeeded();
    }
    let hooks = hooks(Arc::new(|| true));
    ActivationOutcome::failed(failure_reason(task.request().handle, &hooks))
}

/// 常规无 TOPMOST 激活优先；每个可能阻塞的阶段前都复验实例、取消态和绝对截止时间。
fn set_foreground_inner(task: &ActivationTask) -> bool {
    let handle = task.request().handle;
    let window = hwnd(handle);
    if window.is_null() || !task.valid(Instant::now()) {
        return false;
    }
    let mut result = unsafe {
        let _ = BringWindowToTop(window);
        SetForegroundWindow(window)
    };
    if is_foreground(handle) {
        return task.valid(Instant::now());
    }
    if !task.valid(Instant::now()) {
        return false;
    }
    let fg = unsafe { GetForegroundWindow() };
    if !fg.is_null() && unsafe { IsHungAppWindow(fg) } == 0 {
        let current = unsafe { GetCurrentThreadId() };
        let fg_tid = unsafe { GetWindowThreadProcessId(fg, std::ptr::null_mut()) };
        if fg_tid != 0 && fg_tid != current && task.valid(Instant::now()) {
            let attachment = ThreadInputAttach::attach_with(
                current,
                fg_tid,
                |current, other| unsafe { AttachThreadInput(current, other, 1) } != 0,
                |current, other| {
                    let _ = unsafe { AttachThreadInput(current, other, 0) };
                },
            );
            if task.valid(Instant::now()) {
                result = unsafe {
                    let _ = BringWindowToTop(window);
                    SetForegroundWindow(window)
                };
            }
            drop(attachment);
            if is_foreground(handle) {
                return task.valid(Instant::now());
            }
        }
    }
    if !is_foreground(handle) {
        if !task.valid(Instant::now()) {
            return false;
        }
        let mut backend = WindowsZOrder;
        match z_order_round_trip(task.request().window_instance, &mut backend) {
            ZOrderOutcome::Failed | ZOrderOutcome::CleanupRequired => return false,
            ZOrderOutcome::Restored => {
                if !task.valid(Instant::now()) {
                    return false;
                }
                result = unsafe { SetForegroundWindow(window) };
            }
            ZOrderOutcome::SkippedAlreadyTopmost => {}
        }
    }
    task.valid(Instant::now()) && (is_foreground(handle) || result != 0)
}

/// 使用 DWM 外框与虚拟桌面交集采样中心及四个内缩象限，归属瞬态浮层不算遮挡。
fn occluded(handle: u64) -> bool {
    let window = hwnd(handle);
    if window.is_null() {
        return false;
    }
    let mut area = RECT::default();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut area).cast(),
            size_of::<RECT>() as u32,
        )
    } >= 0;
    if !dwm_ok && unsafe { GetWindowRect(window, &mut area) } == 0 {
        return false;
    }
    let Some(width) = area.right.checked_sub(area.left) else {
        return false;
    };
    let Some(height) = area.bottom.checked_sub(area.top) else {
        return false;
    };
    if width <= 0 || height <= 0 {
        return false;
    }
    let window_rect = SampleRect {
        left: area.left,
        top: area.top,
        width,
        height,
    };
    let desktop = SampleRect {
        left: unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) },
        top: unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) },
        width: unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) },
        height: unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) },
    };
    let Some(clipped) = intersect_sample_rect(window_rect, desktop) else {
        return false;
    };
    let mut target_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(window, &mut target_pid);
    }
    let hits: Vec<_> = occlusion_sample_points(clipped)
        .into_iter()
        .map(|(x, y)| {
            let hit = unsafe { WindowFromPoint(POINT { x, y }) };
            if hit.is_null() {
                return OcclusionHit::Ambiguous;
            }
            let root = unsafe { GetAncestor(hit, GA_ROOT) };
            let root = if root.is_null() { hit } else { root };
            if root == window || is_owned_transient_popup(window, target_pid, root) {
                OcclusionHit::TargetOrOwned
            } else {
                OcclusionHit::Foreign
            }
        })
        .collect();
    is_occluded_from_hits(&hits)
}

/// 组装生产回调；set_foreground 只做有界 try_send，validator 在 worker 执行前复验。
pub(super) fn hooks(validate: ActivationValidator) -> ActivationHooks<'static> {
    ActivationHooks {
        is_foreground: Box::new(is_foreground),
        is_iconic: Box::new(is_iconic),
        show_restore: Box::new(show_restore),
        set_foreground: Box::new(move |request, deadline| {
            global().submit(request, deadline, validate.clone())
        }),
        occluded: Box::new(occluded),
    }
}
