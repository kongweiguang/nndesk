//! Windows 隐私防窥幕布与非阻塞显示器电源控制模块。
//!
//! 根因治本设计：
//! - 彻底废弃 `SendMessageTimeoutW(HWND_BROADCAST, WM_SYSCOMMAND, SC_MONITORPOWER, 2, ...)`：
//!   `HWND_BROADCAST` 会被任意卡死顶层窗口拖慢数十秒，且在 Modern Standby (S0ix) 机型上会直接触发整机浅休眠，
//!   导致 QUIC `connection lost`、DXGI 停帧且任意远端 `SendInput` 立刻唤醒屏幕；
//! - 默认 `PrivacyScreenMode::BlackoutCurtain` 由独立 Win32 GUI 线程为每块活跃物理监视器创建全屏置顶透明穿透黑幕窗口，
//!   强制应用 `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` 并严格校验返回值：
//!   被控端物理屏幕瞬时呈现深黑防窥提示幕布（不受远端键鼠注入影响），同时 DXGI 采屏自动排除该窗口，远控画面零卡顿；
//! - 若旧版系统（Win10 2004 之前）不支持 `WDA_EXCLUDEFROMCAPTURE`，立即销毁全部幕布窗口并如实返回错误，绝不遮挡采屏；
//! - `PrivacyScreenMode::MonitorPowerOff` 仅向本模块私有顶层隐藏消息窗口异步 `PostMessageW(WM_SYSCOMMAND, SC_MONITORPOWER, 2)`，
//!   永不使用 `HWND_BROADCAST`。
//!
//! @author kongweiguang

use nndesk_domain::PrivacyScreenMode;

use crate::error::InfraError;

/// 隐私防窥黑幕居中显示的提示文案，让物理屏幕前的旁观者明确知晓屏幕已受远程安全保护。
pub const PRIVACY_CURTAIN_NOTICE_TEXT: &str = "隐私防窥模式已开启 · 屏幕已被远程安全保护";

/// 应用指定的 Windows 隐私防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff`）。
///
/// 设计约束与取舍：
/// - `BlackoutCurtain` 仅在收到 GUI 线程完成 `WDA_EXCLUDEFROMCAPTURE` 校验的明确回执后返回 `Ok(())`；
/// - `Off` 会立即销毁所有黑幕窗口，并在先前曾触发 `MonitorPowerOff` 时温和投递单窗唤醒消息，避免物理屏永久黑屏；
/// - 非 Windows 平台诚实返回 `InfraError::Unsupported`。
pub fn set_windows_privacy_mode(mode: PrivacyScreenMode) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        win_curtain_impl::set_mode(mode)
    }
    #[cfg(not(windows))]
    {
        let _ = mode;
        Err(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "当前非 Windows 平台，不支持 Windows 防捕获隐私黑幕".to_owned(),
        })
    }
}

/// 主动关闭并回收隐私防窥后台 GUI 线程（用于进程退出或会话彻底清理，具备有界等待超时）。
pub fn shutdown_windows_privacy_curtain() {
    #[cfg(windows)]
    {
        win_curtain_impl::shutdown();
    }
}

#[cfg(windows)]
mod win_curtain_impl {
    use std::{
        ffi::c_void,
        mem::size_of,
        sync::{Mutex, OnceLock, mpsc},
        thread::{self, JoinHandle},
        time::Duration,
    };

    use nndesk_domain::PrivacyScreenMode;
    use windows::{
        Win32::{
            Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
            Graphics::Gdi::{
                BeginPaint, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
                DEFAULT_PITCH, DEFAULT_QUALITY, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject,
                DrawTextW, EndPaint, EnumDisplayMonitors, FW_MEDIUM, FillRect, GetMonitorInfoW,
                HDC, HMONITOR, InvalidateRect, MONITORINFO, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
                SelectObject, SetBkMode, SetTextColor, TRANSPARENT, UpdateWindow,
            },
            System::LibraryLoader::GetModuleHandleW,
            UI::{
                HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
                WindowsAndMessaging::{
                    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                    GetClientRect, GetMessageW, GetSystemMetrics, HWND_TOPMOST, LWA_ALPHA,
                    MA_NOACTIVATE, MSG, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage,
                    RegisterClassW, SC_MONITORPOWER, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
                    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
                    SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
                    TranslateMessage, WINDOW_DISPLAY_AFFINITY, WM_APP, WM_DISPLAYCHANGE,
                    WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_SYSCOMMAND,
                    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
                    WS_EX_TRANSPARENT, WS_POPUP,
                },
            },
        },
        core::PCWSTR,
    };

