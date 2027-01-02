//! 跨平台硬实时音频线程调度优先级提升模块（RAII 守卫，退出时自动配对释放）。
//!
//! 设计原因与平台取舍：
//! - **Windows**：通过动态加载 `avrt.dll` 调用 MMCSS `AvSetMmThreadCharacteristicsW("Pro Audio", ...)`，
//!   在 CPU 100% 满载下保护 10ms 音频采集/解码线程免受普通调度饥饿；动态加载避免强制新增 Cargo `Win32_System_Threading`
//!   之外的 `Win32_System_Multimedia` 特性依赖；`avrt.dll` 不可用时平滑回退 `THREAD_PRIORITY_TIME_CRITICAL`。
//! - **macOS**：通过 Mach `thread_policy_set(THREAD_TIME_CONSTRAINT_POLICY)` 申请 10ms 周期实时时间约束。
//! - **Linux**：尽力申请 `SCHED_FIFO` 实时优先级（失败时回退 `nice(-10)`，无特权容器静默降级）。
//!
//! @author kongweiguang

#[cfg(any(
    all(windows, feature = "desktop"),
    target_os = "macos",
    target_os = "linux"
))]
use tracing::debug;

/// 实时音频线程优先级提升结果诊断标签。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRtPriorityLevel {
    /// Windows MMCSS `"Pro Audio"` 实时任务类别已生效。
    WindowsMmcssProAudio,
    /// Windows `THREAD_PRIORITY_TIME_CRITICAL` 兜底生效。
    WindowsTimeCritical,
    /// macOS Mach `THREAD_TIME_CONSTRAINT_POLICY` 生效。
    MacTimeConstraint,
    /// Linux `SCHED_FIFO` 实时调度生效。
    LinuxSchedFifo,
    /// Linux 负 nice 优先级生效。
    LinuxElevatedNice,
    /// 当前环境权限不足或平台不支持，保留默认调度策略。
    Unchanged,
}

/// 硬实时音频线程调度守卫；析构时严格配对归还 OS 实时任务句柄。
pub struct AudioRtGuard {
    level: AudioRtPriorityLevel,
    #[cfg(windows)]
    mmcss_handle: *mut core::ffi::c_void,
    #[cfg(windows)]
    revert_fn: Option<unsafe extern "system" fn(*mut core::ffi::c_void) -> i32>,
}

// SAFETY: `AudioRtGuard` 仅在同一音频工作线程内创建并析构（`Drop` 归还本线程 MMCSS 句柄），
// 不在线程间共享访问；显式声明 `!Send` 语义以防误跨线程归还（通过不手动 impl Send 保持默认安全）。

impl AudioRtGuard {
    /// 返回本次优先级提升实际生效的调度级别。
    pub const fn level(&self) -> AudioRtPriorityLevel {
        self.level
    }

    /// 构造无额外释放资源的基础守卫。
    const fn plain(level: AudioRtPriorityLevel) -> Self {
        Self {
            level,
            #[cfg(windows)]
            mmcss_handle: core::ptr::null_mut(),
            #[cfg(windows)]
            revert_fn: None,
        }
    }
}

impl Drop for AudioRtGuard {
    /// 线程退出时配对释放 Windows MMCSS 任务句柄，避免句柄泄漏与调度槽位耗尽。
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.mmcss_handle.is_null()
            && let Some(revert) = self.revert_fn
        {
            // SAFETY: `mmcss_handle` 由同一线程的 `AvSetMmThreadCharacteristicsW` 返回且仅在此释放一次。
            unsafe {
                let _ = revert(self.mmcss_handle);
            }
            self.mmcss_handle = core::ptr::null_mut();
        }
    }
}

/// 将当前 OS 线程提升至硬实时音频调度优先级，并返回退出时自动释放的 RAII 守卫。
///
/// 失败绝不 panic 或中止音频流，而是安全降级并返回 `AudioRtPriorityLevel::Unchanged` 供诊断记录。
pub fn elevate_audio_rt_thread() -> AudioRtGuard {
    #[cfg(all(windows, feature = "desktop"))]
    {
        elevate_windows_mmcss_pro_audio()
    }
    #[cfg(all(windows, not(feature = "desktop")))]
    {
        AudioRtGuard::plain(AudioRtPriorityLevel::Unchanged)
    }
    #[cfg(target_os = "macos")]
    {
        elevate_macos_time_constraint()
    }
    #[cfg(target_os = "linux")]
    {
        elevate_linux_rt()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        AudioRtGuard::plain(AudioRtPriorityLevel::Unchanged)
    }
}

