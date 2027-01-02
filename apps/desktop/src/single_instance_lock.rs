//! 桌面端单实例平台原语子模块（`single_instance` 内部模块）：
//! - Windows 使用 `Local\` 命名内核互斥体（`CreateMutexW` + `ERROR_ALREADY_EXISTS`）实现进程崩溃自动回收的排他锁，
//!   并在次实例唤醒主实例前通过 `AllowSetForegroundWindow` 交接前台激活权限；
//! - macOS / Linux 使用用户私密权限（`0o600`）锁文件配合 `flock(LOCK_EX | LOCK_NB)`，退出或强杀后由内核自动解锁。
//!
//! @author kongweiguang

use std::{fs, io, path::Path};

#[cfg(unix)]
const LOCK_FILE_NAME: &str = "nndesk-desktop.instance.lock";

/// 平台内核级排他锁 RAII 句柄（进程异常崩溃时由操作系统内核自动回收，不遗留僵尸锁）。
#[derive(Debug)]
pub(super) struct OsInstanceLock {
    #[cfg(windows)]
    mutex_handle: isize,
    #[cfg(unix)]
    _lock_file: fs::File,
}

#[cfg(windows)]
impl Drop for OsInstanceLock {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        if self.mutex_handle != 0 {
            // SAFETY: `mutex_handle` 由 `CreateMutexW` 成功创建且归本守卫独占，在 Drop 时精确关闭一次。
            unsafe {
                let _ = CloseHandle(self.mutex_handle as HANDLE);
            }
            self.mutex_handle = 0;
        }
    }
}

#[cfg(unix)]
impl Drop for OsInstanceLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd as _;
        // SAFETY: `_lock_file` 持有有效文件描述符，释放 flock 失败亦会在随后 close fd 时由内核自动解除。
        unsafe {
            let _ = libc::flock(self._lock_file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// 尝试以非阻塞方式获取平台内核级单实例排他锁：已由其他实例持有时返回 `Ok(None)`。
pub(super) fn try_acquire_os_lock(
    data_root: &Path,
    scope_key: &str,
) -> io::Result<Option<OsInstanceLock>> {
    #[cfg(windows)]
    {
        let _ = data_root;
        use windows_sys::Win32::{
            Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError},
            System::Threading::CreateMutexW,
        };

        let mutex_name = format!(r"Local\nnDesk_SingleInstance_{scope_key}");
        let wide: Vec<u16> = mutex_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide` 为 NUL 结尾只读 UTF-16 字符串；紧随 `CreateMutexW` 立即读取 `GetLastError`。
        let (handle, last_err) = unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
            let err = GetLastError();
            (handle, err)
        };
        if handle.is_null() {
            return Err(io::Error::from_raw_os_error(last_err as i32));
        }
        if last_err == ERROR_ALREADY_EXISTS {
            // SAFETY: 互斥体已由主实例创建，当前次实例必须立即关闭冗余句柄以免延长锁存活期。
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(OsInstanceLock {
            mutex_handle: handle as isize,
        }))
    }

    #[cfg(unix)]
    {
        let _ = scope_key;
        use std::os::unix::io::AsRawFd as _;

        let lock_path = data_root.join(LOCK_FILE_NAME);
        let file = open_private_write_file(&lock_path)?;
        // SAFETY: `file` 为刚打开的有效文件描述符，非阻塞排他锁不会阻塞主线程。
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(OsInstanceLock { _lock_file: file }));
        }
        let err = io::Error::last_os_error();
        // Unix 上 `EWOULDBLOCK` 与 `EAGAIN` 常同值；直接使用标准库归一化的 `WouldBlock` 避免平台常量重复匹配告警。
        if err.kind() == io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        Err(err)
    }
}

/// Windows 平台将当前新启动进程的前台激活权显式授予已有主实例 PID；非 Windows 为空操作。
pub(super) fn grant_foreground_activation_permission(primary_pid: u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
        // SAFETY: `AllowSetForegroundWindow` 仅向指定 PID 授予一次性前台切换许可，无内存安全风险。
        let _ = unsafe { AllowSetForegroundWindow(primary_pid) };
    }
    #[cfg(not(windows))]
    {
        let _ = primary_pid;
    }
}

/// 以当前用户私密权限创建或截断文件（Unix 显式 `0o600` 防止同机其他用户读取唤醒令牌）。
pub(super) fn open_private_write_file(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
    }
}
