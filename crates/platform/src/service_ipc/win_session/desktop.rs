//! Windows 活动输入桌面分类探测与长期存活线程 `HDESK` 跟随同步子模块。
//!
//! 关键约束：
//! - 线程局部守卫延迟释放旧 `HDESK`，确保 `SetThreadDesktop` 切换成功后才关闭旧句柄，
//!   防止仍附着时 `CloseDesktop` 返回 `ERROR_BUSY (170)` 导致句柄泄漏。
//!
//! @author kongweiguang

use super::DesktopKind;

/// 探测当前活动输入桌面类型（如 `"Default"`、`"Winlogon"` UAC/锁屏安全桌面）。
#[cfg(windows)]
pub fn detect_input_desktop() -> DesktopKind {
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const UOI_NAME: i32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
        fn GetUserObjectInformationW(
            h_obj: isize,
            n_index: i32,
            pv_info: *mut core::ffi::c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
        fn CloseDesktop(h_desktop: isize) -> i32;
    }

    // SAFETY: 仅请求只读 `DESKTOP_READOBJECTS` 打开当前输入桌面句柄，退出前立即关闭。
    let hdesk = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if hdesk == 0 {
        return DesktopKind::Unknown("inaccessible-from-current-session".to_owned());
    }

    let mut name_buf = [0u16; 128];
    let mut needed = 0u32;
    let byte_len = u32::try_from(std::mem::size_of_val(&name_buf)).unwrap_or(256);
    // SAFETY: `name_buf` 栈上有效，`byte_len` 为其字节容量。
    let ok = unsafe {
        GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            name_buf.as_mut_ptr().cast(),
            byte_len,
            &mut needed,
        )
    };
    // SAFETY: `hdesk` 非空且仅关闭一次。
    unsafe {
        let _ = CloseDesktop(hdesk);
    }

    if ok == 0 {
        return DesktopKind::Unknown("query-failed".to_owned());
    }
    let end = name_buf
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(name_buf.len());
    let name = String::from_utf16_lossy(&name_buf[..end]);
    DesktopKind::from_desktop_name(&name)
}

/// 非 Windows 平台默认视作常规交互式桌面。
#[cfg(not(windows))]
pub fn detect_input_desktop() -> DesktopKind {
    DesktopKind::InteractiveDefault
}

// Windows 桌面句柄相关的原始 Win32 定义，供线程桌面守卫与附着同步共用。
#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
    fn SetThreadDesktop(h_desktop: isize) -> i32;
    fn CloseDesktop(h_desktop: isize) -> i32;
    fn GetThreadDesktop(thread_id: u32) -> isize;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
}

/// 当前 OS 线程持有的唯一 `HDESK` 所有权记录。
///
/// Windows 规定：`CloseDesktop` 仅在该桌面不再被任何线程附着时才能成功；若线程仍附着于
/// `owned`，`CloseDesktop` 会返回 `ERROR_BUSY (170)` 并导致句柄泄漏。因此这里保留原始桌面
/// 句柄 `original`（由系统拥有，绝不关闭）与当前自打开句柄 `owned`，仅在 `SetThreadDesktop`
/// 切换到新桌面成功后关闭旧句柄，并在线程退出 `Drop` 时先切回 `original` 再关闭 `owned`。
#[cfg(windows)]
struct ThreadInputDesktopGuard {
    original: isize,
    owned: isize,
}

#[cfg(windows)]
impl Drop for ThreadInputDesktopGuard {
    /// 线程退出时先脱离 `owned` 再关闭，避免 `CloseDesktop` 因线程仍附着而 `ERROR_BUSY` 泄漏。
    fn drop(&mut self) {
        // SAFETY: `original` 为 `GetThreadDesktop` 返回的系统拥有句柄（仅用于切换，绝不关闭）；
        // `owned` 为本线程独占打开且已不再附着后释放一次。
        unsafe {
            if self.original != 0 {
                let _ = SetThreadDesktop(self.original);
            }
            if self.owned != 0 {
                let _ = CloseDesktop(self.owned);
            }
        }
    }
}

#[cfg(windows)]
thread_local! {
    static THREAD_INPUT_DESKTOP: std::cell::RefCell<Option<ThreadInputDesktopGuard>> =
        const { std::cell::RefCell::new(None) };
}