/// Windows 平台优先申请 MMCSS `"Pro Audio"`（进程级 `OnceLock` 缓存 `avrt.dll` 防止引用计数泄漏），
/// 不可用时回退 `THREAD_PRIORITY_TIME_CRITICAL`。
#[cfg(all(windows, feature = "desktop"))]
fn elevate_windows_mmcss_pro_audio() -> AudioRtGuard {
    use core::ffi::{c_char, c_void};
    use std::sync::OnceLock;
    use windows::{
        Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
        },
        core::w,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
    }

    type AvSetFn = unsafe extern "system" fn(*const u16, *mut u32) -> *mut c_void;
    type AvRevertFn = unsafe extern "system" fn(*mut c_void) -> i32;

    #[derive(Clone, Copy)]
    struct AvrtApi {
        set_fn: AvSetFn,
        revert_fn: AvRevertFn,
    }

    // 进程级单次解析缓存 `avrt.dll`，彻底消除每次启流/热切换重复 `LoadLibraryA` 泄漏模块引用计数。
    static AVRT_API: OnceLock<Option<AvrtApi>> = OnceLock::new();
    let api = *AVRT_API.get_or_init(|| unsafe {
        let avrt = LoadLibraryA(c"avrt.dll".as_ptr());
        if avrt.is_null() {
            return None;
        }
        let set_sym = GetProcAddress(avrt, c"AvSetMmThreadCharacteristicsW".as_ptr());
        let rev_sym = GetProcAddress(avrt, c"AvRevertMmThreadCharacteristics".as_ptr());
        if set_sym.is_null() || rev_sym.is_null() {
            return None;
        }
        Some(AvrtApi {
            set_fn: core::mem::transmute::<*const c_void, AvSetFn>(set_sym),
            revert_fn: core::mem::transmute::<*const c_void, AvRevertFn>(rev_sym),
        })
    });

    // SAFETY: `api` 中的函数指针由常驻 `avrt.dll` 解析，在进程生命周期内始终有效。
    unsafe {
        if let Some(avrt) = api {
            let mut task_index = 0u32;
            let handle = (avrt.set_fn)(w!("Pro Audio").as_ptr(), &mut task_index);
            if !handle.is_null() {
                debug!(task_index, "已提升音频线程为 Windows MMCSS Pro Audio");
                return AudioRtGuard {
                    level: AudioRtPriorityLevel::WindowsMmcssProAudio,
                    mmcss_handle: handle,
                    revert_fn: Some(avrt.revert_fn),
                };
            }
        }
        if SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL).is_ok() {
            debug!("MMCSS 不可用，已回退音频线程优先级为 THREAD_PRIORITY_TIME_CRITICAL");
            return AudioRtGuard::plain(AudioRtPriorityLevel::WindowsTimeCritical);
        }
    }
    AudioRtGuard::plain(AudioRtPriorityLevel::Unchanged)
}

/// macOS 平台申请 10ms 周期 Mach `THREAD_TIME_CONSTRAINT_POLICY` 硬实时配额。
#[cfg(target_os = "macos")]
fn elevate_macos_time_constraint() -> AudioRtGuard {
    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }
    #[repr(C)]
    struct ThreadTimeConstraintPolicy {
        period: u32,
        computation: u32,
        constraint: u32,
        preemptible: i32,
    }
    const THREAD_TIME_CONSTRAINT_POLICY: i32 = 2;
    const THREAD_TIME_CONSTRAINT_POLICY_COUNT: u32 = 4;

    unsafe extern "C" {
        fn mach_thread_self() -> u32;
        fn mach_task_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
        fn thread_policy_set(
            thread: u32,
            flavor: i32,
            policy_info: *const ThreadTimeConstraintPolicy,
            count: u32,
        ) -> i32;
    }

    // SAFETY: 仅调整当前线程 Mach 调度策略，且配对调用 `mach_port_deallocate` 防止泄漏 send right。
    unsafe {
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        if mach_timebase_info(&mut info) != 0 || info.numer == 0 || info.denom == 0 {
            return AudioRtGuard::plain(AudioRtPriorityLevel::Unchanged);
        }
        let ns_to_abs = |ns: u64| -> u32 {
            (ns.saturating_mul(u64::from(info.denom)) / u64::from(info.numer))
                .min(u64::from(u32::MAX)) as u32
        };
        let policy = ThreadTimeConstraintPolicy {
            period: ns_to_abs(10_000_000),     // 10ms 帧周期
            computation: ns_to_abs(2_000_000), // 2ms 计算预算
            constraint: ns_to_abs(5_000_000),  // 5ms 最晚截止约束
            preemptible: 1,
        };
        let thread = mach_thread_self();
        let rc = thread_policy_set(
            thread,
            THREAD_TIME_CONSTRAINT_POLICY,
            &policy,
            THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        );
        let _ = mach_port_deallocate(mach_task_self(), thread);
        if rc == 0 {
            debug!("已提升音频线程为 macOS Mach THREAD_TIME_CONSTRAINT_POLICY");
            return AudioRtGuard::plain(AudioRtPriorityLevel::MacTimeConstraint);
        }
    }
    AudioRtGuard::plain(AudioRtPriorityLevel::Unchanged)
}

/// Linux 平台尽力申请 `SCHED_FIFO`（优先级 20），失败时回退 `setpriority(-10)`。
#[cfg(target_os = "linux")]
fn elevate_linux_rt() -> AudioRtGuard {
    // SAFETY: 仅操作当前调用线程 `pthread_self()`，失败无副作用。
    unsafe {
        let param = libc::sched_param { sched_priority: 20 };
        if libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) == 0 {
            debug!("已提升音频线程为 Linux SCHED_FIFO(20)");
            return AudioRtGuard::plain(AudioRtPriorityLevel::LinuxSchedFifo);
        }
        if libc::setpriority(libc::PRIO_PROCESS, 0, -10) == 0 {
            debug!("SCHED_FIFO 无权限，已回退音频线程 nice(-10)");
            return AudioRtGuard::plain(AudioRtPriorityLevel::LinuxElevatedNice);
        }
    }
    AudioRtGuard::plain(AudioRtPriorityLevel::Unchanged)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证 `elevate_audio_rt_thread` 可在任意 CI / 非特权环境下安全执行并配对释放，绝不 panic。
    #[test]
    fn elevate_audio_rt_thread_is_safe_and_reverts_cleanly() {
        let guard = elevate_audio_rt_thread();
        let _level = guard.level();
        drop(guard);
    }
}
