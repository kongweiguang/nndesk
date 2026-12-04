//! Windows 防窥保护幕专用 GUI 线程控制器与 `WH_KEYBOARD_LL` 物理热键紧急锁屏调度实现。
//!
//! 关键防偷窥顺序保证：
//! - 当 `WH_KEYBOARD_LL` 捕获到真实物理按键（非 `LLKHF_INJECTED`）`Ctrl+Alt+P` 时，异步投递 `WM_APP_CURTAIN_EMERGENCY`；
//! - GUI 线程收到紧急信号后，**第一步立即解除 `BlockInput(FALSE)` 并同步执行 `LockWorkStation()`**，
//!   **第二步才销毁 `WDA_EXCLUDEFROMCAPTURE` 保护幕窗口**，确保撤幕前桌面已进入安全锁屏界面，零帧泄密！
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{
    ffi::c_void,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicIsize, AtomicU8, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use nndesk_domain::PrivacyScreenMode;
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
    Graphics::Gdi::{InvalidateRect, UpdateWindow},
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::{
            CallNextHookEx, DestroyWindow, DispatchMessageW, GetMessageW, HHOOK, KBDLLHOOKSTRUCT,
            MSG, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, SetWindowsHookExW,
            TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP,
            WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

use crate::{
    error::InfraError,
    platform::{
        win_privacy_curtain::{PhysicalEmergencyHotkeyTracker, current_emergency_callback},
        win_privacy_curtain_wnd::{
            WM_APP_CURTAIN_DISPLAY_CHANGE, destroy_curtain_windows,
            init_window_classes_and_cmd_hwnd, spawn_curtain_windows_for_all_monitors,
        },
    },
};

const WM_APP_CURTAIN_CMD: u32 = WM_APP + 0x41;
const WM_APP_CURTAIN_EMERGENCY: u32 = WM_APP + 0x43;
const COMMAND_REPLY_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(600);

static CONTROLLER: OnceLock<Mutex<Option<CurtainRuntime>>> = OnceLock::new();
/// 0 = Off, 1 = BlackoutCurtain（带提示文案）, 2 = MonitorPowerOff（全黑无字防唤醒保护幕）。
static ACTIVE_MODE_TAG: AtomicU8 = AtomicU8::new(0);
static HOOK_CMD_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK_TRACKER: OnceLock<Mutex<PhysicalEmergencyHotkeyTracker>> = OnceLock::new();

#[link(name = "user32")]
unsafe extern "system" {
    fn LockWorkStation() -> i32;
    fn BlockInput(f_block_it: i32) -> i32;
}

enum CurtainCommand {
    ApplyMode {
        mode: PrivacyScreenMode,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    Shutdown,
}

struct CurtainRuntime {
    cmd_hwnd_raw: isize,
    cmd_tx: mpsc::Sender<CurtainCommand>,
    done_rx: mpsc::Receiver<()>,
    join: Option<JoinHandle<()>>,
}

impl CurtainRuntime {
    fn spawn() -> Result<Self, InfraError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CurtainCommand>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, InfraError>>();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let join = thread::Builder::new()
            .name("nndesk-privacy-curtain".to_owned())
            .spawn(move || {
                run_curtain_gui_loop(cmd_rx, ready_tx);
                let _ = done_tx.send(());
            })
            .map_err(|err| InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("启动 Windows 隐私幕布 GUI 线程失败：{err}"),
            })?;

        let cmd_hwnd_raw = ready_rx.recv_timeout(COMMAND_REPLY_TIMEOUT).map_err(|_| {
            InfraError::SystemControl {
                action: "privacy_screen",
                reason: "等待 Windows 隐私幕布 GUI 线程初始化超时".to_owned(),
            }
        })??;

        Ok(Self {
            cmd_hwnd_raw,
            cmd_tx,
            done_rx,
            join: Some(join),
        })
    }

    fn apply_mode(&mut self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(CurtainCommand::ApplyMode {
                mode,
                reply: reply_tx,
            })
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "隐私幕布 GUI 线程命令通道已关闭".to_owned(),
            })?;
        let cmd_hwnd = HWND(self.cmd_hwnd_raw as *mut c_void);
        // SAFETY: `cmd_hwnd` 为本运行时 GUI 线程创建的有效隐藏消息窗口。
        unsafe {
            PostMessageW(Some(cmd_hwnd), WM_APP_CURTAIN_CMD, WPARAM(0), LPARAM(0)).map_err(
                |err| InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: format!("唤醒隐私幕布 GUI 线程失败：{err}"),
                },
            )?;
        }
        reply_rx
            .recv_timeout(COMMAND_REPLY_TIMEOUT)
            .map_err(|_| InfraError::SystemControl {
                action: "privacy_screen",
                reason: "等待 Windows 隐私幕布模式切换回执超时".to_owned(),
            })?
    }

    fn teardown(&mut self) {
        let _ = self.cmd_tx.send(CurtainCommand::Shutdown);
        let cmd_hwnd = HWND(self.cmd_hwnd_raw as *mut c_void);
        // SAFETY: 唤醒 GUI 线程执行 Shutdown 与 `PostQuitMessage`。
        let _ = unsafe { PostMessageW(Some(cmd_hwnd), WM_APP_CURTAIN_CMD, WPARAM(0), LPARAM(0)) };
        if self.done_rx.recv_timeout(SHUTDOWN_WAIT_TIMEOUT).is_ok()
            && let Some(handle) = self.join.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for CurtainRuntime {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// 读取当前实时生效的防窥模式。
pub(crate) fn active_mode() -> PrivacyScreenMode {
    match ACTIVE_MODE_TAG.load(Ordering::Acquire) {
        1 => PrivacyScreenMode::BlackoutCurtain,
        2 => PrivacyScreenMode::MonitorPowerOff,
        _ => PrivacyScreenMode::Off,
    }
}

fn encode_mode_tag(mode: PrivacyScreenMode) -> u8 {
    match mode {
        PrivacyScreenMode::Off => 0,
        PrivacyScreenMode::BlackoutCurtain => 1,
        PrivacyScreenMode::MonitorPowerOff => 2,
    }
}

/// 切换全局防窥保护幕模式。
pub(crate) fn set_mode(mode: PrivacyScreenMode) -> Result<(), InfraError> {
    let slot = CONTROLLER.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().map_err(|_| InfraError::SystemControl {
        action: "privacy_screen",
        reason: "Windows 隐私幕布控制器锁已中毒".to_owned(),
    })?;

    if mode == PrivacyScreenMode::Off {
        if let Some(runtime) = guard.as_mut() {
            let res = runtime.apply_mode(PrivacyScreenMode::Off);
            let _ = guard.take();
            ACTIVE_MODE_TAG.store(0, Ordering::Release);
            return res;
        }
        ACTIVE_MODE_TAG.store(0, Ordering::Release);
        return Ok(());
    }

    if guard.is_none() {
        *guard = Some(CurtainRuntime::spawn()?);
    }
    let runtime = guard.as_mut().ok_or_else(|| InfraError::SystemControl {
        action: "privacy_screen",
        reason: "隐私幕布运行时初始化异常".to_owned(),
    })?;
    let res = runtime.apply_mode(mode);
    if res.is_err() && active_mode() == PrivacyScreenMode::Off {
        let _ = guard.take();
    }
    res
}

/// 关闭并释放全局防窥幕布线程。
pub(crate) fn shutdown() {
    if let Some(slot) = CONTROLLER.get()
        && let Ok(mut guard) = slot.lock()
    {
        let _ = guard.take();
    }
    ACTIVE_MODE_TAG.store(0, Ordering::Release);
}

fn run_curtain_gui_loop(
    cmd_rx: mpsc::Receiver<CurtainCommand>,
    ready_tx: mpsc::Sender<Result<isize, InfraError>>,
) {
    // SAFETY: 创建窗口前设置线程级 Per-Monitor V2 DPI 感知，确保覆盖真实物理像素矩形。
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let (hinstance, cmd_hwnd) = match init_window_classes_and_cmd_hwnd() {
        Ok(pair) => {
            HOOK_CMD_HWND.store(pair.1.0 as isize, Ordering::Release);
            let _ = ready_tx.send(Ok(pair.1.0 as isize));
            pair
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    // SAFETY: 在当前消息泵线程安装 `WH_KEYBOARD_LL` 监听物理键盘 `Ctrl+Alt+P` 紧急退出。
    let mut kb_hook: Option<HHOOK> = unsafe {
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_kb_proc), Some(hinstance), 0).ok()
    };

    let mut curtain_hwnds: Vec<HWND> = Vec::new();
    let mut msg = MSG::default();

    loop {
        // SAFETY: 标准线程消息泵。
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if status.0 <= 0 {
            break;
        }
        if msg.message == WM_APP_CURTAIN_EMERGENCY {
            handle_physical_emergency_exit(&mut curtain_hwnds);
            continue;
        }
        if msg.message == WM_APP_CURTAIN_CMD {
            let mut should_quit = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    CurtainCommand::ApplyMode { mode, reply } => {
                        let res = apply_mode_on_gui_thread(hinstance, &mut curtain_hwnds, mode);
                        let _ = reply.send(res);
                    }
                    CurtainCommand::Shutdown => {
                        let _ = apply_mode_on_gui_thread(
                            hinstance,
                            &mut curtain_hwnds,
                            PrivacyScreenMode::Off,
                        );
                        should_quit = true;
                        break;
                    }
                }
            }
            if should_quit {
                HOOK_CMD_HWND.store(0, Ordering::Release);
                if let Some(hook) = kb_hook.take() {
                    // SAFETY: 销毁命令窗口前先卸载键盘钩子，杜绝向已销毁句柄投递消息。
                    let _ = unsafe { UnhookWindowsHookEx(hook) };
                }
                // SAFETY: 退出消息泵前销毁隐藏命令窗口。
                unsafe {
                    let _ = DestroyWindow(cmd_hwnd);
                    PostQuitMessage(0);
                }
                break;
            }
            continue;
        }
        if msg.message == WM_APP_CURTAIN_DISPLAY_CHANGE {
            let mut pending = MSG::default();
            // SAFETY: 合并积压的显示变更通知。
            while unsafe {
                PeekMessageW(
                    &mut pending,
                    Some(cmd_hwnd),
                    WM_APP_CURTAIN_DISPLAY_CHANGE,
                    WM_APP_CURTAIN_DISPLAY_CHANGE,
                    PM_REMOVE,
                )
                .as_bool()
            } {}
            if active_mode() != PrivacyScreenMode::Off
                && !curtain_hwnds.is_empty()
                && let Ok(new_hwnds) = spawn_curtain_windows_for_all_monitors(hinstance)
            {
                destroy_curtain_windows(&mut curtain_hwnds);
                curtain_hwnds = new_hwnds;
            }
            continue;
        }
        // SAFETY: 常规窗口绘制消息分发。
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    HOOK_CMD_HWND.store(0, Ordering::Release);
    if let Some(hook) = kb_hook.take() {
        // SAFETY: 配对卸载低级键盘钩子。
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
    destroy_curtain_windows(&mut curtain_hwnds);
}

/// 响应被控端物理 `Ctrl+Alt+P`：先解除输入锁并立即 `LockWorkStation` 锁屏，再销毁防窥幕并通知上层适配器。
fn handle_physical_emergency_exit(curtain_hwnds: &mut Vec<HWND>) {
    if active_mode() == PrivacyScreenMode::Off {
        return;
    }
    // SAFETY: 先解除可能开启的 `BlockInput` 并立即锁定工作站，确保桌面在撤掉黑幕前已处于锁屏保护下。
    unsafe {
        let _ = BlockInput(0);
        let _ = LockWorkStation();
    }
    ACTIVE_MODE_TAG.store(0, Ordering::Release);
    reset_hotkey_tracker();
    destroy_curtain_windows(curtain_hwnds);
    if let Some(cb) = current_emergency_callback() {
        cb();
    }
}

/// 低级键盘钩子回调：仅当防窥开启且捕获到非注入（物理键盘）`Ctrl+Alt+P` 时异步投递紧急锁屏退出消息。
unsafe extern "system" fn low_level_kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && ACTIVE_MODE_TAG.load(Ordering::Acquire) != 0 && lparam.0 != 0 {
        let msg = wparam.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if is_down || is_up {
            // SAFETY: `WH_KEYBOARD_LL` 保证 `lparam` 指向有效的 `KBDLLHOOKSTRUCT`。
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let tracker_lock =
                HOOK_TRACKER.get_or_init(|| Mutex::new(PhysicalEmergencyHotkeyTracker::new()));
            if let Ok(mut tracker) = tracker_lock.try_lock()
                && tracker.on_key_event(kb.vkCode, is_down, kb.flags.0)
            {
                let raw_hwnd = HOOK_CMD_HWND.load(Ordering::Acquire);
                if raw_hwnd != 0 {
                    // SAFETY: 异步唤醒本线程命令窗口，绝不在钩子内执行耗时调用。
                    let _ = unsafe {
                        PostMessageW(
                            Some(HWND(raw_hwnd as *mut c_void)),
                            WM_APP_CURTAIN_EMERGENCY,
                            WPARAM(0),
                            LPARAM(0),
                        )
                    };
                }
                return LRESULT(1);
            }
        }
    }
    // SAFETY: 透传按键给钩子链下一节点。
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn reset_hotkey_tracker() {
    if let Some(lock) = HOOK_TRACKER.get()
        && let Ok(mut tracker) = lock.lock()
    {
        tracker.reset();
    }
}

fn apply_mode_on_gui_thread(
    hinstance: HINSTANCE,
    curtain_hwnds: &mut Vec<HWND>,
    target: PrivacyScreenMode,
) -> Result<(), InfraError> {
    reset_hotkey_tracker();
    if target == PrivacyScreenMode::Off {
        ACTIVE_MODE_TAG.store(0, Ordering::Release);
        destroy_curtain_windows(curtain_hwnds);
        return Ok(());
    }

    ACTIVE_MODE_TAG.store(encode_mode_tag(target), Ordering::Release);
    if curtain_hwnds.is_empty() {
        match spawn_curtain_windows_for_all_monitors(hinstance) {
            Ok(created) => *curtain_hwnds = created,
            Err(err) => {
                ACTIVE_MODE_TAG.store(0, Ordering::Release);
                return Err(err);
            }
        }
    } else {
        for &hwnd in curtain_hwnds.iter() {
            // SAFETY: 原地刷新既有 `WDA_EXCLUDEFROMCAPTURE` 幕布样式（在纯黑与提示文案间零闪烁切换）。
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, true);
                let _ = UpdateWindow(hwnd);
            }
        }
    }
    Ok(())
}
