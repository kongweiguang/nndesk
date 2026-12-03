//! Windows 低级系统键盘钩子（`WH_KEYBOARD_LL`）：在远控画布聚焦且开启“接管系统快捷键”时，
//! 拦截会被 Windows Shell/DWM 抢占的系统组合键（`Win`、`Alt+Tab`、`Alt+Esc`、`Ctrl+Esc`、
//! `Alt+F4`、`PrintScreen`）并转发到远端，同时严格放行 NNDesk 本地保留快捷键与非本进程前台窗口。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_domain::SessionId;
use nndesk_protocol::{KeyState, ModifierFlags, ReliableInputEvent};

/// 供 `win_key_hook` 转发拦截到的可靠键盘事件的回调类型。
#[cfg(windows)]
type InputSender = Arc<dyn Fn(ReliableInputEvent) + Send + Sync>;

/// 单个已注册远控会话在全局钩子表中的运行状态。
struct HookSessionEntry {
    canvas_active: bool,
    capture_system_combos: bool,
    #[cfg(windows)]
    send_input: InputSender,
}

/// 进程级键盘钩子注册表与快速通路状态。
struct HookRegistry {
    sessions: HashMap<SessionId, HookSessionEntry>,
    #[cfg(windows)]
    intercepted_down: HashMap<u32, u16>,
}

/// 全局注册表互斥锁（所有临界区仅做极短内存读写，绝不持锁调用外部回调或阻塞）。
static REGISTRY: OnceLock<Mutex<HookRegistry>> = OnceLock::new();
/// 无锁快速通路标志：无任何活跃捕获会话时钩子回调单次原子读即刻透传。
static ANY_ACTIVE_CAPTURE: AtomicBool = AtomicBool::new(false);

/// 获取或初始化进程级钩子注册表。
fn registry() -> &'static Mutex<HookRegistry> {
    REGISTRY.get_or_init(|| {
        Mutex::new(HookRegistry {
            sessions: HashMap::new(),
            #[cfg(windows)]
            intercepted_down: HashMap::new(),
        })
    })
}

/// 根据注册表当前条目重新计算无锁快速通路标志。
fn refresh_active_flag(reg: &HookRegistry) {
    let any_active = reg
        .sessions
        .values()
        .any(|entry| entry.canvas_active && entry.capture_system_combos);
    ANY_ACTIVE_CAPTURE.store(any_active, Ordering::Release);
}

/// 将钩子停用、切换会话或销毁前残留的已拦截按键列表转换为远端非修饰键释放事件：
/// 自动跳过修饰键区间（`0xE0..=0xE7`，由会话统一的 `release_all_modifiers` 负责释放），
/// 仅为 `Tab`/`Esc`/`F4`/`PrintScreen` 等非修饰键生成 `KeyState::Released` 补偿事件以防远端卡键。
pub fn build_non_modifier_release_events(
    intercepted_down: &[(u32, u16)],
) -> Vec<ReliableInputEvent> {
    intercepted_down
        .iter()
        .copied()
        .filter(|&(_vk_code, hid_usage)| !(0xE0..=0xE7).contains(&hid_usage))
        .map(|(_vk_code, hid_usage)| ReliableInputEvent::Key {
            scancode: 0,
            hid_usage: Some(hid_usage),
            state: KeyState::Released,
            modifiers: ModifierFlags::default(),
        })
        .collect()
}

/// 在释放全局注册表锁后，向目标会话补发全部残留被拦截非修饰键的 `KeyState::Released` 事件。
#[cfg(windows)]
fn dispatch_non_modifier_releases(sender: &InputSender, drained_keys: &[(u32, u16)]) {
    for event in build_non_modifier_release_events(drained_keys) {
        sender(event);
    }
}

/// 远控会话持有的系统快捷键钩子句柄；Drop 时自动从全局注册表注销，防止悬空回调与远端卡键。
pub struct KeyboardHookHandle {
    session_id: SessionId,
}

impl KeyboardHookHandle {
    /// 更新本会话的画布激活态与系统组合键接管开关；任一时刻最多只允许一个会话处于活跃接管态。
    /// 当活跃会话退出接管或被另一会话抢占时，先取出残留已拦截按键并释放互斥锁，再补发非修饰键释放事件。
    pub fn update_state(&self, canvas_active: bool, capture_system_combos: bool) {
        #[cfg(windows)]
        let mut pending_release: Option<(InputSender, Vec<(u32, u16)>)> = None;

        if let Ok(mut reg) = registry().lock() {
            let activating = canvas_active && capture_system_combos;
            if activating {
                #[cfg(windows)]
                let mut displaced_sender: Option<InputSender> = None;
                for (&other_id, entry) in reg.sessions.iter_mut() {
                    if other_id != self.session_id {
                        #[cfg(windows)]
                        if entry.canvas_active && entry.capture_system_combos {
                            displaced_sender = Some(Arc::clone(&entry.send_input));
                        }
                        entry.canvas_active = false;
                    }
                }
                #[cfg(windows)]
                if let Some(sender) = displaced_sender {
                    let drained: Vec<(u32, u16)> = reg.intercepted_down.drain().collect();
                    if !drained.is_empty() {
                        pending_release = Some((sender, drained));
                    }
                }
            }

            #[cfg(windows)]
            let mut was_active = false;
            #[cfg(windows)]
            let mut self_sender: Option<InputSender> = None;

            if let Some(entry) = reg.sessions.get_mut(&self.session_id) {
                #[cfg(windows)]
                {
                    was_active = entry.canvas_active && entry.capture_system_combos;
                    if !activating && was_active {
                        self_sender = Some(Arc::clone(&entry.send_input));
                    }
                }
                entry.canvas_active = canvas_active;
                entry.capture_system_combos = capture_system_combos;
            }
            #[cfg(windows)]
            if !activating && was_active {
                let drained: Vec<(u32, u16)> = reg.intercepted_down.drain().collect();
                if let Some(sender) = self_sender
                    && !drained.is_empty()
                {
                    pending_release = Some((sender, drained));
                }
            }
            refresh_active_flag(&reg);
        }

        #[cfg(windows)]
        if let Some((sender, drained)) = pending_release {
            dispatch_non_modifier_releases(&sender, &drained);
        }
    }
}

