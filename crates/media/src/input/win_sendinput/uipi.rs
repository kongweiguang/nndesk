//! Windows UIPI（用户界面特权隔离）静默丢包探测器：
//! 解决默认桌面（`winsta0\default`）下低/中完整性级别被控端向高完整性级别（如管理员任务管理器）
//! 或 `uiAccess=true` 窗口调用 `SendInput` 时仍返回 `sent > 0` 但内核静默丢弃输入的根因盲区。
//!
//! 性能与健壮性约束：
//! - 当前进程自身完整性级别与 `uiAccess` 标志进程级 `OnceLock` 缓存一次；若本进程已运行于 `SYSTEM` 级，
//!   探测路径零 Win32 系统调用直通；
//! - 目标进程 PID 判定结果按 5 秒 TTL、最多 64 项有界缓存，确保 240Hz 鼠标移动热路径仅需微秒级查询；
//! - 所有内核句柄通过 `OwnedHandle` RAII 守卫配对关闭，绝不泄漏。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::OnceLock,
    time::{Duration, Instant},
};

use nndesk_session_core::AppError;
use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, HWND, POINT},
    System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
        WindowFromPoint,
    },
};

use crate::input::win_sendinput_worker::UIPI_PERMISSION_DENIED_MSG;

/// Windows 安全完整性级别 RID 常量（对齐 `winnt.h`）。
pub const SECURITY_MANDATORY_UNTRUSTED_RID: u32 = 0x0000;
pub const SECURITY_MANDATORY_LOW_RID: u32 = 0x1000;
pub const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
pub const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
pub const SECURITY_MANDATORY_SYSTEM_RID: u32 = 0x4000;

const TOKEN_QUERY_ACCESS: u32 = 0x0008;
const TOKEN_INTEGRITY_LEVEL_CLASS: u32 = 25;
const TOKEN_UI_ACCESS_CLASS: u32 = 26;
const PID_PRIVILEGE_CACHE_TTL: Duration = Duration::from_secs(5);
const UNAVAILABLE_PRIVILEGE_CACHE_TTL: Duration = Duration::from_millis(500);
const MAX_PID_PRIVILEGE_CACHE_ENTRIES: usize = 64;

/// 单个 Windows 进程令牌的 UIPI 判定属性（完整性级别 RID 与 `uiAccess` 标志）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WinProcessPrivilege {
    pub integrity_rid: u32,
    pub ui_access: bool,
}

/// 目标窗口所属进程令牌的探测结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetPrivilegeProbe {
    /// 成功读取目标进程完整性级别与 `uiAccess`。
    Resolved(WinProcessPrivilege),
    /// 以最小只读权限打开目标进程或令牌时被系统拒绝（`ERROR_ACCESS_DENIED`），说明目标权限更高或受 PPL 保护。
    AccessDenied,
    /// 目标窗口为空、已退出或查询暂不可用，不误报 UIPI 拦截。
    Unavailable,
}

/// 纯函数判定当前进程向目标窗口注入输入是否会被 Windows UIPI 静默拦截：
/// - 本进程运行在 `SYSTEM` 及以上完整性级别，或携带受签名 `uiAccess=true` 时不受默认桌面 UIPI 拦截；
/// - 目标完整性级别严格高于本进程时必然被拦截；
/// - 目标与本进程同完整性级别但目标携带 `uiAccess=true` 且本进程无 `uiAccess` 时也会被拦截；
/// - 本进程低于 `SYSTEM`（且无 `uiAccess`）且最小权限探测目标进程返回 `AccessDenied` 时按被拦截处理。
pub const fn is_uipi_target_blocked(
    self_priv: WinProcessPrivilege,
    target: TargetPrivilegeProbe,
) -> bool {
    if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
        return false;
    }
    match target {
        TargetPrivilegeProbe::Unavailable => false,
        TargetPrivilegeProbe::AccessDenied => true,
        TargetPrivilegeProbe::Resolved(t) => {
            t.integrity_rid > self_priv.integrity_rid
                || (t.integrity_rid == self_priv.integrity_rid
                    && t.ui_access
                    && !self_priv.ui_access)
        }
    }
}