    use super::PRIVACY_CURTAIN_NOTICE_TEXT;
    use crate::error::InfraError;

    /// 自定义应用消息号：唤醒隐私幕布 GUI 线程消费命令队列。
    const WM_APP_CURTAIN_CMD: u32 = WM_APP + 0x41;
    /// 自定义应用消息号：显示器分辨率或热插拔拓扑变更时通知 GUI 线程重建活跃黑幕窗口。
    const WM_APP_CURTAIN_DISPLAY_CHANGE: u32 = WM_APP + 0x42;
    /// `SetWindowDisplayAffinity` 防截屏/防捕获标志（Windows 10 2004+）。
    const WDA_EXCLUDE_FROM_CAPTURE: WINDOW_DISPLAY_AFFINITY = WINDOW_DISPLAY_AFFINITY(0x0000_0011);
    /// `WM_NCHITTEST` 命中穿透返回值，确保物理鼠标点击不截留在黑幕层。
    const HTTRANSPARENT_RESULT: isize = -1;
    /// 关闭监视器电源参数（传递给私有隐藏窗口的 `WM_SYSCOMMAND / SC_MONITORPOWER`）。
    const MONITOR_POWER_OFF: isize = 2;
    /// 唤醒监视器电源参数。
    const MONITOR_POWER_ON: isize = -1;
    /// GUI 线程命令回执与销毁等待上限，防止任何情况下阻塞调用线程。
    const COMMAND_REPLY_TIMEOUT: Duration = Duration::from_secs(2);
    const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(600);

    /// 全局懒初始化隐私防窥幕布控制器，确保跨适配器克隆共享同一组幕布窗口。
    static CONTROLLER: OnceLock<Mutex<Option<CurtainRuntime>>> = OnceLock::new();

    /// 发往专用 Win32 GUI 线程的控制命令。
    enum CurtainCommand {
        ApplyMode {
            mode: PrivacyScreenMode,
            reply: mpsc::Sender<Result<(), InfraError>>,
        },
        Shutdown,
    }

    /// 专用隐私幕布 GUI 线程运行时句柄，`Drop` 时执行有界清理。
    struct CurtainRuntime {
        cmd_hwnd_raw: isize,
        cmd_tx: mpsc::Sender<CurtainCommand>,
        done_rx: mpsc::Receiver<()>,
        join: Option<JoinHandle<()>>,
        current_mode: PrivacyScreenMode,
    }