impl Drop for KeyboardHookHandle {
    /// 销毁句柄时立即注销会话并清理活跃标志；若该会话正处于活跃接管态，解锁后补发残留非修饰键释放事件。
    fn drop(&mut self) {
        #[cfg(windows)]
        let mut pending_release: Option<(InputSender, Vec<(u32, u16)>)> = None;

        if let Ok(mut reg) = registry().lock() {
            let removed = reg.sessions.remove(&self.session_id);
            #[cfg(windows)]
            if let Some(entry) = removed
                && entry.canvas_active
                && entry.capture_system_combos
            {
                let drained: Vec<(u32, u16)> = reg.intercepted_down.drain().collect();
                if !drained.is_empty() {
                    pending_release = Some((entry.send_input, drained));
                }
            }
            #[cfg(not(windows))]
            let _ = removed;
            refresh_active_flag(&reg);
        }

        #[cfg(windows)]
        if let Some((sender, drained)) = pending_release {
            dispatch_non_modifier_releases(&sender, &drained);
        }
    }
}

/// 为指定远控会话注册系统组合键低级钩子回调；Windows 下首次调用懒启动专用消息泵线程。
pub fn register_session_keyboard_hook(
    session_id: SessionId,
    send_input: Arc<dyn Fn(ReliableInputEvent) + Send + Sync>,
) -> KeyboardHookHandle {
    #[cfg(windows)]
    ensure_windows_hook_thread();

    #[cfg(not(windows))]
    let _ = send_input;

    if let Ok(mut reg) = registry().lock() {
        reg.sessions.insert(
            session_id,
            HookSessionEntry {
                canvas_active: false,
                capture_system_combos: false,
                #[cfg(windows)]
                send_input,
            },
        );
        refresh_active_flag(&reg);
    }

    KeyboardHookHandle { session_id }
}

/// 纯函数判定指定虚拟键码与修饰键组合是否应由低级钩子拦截并映射为远端 HID Usage ID：
/// - 显式放行 NNDesk 本地保留快捷键（`Ctrl+Alt + F/Left/Right/M/G/H/U/End/Delete/Backspace/[ / ]`），交由 GPUI 处理；
/// - 拦截会被 Windows Shell/DWM 抢占的系统热键：`LWin`/`RWin`、`Alt(+Shift)+Tab`、`Alt/Ctrl+Esc`、`Alt+F4`、`PrintScreen`；
/// - 返回 `Some(hid_usage)` 表示拦截并转发到远端，返回 `None` 表示原样透传给本地窗口与操作系统。
pub fn classify_system_hook_key(vk_code: u32, ctrl: bool, alt: bool, shift: bool) -> Option<u16> {
    let _ = shift;

    // 1. 严格放行 NNDesk 本地保留控制快捷键（Ctrl+Alt 组合），避免远端截走全屏/退出/切屏/菜单热键。
    if ctrl && alt && is_local_reserved_ctrl_alt_vk(vk_code) {
        return None;
    }

    // 2. 拦截会被 Windows Shell / DWM 截获的系统级组合键并转换为 USB HID Usage ID。
    match vk_code {
        // VK_LWIN -> HID Keyboard Left GUI (0xE3)
        0x5B => Some(0xE3),
        // VK_RWIN -> HID Keyboard Right GUI (0xE7)
        0x5C => Some(0xE7),
        // VK_TAB while Alt is held (Alt+Tab / Alt+Shift+Tab) -> HID Tab (0x2B)
        0x09 if alt => Some(0x2B),
        // VK_ESCAPE while Alt or Ctrl is held (Alt+Esc / Ctrl+Esc / Ctrl+Shift+Esc) -> HID Escape (0x29)
        0x1B if alt || ctrl => Some(0x29),
        // VK_F4 while Alt is held (Alt+F4) -> HID F4 (0x3D)
        0x73 if alt => Some(0x3D),
        // VK_SNAPSHOT (PrintScreen) -> HID PrintScreen (0x46)
        0x2C => Some(0x46),
        _ => None,
    }
}