/// 纯函数判定双路（光标命中窗口 + 当前前台焦点窗口）是否触发 Windows UIPI 拦截：
/// - 本进程已具备 `SYSTEM` 及以上完整性级别或携带 `uiAccess=true` 时，双路均不拦截（返回 `false`）；
/// - 否则只要光标命中窗口（`point_target`）或当前前台焦点窗口（`foreground_target`）任一被 UIPI 拦截，
///   即返回 `true`，彻底根治前台仍为高权限窗口（如任务管理器）而鼠标滑出窗口 1px 到桌面时警告条闪烁的问题。
pub const fn is_dual_uipi_blocked(
    self_priv: WinProcessPrivilege,
    point_target: TargetPrivilegeProbe,
    foreground_target: TargetPrivilegeProbe,
) -> bool {
    is_uipi_target_blocked(self_priv, point_target)
        || is_uipi_target_blocked(self_priv, foreground_target)
}

/// 纯函数封装双路（光标命中窗口 + 前台焦点窗口）UIPI 校验结果：任一路受阻即返回 `AppError::PermissionDenied`。
pub fn check_dual_uipi_targets(
    self_priv: WinProcessPrivilege,
    point_target: TargetPrivilegeProbe,
    foreground_target: TargetPrivilegeProbe,
) -> Result<(), AppError> {
    if is_dual_uipi_blocked(self_priv, point_target, foreground_target) {
        Err(AppError::PermissionDenied(
            UIPI_PERMISSION_DENIED_MSG.to_owned(),
        ))
    } else {
        Ok(())
    }
}

/// 带进程级自身特权缓存与有界 PID 缓存的 Windows UIPI 目标窗口与前台焦点双路探测器。
#[derive(Default)]
pub struct UipiTargetProbe {
    pid_cache: HashMap<u32, (bool, Instant)>,
}

impl UipiTargetProbe {
    /// 创建空白 UIPI 探测器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 检测指定虚拟桌面像素坐标下的命中窗口以及当前前台焦点窗口是否触发 UIPI 拦截：
    /// 命中点窗口校验 `Ok(())` 后继续校验 `self.check_foreground()`，双路任一被拦截均返回 `PermissionDenied`；
    /// 当本进程已是 `SYSTEM` 或 `uiAccess=true` 时保持零 Win32 系统调用直通 `Ok(())`。
    pub(crate) fn check_point(&mut self, screen_x: i32, screen_y: i32) -> Result<(), AppError> {
        let Some((self_pid, self_priv)) = current_process_privilege() else {
            return Ok(());
        };
        if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
            return Ok(());
        }
        // SAFETY: `WindowFromPoint` 与 `GetAncestor` 均为只读 user32 查询。
        let hwnd = unsafe {
            let raw = WindowFromPoint(POINT {
                x: screen_x,
                y: screen_y,
            });
            if raw.0.is_null() {
                HWND::default()
            } else {
                let root = GetAncestor(raw, GA_ROOT);
                if root.0.is_null() { raw } else { root }
            }
        };
        if !hwnd.0.is_null() {
            self.check_hwnd(hwnd, self_pid, self_priv)?;
        }
        self.check_foreground()
    }

    /// 检测当前系统物理光标坐标下的命中窗口与前台焦点窗口是否触发 UIPI 拦截（用于滚轮及无显式坐标按键事件）。
    pub(crate) fn check_cursor_point(&mut self) -> Result<(), AppError> {
        let Some((_, self_priv)) = current_process_privilege() else {
            return Ok(());
        };
        if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
            return Ok(());
        }
        let mut pt = POINT::default();
        // SAFETY: `GetCursorPos` 写入栈上有效 `POINT`。
        let ok = unsafe { GetCursorPos(&mut pt) }.is_ok();
        if !ok {
            return self.check_foreground();
        }
        self.check_point(pt.x, pt.y)
    }

    /// 检测当前前台焦点窗口是否触发 UIPI 拦截（用于键盘、Unicode 文本、相对鼠标输入及 `check_point` 第二路校验）。
    pub(crate) fn check_foreground(&mut self) -> Result<(), AppError> {
        let Some((self_pid, self_priv)) = current_process_privilege() else {
            return Ok(());
        };
        if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
            return Ok(());
        }
        // SAFETY: `GetForegroundWindow` 为只读 user32 查询。
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.0.is_null() {
            return Ok(());
        }
        self.check_hwnd(hwnd, self_pid, self_priv)
    }

    /// 使用可注入的 PID 权限探针对「命中点窗口 PID + 前台焦点窗口 PID」执行双路缓存校验：
    /// 供生产路径与外置回归测试共同验证双路防闪烁逻辑、PID TTL 缓存命中以及 `SYSTEM`/`uiAccess` 零探针直通。
    pub fn check_dual_pids_with<F>(
        &mut self,
        self_pid: u32,
        self_priv: WinProcessPrivilege,
        point_pid: Option<u32>,
        foreground_pid: Option<u32>,
        mut probe_fn: F,
    ) -> Result<(), AppError>
    where
        F: FnMut(u32) -> TargetPrivilegeProbe,
    {
        if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
            return Ok(());
        }
        if let Some(pid) = point_pid {
            self.check_pid_with(pid, self_pid, self_priv, &mut probe_fn)?;
        }
        if let Some(fg_pid) = foreground_pid {
            self.check_pid_with(fg_pid, self_pid, self_priv, &mut probe_fn)?;
        }
        Ok(())
    }

    fn check_hwnd(
        &mut self,
        hwnd: HWND,
        self_pid: u32,
        self_priv: WinProcessPrivilege,
    ) -> Result<(), AppError> {
        let mut target_pid = 0u32;
        // SAFETY: `hwnd` 已校验非空，`target_pid` 指向有效栈变量。
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        }
        self.check_pid_with(target_pid, self_pid, self_priv, probe_process_privilege)
    }

    fn check_pid_with<F>(
        &mut self,
        target_pid: u32,
        self_pid: u32,
        self_priv: WinProcessPrivilege,
        mut probe_fn: F,
    ) -> Result<(), AppError>
    where
        F: FnMut(u32) -> TargetPrivilegeProbe,
    {
        if target_pid == 0 || target_pid == self_pid {
            return Ok(());
        }

        let now = Instant::now();
        if let Some(&(blocked, expires_at)) = self.pid_cache.get(&target_pid)
            && now < expires_at
        {
            return if blocked {
                Err(AppError::PermissionDenied(
                    UIPI_PERMISSION_DENIED_MSG.to_owned(),
                ))
            } else {
                Ok(())
            };
        }

        let probe = probe_fn(target_pid);
        let blocked = is_uipi_target_blocked(self_priv, probe);
        let ttl = if matches!(probe, TargetPrivilegeProbe::Unavailable) {
            UNAVAILABLE_PRIVILEGE_CACHE_TTL
        } else {
            PID_PRIVILEGE_CACHE_TTL
        };
        if self.pid_cache.len() >= MAX_PID_PRIVILEGE_CACHE_ENTRIES {
            self.pid_cache.retain(|_, (_, exp)| now < *exp);
            if self.pid_cache.len() >= MAX_PID_PRIVILEGE_CACHE_ENTRIES {
                self.pid_cache.clear();
            }
        }
        self.pid_cache.insert(target_pid, (blocked, now + ttl));
        if blocked {
            Err(AppError::PermissionDenied(
                UIPI_PERMISSION_DENIED_MSG.to_owned(),
            ))
        } else {
            Ok(())
        }
    }
}

