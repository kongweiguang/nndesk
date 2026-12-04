//! Windows `WH_KEYBOARD_LL` 低级键盘钩子专用消息泵线程实现（`win_key_hook` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Once, atomic::Ordering};

use tracing::warn;
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
        },
        WindowsAndMessaging::{
            CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId,
            KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, SetWindowsHookExW, UnhookWindowsHookEx,
            WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

use super::{
    ANY_ACTIVE_CAPTURE, HookPhysicalModifiers, InputSender, ReliableInputEvent,
    classify_system_hook_key, registry, resolve_intercepted_hook_events,
};

static HOOK_THREAD_ONCE: Once = Once::new();

/// 懒启动单实例 Windows 低级键盘钩子专用消息泵线程（`WH_KEYBOARD_LL` 必须驻留在带 `GetMessageW` 循环的线程上）。
pub(super) fn ensure_windows_hook_thread() {
    HOOK_THREAD_ONCE.call_once(|| {
        if let Err(err) = std::thread::Builder::new()
            .name("nndesk-win-key-hook".to_string())
            .spawn(run_hook_message_loop)
        {
            warn!("启动 Windows 低级键盘钩子线程失败：{err}");
        }
    });
}

/// 钩子线程主循环：安装 `WH_KEYBOARD_LL` 并持续驱动 `GetMessageW` 消息泵。
fn run_hook_message_loop() {
    // SAFETY: `GetModuleHandleW(null)` 返回当前可执行模块句柄；`SetWindowsHookExW` 在当前线程安装全局低级键盘钩子并配对卸载。
    unsafe {
        let hmodule = GetModuleHandleW(std::ptr::null());
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hmodule, 0);
        if hook.is_null() {
            warn!(
                "SetWindowsHookExW(WH_KEYBOARD_LL) 安装失败，系统组合键接管将降级为 GPUI 本地事件"
            );
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
        UnhookWindowsHookEx(hook);
    }
}

/// 判断当前 Windows 前台窗口是否属于本 NNDesk 进程，避免在切换至其他应用时误拦全局快捷键。
fn is_foreground_window_in_current_process() -> bool {
    // SAFETY: 调用标准 Win32 API 查询当前前台窗口及其所属进程 PID。
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return false;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        pid != 0 && pid == std::process::id()
    }
}

/// 读取指定虚拟键当前的物理按下状态（最高位为 1 表示按下）。
fn is_vk_down(vk: u16) -> bool {
    // SAFETY: `GetAsyncKeyState` 为只读查询 Win32 API。
    unsafe { (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0 }
}

/// 原子查表并决定是否拦截当前按键：严格在释放全局锁后再返回待触发事件序列，杜绝钩子线程持锁阻塞。
fn try_claim_intercepted_events(
    vk_code: u32,
    scancode: u32,
    is_key_down: bool,
) -> Option<(InputSender, Vec<ReliableInputEvent>)> {
    let phys = HookPhysicalModifiers {
        ctrl: is_vk_down(VK_CONTROL),
        alt: is_vk_down(VK_MENU),
        shift: is_vk_down(VK_SHIFT),
        lwin: is_vk_down(VK_LWIN),
        rwin: is_vk_down(VK_RWIN),
    };
    if is_key_down && classify_system_hook_key(vk_code, phys.ctrl, phys.alt, phys.shift).is_none() {
        return None;
    }

    let mut reg = registry().try_lock().ok()?;
    let sender = reg
        .sessions
        .values()
        .find(|entry| entry.canvas_active && entry.capture_system_combos)
        .map(|entry| std::sync::Arc::clone(&entry.send_input))?;

    let events = resolve_intercepted_hook_events(
        &mut reg.intercepted_down,
        vk_code,
        scancode,
        is_key_down,
        phys,
    )?;
    Some((sender, events))
}

/// Windows `WH_KEYBOARD_LL` 低级键盘钩子回调：
/// 必须极速返回，跳过 `nCode < 0`、注入事件（`LLKHF_INJECTED`）、非活跃状态与非本进程前台窗口。
unsafe extern "system" fn low_level_keyboard_proc(
    ncode: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if ncode < 0 || !ANY_ACTIVE_CAPTURE.load(Ordering::Acquire) {
        // SAFETY: 未拦截时必须透传给下一个钩子链节点。
        return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
    }

    let is_key_down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
    let is_key_up = matches!(wparam as u32, WM_KEYUP | WM_SYSKEYUP);
    if (!is_key_down && !is_key_up) || lparam == 0 {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
    }

    // SAFETY: 当 `ncode >= 0` 且 `lparam != 0` 时，Windows 保证 `lparam` 指向有效的 `KBDLLHOOKSTRUCT`。
    let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    // 严禁拦截注入按键，彻底杜绝自环回（尤其是本机环回自测场景）。
    if (kb.flags & LLKHF_INJECTED) != 0 || !is_foreground_window_in_current_process() {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
    }

    if let Some((sender, events)) =
        try_claim_intercepted_events(kb.vkCode, kb.scanCode, is_key_down)
    {
        for event in events {
            sender(event);
        }
        return 1;
    }

    // SAFETY: 未匹配拦截集合的按键按标准链路透传。
    unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) }
}
