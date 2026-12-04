//! Windows 防窥保护幕窗口类注册、`WDA_EXCLUDEFROMCAPTURE` 多显示器全屏幕布创建与 GDI 绘制。
//!
//! 设计说明：
//! - 先以隐藏态创建覆盖每块物理/虚拟显示器的无焦点置顶弹出窗口，严格校验 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`
//!   成功后再显示，确保远端 DXGI Desktop Duplication 全程抓到真实桌面而本地物理屏被黑幕严密遮挡；
//! - `MonitorPowerOff` 绘制 `RGB(0,0,0)` 纯黑幕布（替代易被 `SendInput` 唤醒的真断电），`BlackoutCurtain` 绘制防窥与 `Ctrl+Alt+P` 提示。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::mem::size_of;

use nndesk_domain::PrivacyScreenMode;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
            DEFAULT_PITCH, DEFAULT_QUALITY, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject,
            DrawTextW, EndPaint, EnumDisplayMonitors, FW_MEDIUM, FillRect, GetMonitorInfoW, HDC,
            HMONITOR, InvalidateRect, MONITORINFO, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject,
            SetBkMode, SetTextColor, TRANSPARENT, UpdateWindow,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetSystemMetrics,
            HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, PostMessageW, RegisterClassW,
            SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
            SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SetLayeredWindowAttributes,
            SetWindowDisplayAffinity, SetWindowPos, ShowWindow, WINDOW_DISPLAY_AFFINITY, WM_APP,
            WM_DISPLAYCHANGE, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WNDCLASSW,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP,
        },
    },
    core::PCWSTR,
};

use crate::{
    error::InfraError,
    platform::{
        win_privacy_curtain::{PRIVACY_CURTAIN_NOTICE_TEXT, PRIVACY_EMERGENCY_EXIT_HINT_TEXT},
        win_privacy_curtain_gui::active_mode,
    },
};

pub(crate) const WM_APP_CURTAIN_DISPLAY_CHANGE: u32 = WM_APP + 0x42;
const WDA_EXCLUDE_FROM_CAPTURE: WINDOW_DISPLAY_AFFINITY = WINDOW_DISPLAY_AFFINITY(0x0000_0011);
const HTTRANSPARENT_RESULT: isize = -1;

/// 注册防窥幕布与隐藏控制窗口类并创建当前 GUI 线程专用的隐藏命令窗口。
pub(crate) fn init_window_classes_and_cmd_hwnd() -> Result<(HINSTANCE, HWND), InfraError> {
    // SAFETY: 获取当前进程模块句柄。
    let module = unsafe { GetModuleHandleW(None) }.map_err(|err| InfraError::SystemControl {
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
    // SAFETY: 注册私有窗口类（重复注册忽略已存在错误）。
    unsafe {
        let _ = RegisterClassW(&curtain_wc);
        let _ = RegisterClassW(&cmd_wc);
    }

    let title = to_wide_null("NNDesk Privacy Command");
    // SAFETY: 创建隐藏控制窗口接收跨线程命令与 `WM_DISPLAYCHANGE`。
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

/// 为当前所有活跃监视器逐一创建带 `WDA_EXCLUDEFROMCAPTURE` 亲和性的全屏置顶防窥幕窗口。
pub(crate) fn spawn_curtain_windows_for_all_monitors(
    hinstance: HINSTANCE,
) -> Result<Vec<HWND>, InfraError> {
    let rects = enumerate_active_monitor_rects();
    let class_name = to_wide_null("NNDeskPrivacyCurtainWnd");
    let title = to_wide_null("NNDesk Privacy Curtain");
    let mut created = Vec::with_capacity(rects.len());
    let ex_style =
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;

    for rect in rects {
        let width = rect.right.saturating_sub(rect.left).max(1);
        let height = rect.bottom.saturating_sub(rect.top).max(1);
        // SAFETY: 先以隐藏态创建窗口，完成 `WDA_EXCLUDEFROMCAPTURE` 校验后再显示，实现零闪烁。
        let hwnd = match unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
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
            Ok(h) => h,
            Err(err) => {
                destroy_curtain_windows(&mut created);
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: format!("创建全屏防窥窗口失败：{err}"),
                });
            }
        };
        created.push(hwnd);

        // SAFETY: 设置不透明分层属性并严格校验 `WDA_EXCLUDEFROMCAPTURE`。
        if let Err(err) = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) } {
            destroy_curtain_windows(&mut created);
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("设置防窥窗口不透明度失败：{err}"),
            });
        }
        if let Err(err) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDE_FROM_CAPTURE) } {
            destroy_curtain_windows(&mut created);
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("启用 WDA_EXCLUDEFROMCAPTURE 失败（需 Win10 2004+）：{err}"),
            });
        }
        // SAFETY: 置顶无焦点呈现并立即同步绘制。
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                width,
                height,
                SWP_NOACTIVATE,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = InvalidateRect(Some(hwnd), None, true);
            let _ = UpdateWindow(hwnd);
        }
    }
    Ok(created)
}