/// 缓存并读取当前宿主进程的 `(pid, WinProcessPrivilege)`；进程生命周期内自身完整性级别不变。
pub fn current_process_privilege() -> Option<(u32, WinProcessPrivilege)> {
    static SELF_PRIV: OnceLock<Option<(u32, WinProcessPrivilege)>> = OnceLock::new();
    *SELF_PRIV.get_or_init(|| {
        // SAFETY: 读取当前进程伪句柄与 PID 并只读查询自身令牌。
        let pid = unsafe { GetCurrentProcessId() };
        let proc_handle = unsafe { GetCurrentProcess() };
        match query_token_privilege(proc_handle) {
            TargetPrivilegeProbe::Resolved(priv_info) => Some((pid, priv_info)),
            _ => None,
        }
    })
}

/// 内核句柄 RAII 守卫：离开作用域自动 `CloseHandle`，保证零句柄泄漏。
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 仅关闭由 `OpenProcess` / `OpenProcessToken` 获得的独占有效句柄。
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

#[repr(C)]
struct TokenMandatoryLabel {
    sid: *mut c_void,
    attributes: u32,
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(
        process_handle: *mut c_void,
        desired_access: u32,
        token_handle: *mut *mut c_void,
    ) -> i32;
    fn GetTokenInformation(
        token_handle: *mut c_void,
        token_information_class: u32,
        token_information: *mut c_void,
        token_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
    fn GetSidSubAuthorityCount(p_sid: *mut c_void) -> *mut u8;
    fn GetSidSubAuthority(p_sid: *mut c_void, n_sub_authority: u32) -> *mut u32;
}

/// 以最小只读权限探测指定 `pid` 的完整性级别与 `uiAccess` 标志。
fn probe_process_privilege(pid: u32) -> TargetPrivilegeProbe {
    // SAFETY: 仅请求 `PROCESS_QUERY_LIMITED_INFORMATION` 只读句柄，并用 `OwnedHandle` 自动释放。
    let proc_handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => OwnedHandle(h),
        Err(err) => {
            return if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                TargetPrivilegeProbe::AccessDenied
            } else {
                TargetPrivilegeProbe::Unavailable
            };
        }
    };
    query_token_privilege(proc_handle.0)
}

