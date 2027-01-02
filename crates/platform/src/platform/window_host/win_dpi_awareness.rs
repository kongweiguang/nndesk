//! Windows 进程级 Per-Monitor V2 DPI 感知动态探测与向下兼容回退入口，供 `nndesk-desktop` 与 `nndesk-host` 共用。
//!
//! 根因治本说明：
//! - 若在 `main.rs` 静态 `#[link(name = "user32")]` 导入 `SetProcessDpiAwarenessContext`，
//!   该符号仅存在于 Windows 10 1703 (Build 15063)+，在 Windows Server 2016 / Windows 10 1607 LTSB 上
//!   会在 PE 加载阶段直接触发 `STATUS_ENTRYPOINT_NOT_FOUND (0xC0000139)` 启动即崩；
//! - 本模块通过 `GetModuleHandleW` / `LoadLibraryW` + `GetProcAddress` 动态按序降级调用：
//!   `user32!SetProcessDpiAwarenessContext(-4)` → `shcore!SetProcessDpiAwareness(2)` → `user32!SetProcessDPIAware()`，
//!   在全版本 Windows 上零启动崩溃且幂等解除 96 DPI 坐标虚拟化。
//!
//! @author kongweiguang

/// 幂等启用当前进程最高级别多显示器 DPI 感知（PerMonitorV2 → PerMonitor → System DPI Aware）。
#[cfg(windows)]
pub fn enable_per_monitor_dpi_awareness() {
    use core::ffi::c_void;

    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    const PROCESS_PER_MONITOR_DPI_AWARE: u32 = 2;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    }

    let user32_name: [u16; 11] = [
        b'u' as u16,
        b's' as u16,
        b'e' as u16,
        b'r' as u16,
        b'3' as u16,
        b'2' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];
    let shcore_name: [u16; 11] = [
        b's' as u16,
        b'h' as u16,
        b'c' as u16,
        b'o' as u16,
        b'r' as u16,
        b'e' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];

    // SAFETY: 全部动态查找的 Win32 API 签名与官方 ABI 完全一致，且进程入口单线程执行无数据竞态。
    unsafe {
        let mut user32 = GetModuleHandleW(user32_name.as_ptr());
        let mut loaded_user32 = false;
        if user32.is_null() {
            user32 = LoadLibraryW(user32_name.as_ptr());
            loaded_user32 = !user32.is_null();
        }
        if !user32.is_null() {
            let set_ctx = GetProcAddress(user32, c"SetProcessDpiAwarenessContext".as_ptr().cast());
            if !set_ctx.is_null() {
                let func: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(set_ctx);
                if func(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0 {
                    if loaded_user32 {
                        let _ = FreeLibrary(user32);
                    }
                    return;
                }
            }
        }

        let shcore = LoadLibraryW(shcore_name.as_ptr());
        if !shcore.is_null() {
            let set_aware = GetProcAddress(shcore, c"SetProcessDpiAwareness".as_ptr().cast());
            if !set_aware.is_null() {
                let func: unsafe extern "system" fn(u32) -> i32 = std::mem::transmute(set_aware);
                let hr = func(PROCESS_PER_MONITOR_DPI_AWARE);
                let _ = FreeLibrary(shcore);
                if hr == 0 {
                    if loaded_user32 {
                        let _ = FreeLibrary(user32);
                    }
                    return;
                }
            } else {
                let _ = FreeLibrary(shcore);
            }
        }

        if !user32.is_null() {
            let set_legacy = GetProcAddress(user32, c"SetProcessDPIAware".as_ptr().cast());
            if !set_legacy.is_null() {
                let func: unsafe extern "system" fn() -> i32 = std::mem::transmute(set_legacy);
                let _ = func();
            }
            if loaded_user32 {
                let _ = FreeLibrary(user32);
            }
        }
    }
}

/// 非 Windows 平台空实现。
#[cfg(not(windows))]
pub fn enable_per_monitor_dpi_awareness() {}