/// 读取指定 `HDESK` 句柄对应的桌面名称（`UOI_NAME`），失败返回 `None`。
#[cfg(windows)]
fn query_desktop_name(hdesk: isize) -> Option<String> {
    const UOI_NAME: i32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetUserObjectInformationW(
            h_obj: isize,
            n_index: i32,
            pv_info: *mut core::ffi::c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
    }

    if hdesk == 0 {
        return None;
    }
    let mut name_buf = [0u16; 128];
    let mut needed = 0u32;
    let byte_len = u32::try_from(std::mem::size_of_val(&name_buf)).unwrap_or(256);
    // SAFETY: `name_buf` 栈上有效，`byte_len` 为其字节容量。
    let ok = unsafe {
        GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            name_buf.as_mut_ptr().cast(),
            byte_len,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = name_buf
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(name_buf.len());
    Some(String::from_utf16_lossy(&name_buf[..end]))
}

/// 将当前调用 OS 线程动态附着至最新活动输入桌面（`OpenInputDesktop` + `SetThreadDesktop`），
/// 供剪贴板工作线程、隐私幕布线程等长期存活线程在 `Winlogon` ↔ `Default` 切换后实时跟随当前桌面。
///
/// 优化与句柄约束（Finding 4.3）：
/// - 若当前 `GetThreadDesktop` 名称已与输入桌面名称一致，直接复用并立即关闭临时查询句柄，
///   避免高频调用反复执行 `SetThreadDesktop` 与 `HDESK` 替换 churn；
/// - 通过线程局部守卫延迟关闭此前打开的 `HDESK`：新桌面附着成功后才关闭旧句柄，
///   线程退出时先切回原始桌面再关闭最后持有的句柄。
#[cfg(windows)]
pub fn sync_current_thread_to_active_input_desktop() -> bool {
    const GENERIC_ALL_ACCESS: u32 = 0x1000_0000;

    // SAFETY: 打开当前活动输入桌面句柄；所有权随后转移至线程局部守卫或早退分支立即关闭。
    let hdesk = unsafe { OpenInputDesktop(0, 0, GENERIC_ALL_ACCESS) };
    if hdesk == 0 {
        return false;
    }

    // 快速路径：当前线程桌面名称已匹配活动输入桌面时跳过 SetThreadDesktop。
    // SAFETY: `GetThreadDesktop` 返回系统拥有句柄，只读查询名称，不关闭。
    let current_hdesk = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    if let (Some(cur_name), Some(input_name)) =
        (query_desktop_name(current_hdesk), query_desktop_name(hdesk))
        && cur_name.eq_ignore_ascii_case(&input_name)
    {
        // SAFETY: `hdesk` 从未附着，立即关闭避免句柄泄漏。
        unsafe {
            let _ = CloseDesktop(hdesk);
        }
        return true;
    }

    THREAD_INPUT_DESKTOP.with(|slot| {
        let mut guard = slot.borrow_mut();
        let original = match guard.as_ref() {
            Some(existing) => existing.original,
            None => current_hdesk,
        };
        // SAFETY: 新线程桌面无窗口/钩子，附着失败时由下方立即关闭 `hdesk`。
        let attached = unsafe { SetThreadDesktop(hdesk) } != 0;
        if !attached {
            // SAFETY: `hdesk` 未被附着，立即关闭不泄漏，且不触碰已有 `owned`。
            unsafe {
                let _ = CloseDesktop(hdesk);
            }
            return false;
        }

        let previous_owned = match guard.as_mut() {
            Some(existing) => {
                let old = existing.owned;
                existing.owned = hdesk;
                old
            }
            None => {
                *guard = Some(ThreadInputDesktopGuard {
                    original,
                    owned: hdesk,
                });
                0
            }
        };
        if previous_owned != 0 {
            // SAFETY: 线程已切换到 `hdesk`，`previous_owned` 已脱离，`CloseDesktop` 可干净关闭。
            unsafe {
                let _ = CloseDesktop(previous_owned);
            }
        }
        true
    })
}

/// 主动将当前线程切回初始桌面并释放缓存的自打开 `HDESK` 句柄。
#[cfg(windows)]
pub fn detach_current_thread_input_desktop() {
    THREAD_INPUT_DESKTOP.with(|slot| {
        let _ = slot.borrow_mut().take();
    });
}

/// 非 Windows 平台空操作返回 `false`。
#[cfg(not(windows))]
pub fn sync_current_thread_to_active_input_desktop() -> bool {
    false
}

/// 非 Windows 平台空操作。
#[cfg(not(windows))]
pub fn detach_current_thread_input_desktop() {}