/// 从已打开的进程句柄查询 `TokenIntegrityLevel` 与 `TokenUIAccess`。
fn query_token_privilege(process_handle: HANDLE) -> TargetPrivilegeProbe {
    let mut raw_token: *mut c_void = ptr::null_mut();
    // SAFETY: `process_handle` 有效，`raw_token` 在成功后由 `OwnedHandle` 接管释放。
    let opened = unsafe { OpenProcessToken(process_handle.0, TOKEN_QUERY_ACCESS, &mut raw_token) };
    if opened == 0 {
        // SAFETY: 仅在 `OpenProcessToken` 显式返回失败时读取 `GetLastError`。
        let last_err = unsafe { GetLastError() };
        return if last_err == ERROR_ACCESS_DENIED {
            TargetPrivilegeProbe::AccessDenied
        } else {
            TargetPrivilegeProbe::Unavailable
        };
    }
    if raw_token.is_null() {
        return TargetPrivilegeProbe::Unavailable;
    }
    let token = OwnedHandle(HANDLE(raw_token));

    // 栈上 256 字节 `[u64; 32]` 零堆分配快路径，满足 `TOKEN_MANDATORY_LABEL` 8 字节对齐要求；
    // 仅在罕见超长 SID 场景按需退回 `Vec<u64>` 扩容重试。
    let mut stack_buf = [0u64; 32];
    let mut heap_buf: Vec<u64> = Vec::new();
    let mut ret_len = 0u32;
    // SAFETY: `stack_buf` 字节长度与实际容量严格一致。
    let mut ok = unsafe {
        GetTokenInformation(
            token.0.0,
            TOKEN_INTEGRITY_LEVEL_CLASS,
            stack_buf.as_mut_ptr().cast::<c_void>(),
            (stack_buf.len() * size_of::<u64>()) as u32,
            &mut ret_len,
        )
    };
    let label_ptr = if ok != 0 {
        stack_buf.as_ptr()
    } else if ret_len as usize > stack_buf.len() * size_of::<u64>() {
        heap_buf.resize((ret_len as usize).div_ceil(size_of::<u64>()), 0);
        ok = unsafe {
            GetTokenInformation(
                token.0.0,
                TOKEN_INTEGRITY_LEVEL_CLASS,
                heap_buf.as_mut_ptr().cast::<c_void>(),
                (heap_buf.len() * size_of::<u64>()) as u32,
                &mut ret_len,
            )
        };
        heap_buf.as_ptr()
    } else {
        stack_buf.as_ptr()
    };
    if ok == 0 {
        return TargetPrivilegeProbe::Unavailable;
    }

    // SAFETY: `GetTokenInformation(TokenIntegrityLevel)` 成功后首部为有效 `TokenMandatoryLabel`。
    let integrity_rid = unsafe {
        let label = &*label_ptr.cast::<TokenMandatoryLabel>();
        if label.sid.is_null() {
            return TargetPrivilegeProbe::Unavailable;
        }
        let count_ptr = GetSidSubAuthorityCount(label.sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return TargetPrivilegeProbe::Unavailable;
        }
        let rid_ptr = GetSidSubAuthority(label.sid, u32::from(*count_ptr - 1));
        if rid_ptr.is_null() {
            return TargetPrivilegeProbe::Unavailable;
        }
        *rid_ptr
    };

    let mut ui_access_raw = 0u32;
    let mut ui_ret_len = 0u32;
    // SAFETY: `TokenUIAccess` 返回单个 `DWORD (u32)`。
    let ui_ok = unsafe {
        GetTokenInformation(
            token.0.0,
            TOKEN_UI_ACCESS_CLASS,
            (&mut ui_access_raw as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
            &mut ui_ret_len,
        )
    };
    let ui_access = ui_ok != 0 && ui_access_raw != 0;

    TargetPrivilegeProbe::Resolved(WinProcessPrivilege {
        integrity_rid,
        ui_access,
    })
}