    impl CurtainRuntime {
        /// 启动专用 Win32 GUI 线程并创建私有隐藏消息窗口，完成就绪握手后返回句柄。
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
                current_mode: PrivacyScreenMode::Off,
            })
        }

        /// 向专用 GUI 线程投递模式切换命令并等待有界执行结果。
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
            // SAFETY: `cmd_hwnd` 为本运行时 GUI 线程创建的有效隐藏消息窗口，仅投递自定义唤醒消息。
            unsafe {
                PostMessageW(Some(cmd_hwnd), WM_APP_CURTAIN_CMD, WPARAM(0), LPARAM(0)).map_err(
                    |err| InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: format!("唤醒隐私幕布 GUI 线程失败：{err}"),
                    },
                )?;
            }

            let res = reply_rx.recv_timeout(COMMAND_REPLY_TIMEOUT).map_err(|_| {
                InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "等待 Windows 隐私幕布模式切换回执超时".to_owned(),
                }
            })?;
            if res.is_ok() {
                self.current_mode = mode;
            }
            res
        }

        /// 向 GUI 线程发送退出信号并以有界超时等待线程结束，避免阻塞主循环或卸载流程。
        fn teardown(&mut self) {
            let _ = self.cmd_tx.send(CurtainCommand::Shutdown);
            let cmd_hwnd = HWND(self.cmd_hwnd_raw as *mut c_void);
            // SAFETY: 唤醒目标线程消费 Shutdown 并执行 `PostQuitMessage`。
            let _ =
                unsafe { PostMessageW(Some(cmd_hwnd), WM_APP_CURTAIN_CMD, WPARAM(0), LPARAM(0)) };
            if self.done_rx.recv_timeout(SHUTDOWN_WAIT_TIMEOUT).is_ok()
                && let Some(handle) = self.join.take()
            {
                let _ = handle.join();
            }
        }
    }

    impl Drop for CurtainRuntime {
        /// 析构时无条件回收幕布窗口与 GUI 线程，杜绝物理屏残留黑幕。
        fn drop(&mut self) {
            self.teardown();
        }
    }

    /// 切换全局 Windows 隐私防窥模式；切回 `Off` 且此前未运行线程时零开销直接返回成功。
    pub(super) fn set_mode(mode: PrivacyScreenMode) -> Result<(), InfraError> {
        let slot = CONTROLLER.get_or_init(|| Mutex::new(None));
        let mut guard = slot.lock().map_err(|_| InfraError::SystemControl {
            action: "privacy_screen",
            reason: "Windows 隐私幕布控制器锁已中毒".to_owned(),
        })?;

        if mode == PrivacyScreenMode::Off {
            if let Some(runtime) = guard.as_mut() {
                let res = runtime.apply_mode(PrivacyScreenMode::Off);
                // 关闭后同步回收后台 GUI 线程，避免闲置常驻窗口句柄。
                let _ = guard.take();
                return res;
            }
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
        if res.is_err() && runtime.current_mode == PrivacyScreenMode::Off {
            let _ = guard.take();
        }
        res
    }

    /// 强制停止并释放全局隐私防窥幕布运行时。
    pub(super) fn shutdown() {
        if let Some(slot) = CONTROLLER.get()
            && let Ok(mut guard) = slot.lock()
        {
            let _ = guard.take();
        }
    }

    /// 专用 Win32 GUI 线程主循环：启用每监视器 DPI 感知 V2、注册窗口类、创建隐藏命令窗并响应命令与显示拓扑变更直至退出。
    ///
    /// 设计原因与约束：
    /// - 必须在首次调用 `EnumDisplayMonitors` 与 `CreateWindowExW` 前设置 `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`，
    ///   确保高分屏与混合 DPI 多屏下黑幕覆盖真实物理像素边界而非缩放后的局部区域；
    /// - 消费 `WM_APP_CURTAIN_DISPLAY_CHANGE` 时合并队列中积压的同类通知，防止多屏热插拔触发高频重复重建。
    fn run_curtain_gui_loop(
        cmd_rx: mpsc::Receiver<CurtainCommand>,
        ready_tx: mpsc::Sender<Result<isize, InfraError>>,
    ) {
        // SAFETY: 在当前 GUI 线程创建任何窗口前设置线程级 Per-Monitor V2 DPI 感知上下文；
        // 旧版不支持该上下文的 Windows 版本会自动返回空句柄，不影响后续退化运行。
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }

        let init = init_window_classes_and_cmd_hwnd();
        let (hinstance, cmd_hwnd) = match init {
            Ok(pair) => {
                let _ = ready_tx.send(Ok(pair.1.0 as isize));
                pair
            }
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };

        let mut curtain_hwnds: Vec<HWND> = Vec::new();
        let mut active_mode = PrivacyScreenMode::Off;
        let mut msg = MSG::default();

        loop {
            // SAFETY: 标准 Win32 线程消息循环，`GetMessageW` 阻塞直到有窗口或自定义命令消息到达。
            let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if status.0 <= 0 {
                break;
            }
            if msg.message == WM_APP_CURTAIN_CMD {
                let mut should_quit = false;
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        CurtainCommand::ApplyMode { mode, reply } => {
                            let res = apply_mode_on_gui_thread(
                                hinstance,
                                cmd_hwnd,
                                &mut curtain_hwnds,
                                &mut active_mode,
                                mode,
                            );
                            let _ = reply.send(res);
                        }
                        CurtainCommand::Shutdown => {
                            let _ = apply_mode_on_gui_thread(
                                hinstance,
                                cmd_hwnd,
                                &mut curtain_hwnds,
                                &mut active_mode,
                                PrivacyScreenMode::Off,
                            );
                            should_quit = true;
                            break;
                        }
                    }
                }
                if should_quit {
                    // SAFETY: 在当前 GUI 线程退出消息循环前安全销毁隐藏命令窗。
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
                // SAFETY: 合并并移除隐藏命令窗队列中积压的重复显示变更重建消息。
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
                if active_mode == PrivacyScreenMode::BlackoutCurtain && !curtain_hwnds.is_empty() {
                    rebuild_curtain_windows_for_display_change(hinstance, &mut curtain_hwnds);
                }
                continue;
            }

            // SAFETY: 分派常规绘制与系统消息给窗口过程。
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }

        destroy_curtain_windows(&mut curtain_hwnds);
    }

    /// 在 GUI 线程中注册黑幕窗与命令窗类，并创建私有隐藏顶层命令窗口（用于接收命令与单窗 `SC_MONITORPOWER`）。
    fn init_window_classes_and_cmd_hwnd() -> Result<(HINSTANCE, HWND), InfraError> {
        // SAFETY: `GetModuleHandleW(None)` 返回当前可执行文件模块句柄。
        let module =
            unsafe { GetModuleHandleW(None) }.map_err(|err| InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("获取当前模块句柄失败：{err}"),
            })?;
        let hinstance = HINSTANCE::from(module);

        let curtain_class = to_wide_null("NNDeskPrivacyCurtainWnd");
        let cmd_class = to_wide_null("NNDeskPrivacyCmdWnd");

        let curtain_wc = WNDCLASSW {
            lpfnWndProc: Some(curtain_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(curtain_class.as_ptr()),
            ..Default::default()
        };
        let cmd_wc = WNDCLASSW {
            lpfnWndProc: Some(cmd_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(cmd_class.as_ptr()),
            ..Default::default()
        };

        // SAFETY: 重复注册同名类时 Win32 返回 0（ERROR_CLASS_ALREADY_EXISTS），窗口类已可用，直接继续创建窗口验证。
        unsafe {
            let _ = RegisterClassW(&curtain_wc);
            let _ = RegisterClassW(&cmd_wc);
        }

        let title = to_wide_null("NNDesk Privacy Command");
        // SAFETY: 创建不可见顶层 `WS_POPUP` 隐藏窗用于接收线程命令与 `WM_SYSCOMMAND / SC_MONITORPOWER`。
        let cmd_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR(cmd_class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .map_err(|err| InfraError::SystemControl {
            action: "privacy_screen",
            reason: format!("创建隐私防窥隐藏命令窗口失败：{err}"),
        })?;

        Ok((hinstance, cmd_hwnd))
    }

    /// 在 GUI 线程内同步执行目标防窥模式切换。
    ///
    /// 设计原因与约束：
    /// - 从 `MonitorPowerOff` 切回 `Off`（含 `Shutdown` 路径）时，必须同步调用 `DefWindowProcW` 执行
    ///   `SC_MONITORPOWER / MONITOR_POWER_ON` 唤醒；若改用 `PostMessageW`，紧随其后的 `DestroyWindow(cmd_hwnd)`
    ///   会直接丢弃尚未派发的队列消息，导致物理显示器永久黑屏。
    fn apply_mode_on_gui_thread(
        hinstance: HINSTANCE,
        cmd_hwnd: HWND,
        curtain_hwnds: &mut Vec<HWND>,
        active_mode: &mut PrivacyScreenMode,
        target: PrivacyScreenMode,
    ) -> Result<(), InfraError> {
        match target {
            PrivacyScreenMode::Off => {
                destroy_curtain_windows(curtain_hwnds);
                let was_monitor_off = *active_mode == PrivacyScreenMode::MonitorPowerOff;
                if was_monitor_off {
                    // 同步交由默认窗口过程唤醒监视器，确保在紧随其后的 `DestroyWindow(cmd_hwnd)` 之前生效，
                    // 且绝不使用 `HWND_BROADCAST`。
                    // SAFETY: `cmd_hwnd` 由本线程创建并持有，当前尚未销毁。
                    let _ = unsafe {
                        DefWindowProcW(
                            cmd_hwnd,
                            WM_SYSCOMMAND,
                            WPARAM(SC_MONITORPOWER as usize),
                            LPARAM(MONITOR_POWER_ON),
                        )
                    };
                }
                *active_mode = PrivacyScreenMode::Off;
                Ok(())
            }
            PrivacyScreenMode::BlackoutCurtain => {
                let was_monitor_off = *active_mode == PrivacyScreenMode::MonitorPowerOff;
                destroy_curtain_windows(curtain_hwnds);
                let created = spawn_curtain_windows_for_all_monitors(hinstance)?;
                *curtain_hwnds = created;
                if was_monitor_off {
                    // 黑幕窗口已就绪后再同步唤醒物理屏，防止从 `MonitorPowerOff` 切到 `BlackoutCurtain` 后丢失唤醒。
                    // SAFETY: `cmd_hwnd` 由本线程创建并持有，当前尚未销毁。
                    let _ = unsafe {
                        DefWindowProcW(
                            cmd_hwnd,
                            WM_SYSCOMMAND,
                            WPARAM(SC_MONITORPOWER as usize),
                            LPARAM(MONITOR_POWER_ON),
                        )
                    };
                }
                *active_mode = PrivacyScreenMode::BlackoutCurtain;
                Ok(())
            }
            PrivacyScreenMode::MonitorPowerOff => {
                destroy_curtain_windows(curtain_hwnds);
                // 仅向私有隐藏顶层窗异步投递 `SC_MONITORPOWER=2`，绝不使用 `HWND_BROADCAST`。
                // SAFETY: `cmd_hwnd` 为本线程创建的有效顶层隐藏窗口。
                unsafe {
                    PostMessageW(
                        Some(cmd_hwnd),
                        WM_SYSCOMMAND,
                        WPARAM(SC_MONITORPOWER as usize),
                        LPARAM(MONITOR_POWER_OFF),
                    )
                }
                .map_err(|err| InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: format!("向隐藏控制窗口投递关闭监视器电源消息失败：{err}"),
                })?;
                *active_mode = PrivacyScreenMode::MonitorPowerOff;
                Ok(())
            }
        }
    }

    /// 枚举全部活跃物理监视器矩形并为每块屏幕创建 `WDA_EXCLUDEFROMCAPTURE` 全屏置顶黑幕窗口。
    ///
    /// 设计约束：窗口先以隐藏态（仅 `WS_POPUP`，不含 `WS_VISIBLE`）创建并完成分层透明度与
    /// `WDA_EXCLUDEFROMCAPTURE` 校验，全部成功后再通过 `ShowWindow(SW_SHOWNOACTIVATE)` + `UpdateWindow` 显示，
    /// 杜绝创建到设置防捕获属性间隙出现亚帧级黑幕闪入远控采屏画面；任一步骤失败均立即销毁全部已创建窗口。
    fn spawn_curtain_windows_for_all_monitors(
        hinstance: HINSTANCE,
    ) -> Result<Vec<HWND>, InfraError> {
        let rects = enumerate_active_monitor_rects();
        let class_name = to_wide_null("NNDeskPrivacyCurtainWnd");
        let title = to_wide_null("NNDesk Privacy Curtain");
        let mut created = Vec::with_capacity(rects.len());

        let ex_style =
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;
        let style = WS_POPUP;

        for rect in rects {
            let width = rect.right.saturating_sub(rect.left).max(1);
            let height = rect.bottom.saturating_sub(rect.top).max(1);
            // SAFETY: 窗口类已注册，坐标尺寸来源于系统活跃监视器矩形；此时不含 `WS_VISIBLE` 保持隐藏。
            let hwnd = match unsafe {
                CreateWindowExW(
                    ex_style,
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    style,
                    rect.left,
                    rect.top,
                    width,
                    height,
                    None,
                    None,
                    Some(hinstance),
                    None,
                )
            } {
                Ok(hwnd) => hwnd,
                Err(err) => {
                    destroy_curtain_windows(&mut created);
                    return Err(InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: format!("创建全屏隐私黑幕窗口失败：{err}"),
                    });
                }
            };
            created.push(hwnd);

            // SAFETY: 窗口尚不可见，先设置分层不透明度，再启用 `WDA_EXCLUDEFROMCAPTURE` 并严格校验返回值。
            if let Err(err) =
                unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) }
            {
                destroy_curtain_windows(&mut created);
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: format!("设置隐私黑幕窗口分层不透明度失败：{err}"),
                });
            }

            // 严格核验 `WDA_EXCLUDEFROMCAPTURE`：失败（如 Win10 2004 之前系统）必须立刻回滚销毁窗口，绝不能让黑幕遮挡 DXGI 采屏。
            if let Err(err) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDE_FROM_CAPTURE) } {
                destroy_curtain_windows(&mut created);
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: format!(
                        "启用防捕获隐私幕布（WDA_EXCLUDEFROMCAPTURE）失败，已自动撤回黑幕避免遮挡远控画面（需 Windows 10 2004 及以上）：{err}"
                    ),
                });
            }

            // SAFETY: 仅在 `WDA_EXCLUDEFROMCAPTURE` 确认生效后调整置顶位置、以不抢焦点方式显示并立即同步重绘。
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    rect.left,
                    rect.top,
                    width,
                    height,
                    SWP_NOACTIVATE,
                )
            };
            let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            let _ = unsafe { InvalidateRect(Some(hwnd), None, true) };
            let _ = unsafe { UpdateWindow(hwnd) };
        }

        Ok(created)
    }

    /// 通过 `EnumDisplayMonitors` 收集当前所有活跃监视器的桌面坐标矩形；为空时回退至虚拟桌面边界。
    fn enumerate_active_monitor_rects() -> Vec<RECT> {
        let mut rects: Vec<RECT> = Vec::new();
        let ptr = (&mut rects as *mut Vec<RECT>) as isize;
        // SAFETY: `ptr` 指向本栈帧 `rects`，仅在同步回调 `monitor_enum_proc` 期间有效。
        let _ = unsafe { EnumDisplayMonitors(None, None, Some(monitor_enum_proc), LPARAM(ptr)) };
        if rects.is_empty() {
            // SAFETY: 系统虚拟屏幕度量只读查询。
            unsafe {
                let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
                let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
                rects.push(RECT {
                    left,
                    top,
                    right: left.saturating_add(width),
                    bottom: top.saturating_add(height),
                });
            }
        }
        rects
    }

    /// `EnumDisplayMonitors` 回调：查询每个监视器的 `MONITORINFO::rcMonitor` 并追加到结果列表。
    unsafe extern "system" fn monitor_enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _clip_rect: *mut RECT,
        lparam: LPARAM,
    ) -> windows::core::BOOL {
        let rects_ptr = lparam.0 as *mut Vec<RECT>;
        if rects_ptr.is_null() {
            return windows::core::BOOL(0);
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `hmonitor` 由系统回调传入，`info.cbSize` 已设置准确。
        if unsafe { GetMonitorInfoW(hmonitor, &mut info).as_bool() } {
            // SAFETY: `rects_ptr` 来自同步调用方栈变量。
            unsafe {
                (*rects_ptr).push(info.rcMonitor);
            }
        }
        windows::core::BOOL(1)
    }

    /// 在监视器分辨率调整或热插拔后重建当前全部活跃隐私黑幕窗口，确保 100% 覆盖最新活跃监视器。
    ///
    /// 设计取舍：先为最新监视器拓扑创建并完成 `WDA_EXCLUDEFROMCAPTURE` 校验的新黑幕窗口，成功后再销毁旧窗口，
    /// 避免切换瞬间露出物理桌面，同时在瞬态显示拓扑切换失败时保留旧幕布作为保底防护。
    fn rebuild_curtain_windows_for_display_change(
        hinstance: HINSTANCE,
        curtain_hwnds: &mut Vec<HWND>,
    ) {
        if curtain_hwnds.is_empty() {
            return;
        }
        match spawn_curtain_windows_for_all_monitors(hinstance) {
            Ok(new_hwnds) => {
                destroy_curtain_windows(curtain_hwnds);
                *curtain_hwnds = new_hwnds;
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "显示拓扑变更后重建隐私防窥幕布失败，暂保留现有黑幕窗口"
                );
            }
        }
    }

    /// 销毁当前全部已创建的隐私黑幕窗口并清空句柄表。
    fn destroy_curtain_windows(curtain_hwnds: &mut Vec<HWND>) {
        for hwnd in curtain_hwnds.drain(..) {
            // SAFETY: 仅销毁当前 GUI 线程创建的黑幕窗口。
            let _ = unsafe { DestroyWindow(hwnd) };
        }
    }

    /// 隐藏命令窗过程：保持默认系统行为（含 `WM_SYSCOMMAND` 处理），并在收到 `WM_DISPLAYCHANGE` 时
    /// 异步向主循环投递 `WM_APP_CURTAIN_DISPLAY_CHANGE`，避免在系统广播回调中同步重建窗口。
    unsafe extern "system" fn cmd_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_DISPLAYCHANGE {
            // SAFETY: `hwnd` 为当前 GUI 线程持有的隐藏命令窗，仅异步投递自定义重建信号。
            let _ = unsafe {
                PostMessageW(
                    Some(hwnd),
                    WM_APP_CURTAIN_DISPLAY_CHANGE,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
        // SAFETY: 标准 Win32 默认消息分派。
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// 全屏防窥黑幕窗口过程：绘制深黑背景与柔灰居中提示文案，并屏蔽点击激活与背景擦除闪烁。
    unsafe extern "system" fn curtain_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_NCHITTEST => LRESULT(HTTRANSPARENT_RESULT),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_PAINT => {
                paint_curtain_surface(hwnd);
                LRESULT(0)
            }
            _ => {
                // SAFETY: 其余系统消息交给默认窗口过程处理。
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    /// 使用 GDI 绘制深黑幕布（`RGB(10, 12, 16)`）与柔灰居中隐私保护提示文字（`RGB(120, 130, 145)`）。
    ///
    /// 设计约束：仅用纯色画刷填充 `ps.rcPaint` 脏矩形，但居中文字排版必须以完整 `GetClientRect` 为参考框，
    /// 配合 `BeginPaint` 的裁剪区避免局部重绘时居中提示文字发生错位、残影或截断。
    fn paint_curtain_surface(hwnd: HWND) {
        let mut ps = PAINTSTRUCT::default();
        // SAFETY: `BeginPaint` 与 `EndPaint` 在本函数内严格配对调用。
        let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
        if hdc.is_invalid() {
            return;
        }

        let bg_color = rgb(10, 12, 16);
        let text_color = rgb(120, 130, 145);
        // SAFETY: 使用 GDI 纯色画刷填充客户区，并在函数返回前释放画刷与字体资源。
        unsafe {
            let brush = CreateSolidBrush(bg_color);
            if !brush.is_invalid() {
                let _ = FillRect(hdc, &ps.rcPaint, brush);
                let _ = DeleteObject(brush.into());
            }

            let face = to_wide_null("Microsoft YaHei UI");
            let font = CreateFontW(
                -22,
                0,
                0,
                0,
                FW_MEDIUM.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                DEFAULT_QUALITY,
                DEFAULT_PITCH.0 as u32,
                PCWSTR(face.as_ptr()),
            );
            let old_font = if !font.is_invalid() {
                Some(SelectObject(hdc, font.into()))
            } else {
                None
            };

            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, text_color);

            let mut text_wide: Vec<u16> = PRIVACY_CURTAIN_NOTICE_TEXT.encode_utf16().collect();
            let mut client_rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut client_rect);
            let _ = DrawTextW(
                hdc,
                &mut text_wide,
                &mut client_rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            if let Some(prev) = old_font {
                let _ = SelectObject(hdc, prev);
            }
            if !font.is_invalid() {
                let _ = DeleteObject(font.into());
            }
            let _ = EndPaint(hwnd, &ps);
        }
    }

    /// 将 RGB 通道精确编码为 Win32 `COLORREF(0x00BBGGRR)`，防止高低字节顺序混淆。
    const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
    }

    /// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符切片。
    fn to_wide_null(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }
}