/// 判断虚拟键码是否属于 NNDesk 本地保留的 `Ctrl+Alt+<Key>` 控制快捷键集合。
fn is_local_reserved_ctrl_alt_vk(vk_code: u32) -> bool {
    matches!(
        vk_code,
        0x46 // F（全屏切换）
            | 0x25 // Left（上一显示器）
            | 0x27 // Right（下一显示器）
            | 0x4D // M（切换工具栏/菜单）
            | 0x47 // G（指针锁/捕获切换）
            | 0x48 // H（快捷键帮助）
            | 0x55 // U（上传/文件）
            | 0x23 // End（断开会话）
            | 0x2E // Delete（发送 Ctrl+Alt+Del）
            | 0x08 // Backspace（发送特殊组合）
            | 0xDB // [ (VK_OEM_4)
            | 0xDD // ] (VK_OEM_6)
    )
}

/// 物理修饰键瞬时采样状态，由 Windows 低级键盘钩子通过 `GetAsyncKeyState` 采集后传入纯决策逻辑。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HookPhysicalModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub lwin: bool,
    pub rwin: bool,
}

/// 纯函数构造与当前拦截按键同步的 `ModifierFlags` 位图：
/// 除实时物理采样外，额外核对 `intercepted_down` 中已拦截的 `LWin`/`RWin`，
/// 避免 `Win` 被低级钩子吞掉后 `GetAsyncKeyState` 报告失真导致远端缺少 `META` 修饰位。
pub fn build_hook_modifiers(
    vk_code: u32,
    is_key_down: bool,
    phys: HookPhysicalModifiers,
    intercepted_down: &HashMap<u32, u16>,
) -> ModifierFlags {
    let mut flags = ModifierFlags::default();
    if phys.shift {
        flags = flags.with(ModifierFlags::SHIFT);
    }
    if phys.ctrl {
        flags = flags.with(ModifierFlags::CTRL);
    }
    if phys.alt {
        flags = flags.with(ModifierFlags::ALT);
    }
    let meta_down = match vk_code {
        0x5B => is_key_down || phys.rwin || intercepted_down.contains_key(&0x5C),
        0x5C => is_key_down || phys.lwin || intercepted_down.contains_key(&0x5B),
        _ => {
            phys.lwin
                || phys.rwin
                || intercepted_down.contains_key(&0x5B)
                || intercepted_down.contains_key(&0x5C)
        }
    };
    if meta_down {
        flags = flags.with(ModifierFlags::META);
    }
    flags
}

/// 纯函数执行单次低级键盘钩子拦截判定并生成待发送的 FIFO 可靠输入事件序列：
/// - `KeyDown`：命中系统组合键时记录至 `intercepted_down`；若为依赖 `Alt`/`Ctrl` 的组合键
///   （`Alt+Tab`/`Alt+F4`/`Alt+Esc`/`Ctrl+Esc`），在目标键之前同步前置幂等 `LCtrl(0xE0)`/`LAlt(0xE2)` 按下事件，
///   确保即使 GPUI UI 线程滞后半帧，远端也严格先看到修饰键再看到目标键；
/// - `KeyUp`：严格仅当 `intercepted_down` 中存在成对记录时才拦截并移除，绝不吞掉外部切入或未拦截按键的 `KeyUp`。
pub fn resolve_intercepted_hook_events(
    intercepted_down: &mut HashMap<u32, u16>,
    vk_code: u32,
    scancode: u32,
    is_key_down: bool,
    phys: HookPhysicalModifiers,
) -> Option<Vec<ReliableInputEvent>> {
    let hid_usage = if is_key_down {
        let hid = classify_system_hook_key(vk_code, phys.ctrl, phys.alt, phys.shift)?;
        intercepted_down.insert(vk_code, hid);
        hid
    } else {
        intercepted_down.remove(&vk_code)?
    };

    let modifiers = build_hook_modifiers(vk_code, is_key_down, phys, intercepted_down);
    let mut events = Vec::with_capacity(3);

    if is_key_down {
        let requires_ctrl = vk_code == 0x1B && phys.ctrl;
        let requires_alt = matches!(vk_code, 0x09 | 0x73 | 0x1B) && phys.alt;
        if requires_ctrl {
            events.push(ReliableInputEvent::Key {
                scancode: 0x1D,
                hid_usage: Some(0xE0),
                state: KeyState::Pressed,
                modifiers,
            });
        }
        if requires_alt {
            events.push(ReliableInputEvent::Key {
                scancode: 0x38,
                hid_usage: Some(0xE2),
                state: KeyState::Pressed,
                modifiers,
            });
        }
    }

    events.push(ReliableInputEvent::Key {
        scancode,
        hid_usage: Some(hid_usage),
        state: if is_key_down {
            KeyState::Pressed
        } else {
            KeyState::Released
        },
        modifiers,
    });
    Some(events)
}

#[cfg(windows)]
mod win_impl {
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
        if is_key_down
            && classify_system_hook_key(vk_code, phys.ctrl, phys.alt, phys.shift).is_none()
        {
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
}

#[cfg(windows)]
use win_impl::ensure_windows_hook_thread;