/// 销毁当前线程已创建的全部防窥幕窗口句柄。
pub(crate) fn destroy_curtain_windows(curtain_hwnds: &mut Vec<HWND>) {
    for hwnd in curtain_hwnds.drain(..) {
        // SAFETY: 仅销毁当前线程创建的幕布窗口。
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}

fn enumerate_active_monitor_rects() -> Vec<RECT> {
    let mut rects: Vec<RECT> = Vec::new();
    let ptr = (&mut rects as *mut Vec<RECT>) as isize;
    // SAFETY: 同步枚举当前所有监视器矩形。
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(monitor_enum_proc), LPARAM(ptr)) };
    if rects.is_empty() {
        // SAFETY: 回退查询虚拟屏幕总矩形。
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

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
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
    // SAFETY: 读取监视器物理边界并推入调用栈切片。
    if unsafe { GetMonitorInfoW(hmonitor, &mut info).as_bool() } {
        unsafe { (*rects_ptr).push(info.rcMonitor) };
    }
    windows::core::BOOL(1)
}

unsafe extern "system" fn cmd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DISPLAYCHANGE {
        // SAFETY: 异步通知主循环重建幕布覆盖最新屏幕拓扑。
        let _ = unsafe {
            PostMessageW(
                Some(hwnd),
                WM_APP_CURTAIN_DISPLAY_CHANGE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
    // SAFETY: 默认消息处理。
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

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
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 按当前模式绘制保护幕：`MonitorPowerOff` 绘制全黑 `RGB(0,0,0)`，`BlackoutCurtain` 绘制深灰黑与双行防窥+紧急退出提示。
fn paint_curtain_surface(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: `BeginPaint` 与 `EndPaint` 严格配对。
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.is_invalid() {
        return;
    }
    let pure_black = active_mode() == PrivacyScreenMode::MonitorPowerOff;
    let bg_color = if pure_black {
        rgb(0, 0, 0)
    } else {
        rgb(10, 12, 16)
    };
    // SAFETY: GDI 绘制与句柄释放严格成对。
    unsafe {
        let brush = CreateSolidBrush(bg_color);
        if !brush.is_invalid() {
            let _ = FillRect(hdc, &ps.rcPaint, brush);
            let _ = DeleteObject(brush.into());
        }
        if !pure_black {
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
            let old_font = (!font.is_invalid()).then(|| SelectObject(hdc, font.into()));
            let _ = SetBkMode(hdc, TRANSPARENT);
            let mut client = RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            let mid_y = (client.top + client.bottom) / 2;

            let _ = SetTextColor(hdc, rgb(140, 150, 168));
            let mut title_w: Vec<u16> = PRIVACY_CURTAIN_NOTICE_TEXT.encode_utf16().collect();
            let mut top_rect = RECT {
                bottom: mid_y,
                ..client
            };
            let _ = DrawTextW(
                hdc,
                &mut title_w,
                &mut top_rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            let _ = SetTextColor(hdc, rgb(88, 98, 114));
            let mut hint_w: Vec<u16> = PRIVACY_EMERGENCY_EXIT_HINT_TEXT.encode_utf16().collect();
            let mut bot_rect = RECT {
                top: mid_y + 8,
                bottom: (mid_y + 52).min(client.bottom),
                ..client
            };
            let _ = DrawTextW(
                hdc,
                &mut hint_w,
                &mut bot_rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            if let Some(prev) = old_font {
                let _ = SelectObject(hdc, prev);
            }
            if !font.is_invalid() {
                let _ = DeleteObject(font.into());
            }
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
