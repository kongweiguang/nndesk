//! Parsec VDD 与 Amyuni `usbmmidd_v2` 平台相关 `DeviceIoControl` 底层调用实现。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::{ffi::c_void, ptr};

#[cfg(windows)]
use windows::{
    Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE,
    },
    core::GUID,
};

#[cfg(windows)]
use crate::platform::win_idd_driver::{AMYUNI_USBMMIDD_GUID_U128, PARSEC_VDD_ADAPTER_GUID_U128};
use crate::platform::win_idd_driver::{VirtualDisplayDiagKind, VirtualDisplayDiagnostic};

#[cfg(windows)]
const GENERIC_RW: u32 = 0x8000_0000 | 0x4000_0000;
#[cfg(windows)]
const SHARE_RW: u32 = 0x0000_0001 | 0x0000_0002;
#[cfg(windows)]
const OPEN_EXISTING: u32 = 3;
#[cfg(windows)]
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
/// Parsec VDD 异步 IOCTL 有界等待超时（5s），防止驱动挂起导致内核调用永久卡死。
#[cfg(windows)]
const PARSEC_IOCTL_WAIT_TIMEOUT_MS: u32 = 5_000;
/// 取消挂起 IO 后的有界收尾等待（1s），确保驱动不再写入栈上 `RawOverlapped`。
#[cfg(windows)]
const PARSEC_IOCTL_CANCEL_WAIT_MS: u32 = 1_000;
#[cfg(windows)]
const WAIT_OBJECT_0: u32 = 0;
#[cfg(windows)]
const WAIT_TIMEOUT: u32 = 0x0000_0102;

#[cfg(windows)]
#[repr(C)]
struct RawOverlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: isize,
}

#[cfg(windows)]
#[link(name = "cfgmgr32")]
unsafe extern "system" {
    fn CM_Get_Device_Interface_List_SizeW(
        len: *mut u32,
        interface_class_guid: *const GUID,
        device_id: *const u16,
        flags: u32,
    ) -> u32;
    fn CM_Get_Device_Interface_ListW(
        interface_class_guid: *const GUID,
        device_id: *const u16,
        buffer: *mut u16,
        buffer_len: u32,
        flags: u32,
    ) -> u32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        file_name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attrs: *const c_void,
        creation_disposition: u32,
        flags_and_attrs: u32,
        template_file: isize,
    ) -> isize;
    fn CreateEventW(
        event_attrs: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> isize;
    fn DeviceIoControl(
        device: isize,
        io_control_code: u32,
        in_buffer: *const c_void,
        in_buffer_size: u32,
        out_buffer: *mut c_void,
        out_buffer_size: u32,
        bytes_returned: *mut u32,
        overlapped: *mut RawOverlapped,
    ) -> i32;
    fn GetOverlappedResult(
        file: isize,
        overlapped: *const RawOverlapped,
        bytes_transferred: *mut u32,
        wait: i32,
    ) -> i32;
    fn WaitForSingleObject(handle: isize, timeout_ms: u32) -> u32;
    fn CancelIoEx(file: isize, overlapped: *const RawOverlapped) -> i32;
}

#[cfg(windows)]
fn first_device_interface_path(guid_u128: u128) -> Option<Vec<u16>> {
    let guid = GUID::from_u128(guid_u128);
    let mut char_len = 0u32;
    if unsafe { CM_Get_Device_Interface_List_SizeW(&mut char_len, &guid, ptr::null(), 0) } != 0
        || char_len <= 1
    {
        return None;
    }
    let mut buf = vec![0u16; char_len as usize];
    if unsafe {
        CM_Get_Device_Interface_ListW(&guid, ptr::null(), buf.as_mut_ptr(), char_len, 0)
    } != 0
        || buf[0] == 0
    {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let mut first = buf[..end].to_vec();
    first.push(0);
    Some(first)
}

#[cfg(windows)]
struct OwnedRawHandle(isize);

#[cfg(windows)]
impl Drop for OwnedRawHandle {
    fn drop(&mut self) {
        if self.0 != 0 && self.0 != INVALID_HANDLE_VALUE.0 as isize {
            // SAFETY: RAII 配对释放有效内核句柄，杜绝早退泄漏。
            let _ = unsafe { CloseHandle(HANDLE(self.0 as *mut c_void)) };
        }
    }
}

/// 通过 Windows `overlapped` 异步 I/O 发送 Parsec VDD 控制码，并在超时取消后防止内核悬垂写。
#[cfg(windows)]
pub(super) fn parsec_ioctl(
    code: u32,
    in_buf: &[u8; 32],
) -> Result<u32, VirtualDisplayDiagnostic> {
    let path = first_device_interface_path(PARSEC_VDD_ADAPTER_GUID_U128).ok_or_else(|| {
        VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "未检测到 Parsec VDD 在线设备接口".to_owned(),
            user_action_hint: "请安装受支持的虚拟显示器驱动".to_owned(),
        }
    })?;
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_RW,
            SHARE_RW,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE.0 as isize {
        let err = unsafe { GetLastError() };
        let kind = if err == ERROR_ACCESS_DENIED {
            VirtualDisplayDiagKind::ElevationRequired
        } else {
            VirtualDisplayDiagKind::DriverNotInstalled
        };
        return Err(VirtualDisplayDiagnostic {
            kind,
            message: format!("打开 Parsec VDD 接口失败（错误码 {}）", err.0),
            user_action_hint: "请以管理员或系统服务运行".to_owned(),
        });
    }
    let _dev_guard = OwnedRawHandle(handle);

    // SAFETY: `GetOverlappedResult(..., bWait=TRUE)` 规范要求必须绑定手动重置（`manual_reset = 1`）专用事件句柄。
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event == 0 {
        let err = unsafe { GetLastError() };
        return Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
            message: format!(
                "创建 Parsec VDD Overlapped 事件句柄失败（错误码 {}）",
                err.0
            ),
            user_action_hint: "请检查系统内核句柄配额后重试".to_owned(),
        });
    }
    let _evt_guard = OwnedRawHandle(event);

    // 将 OVERLAPPED 与输出缓冲放在堆上：若 CancelIoEx 后内核驱动仍未在有界时间内结束 IRP，
    // 宁可泄露出极小的堆缓冲与事件句柄也不得让内核写入已销毁的栈帧（消除悬垂写 UB）。
    #[repr(C)]
    struct ParsecIoctlIoState {
        overlapped: RawOverlapped,
        out_val: u32,
    }
    let mut io_state = Box::new(ParsecIoctlIoState {
        overlapped: RawOverlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: event,
        },
        out_val: 0,
    });
    let mut transferred = 0u32;
    let mut timed_out = false;
    let mut kernel_still_pending = false;
    let ok = unsafe {
        let mut r = DeviceIoControl(
            handle,
            code,
            in_buf.as_ptr().cast::<c_void>(),
            in_buf.len() as u32,
            (&mut io_state.out_val as *mut u32).cast::<c_void>(),
            4,
            &mut transferred,
            &mut io_state.overlapped,
        );
        if r == 0 && GetLastError() == ERROR_IO_PENDING {
            let wait_rc = WaitForSingleObject(event, PARSEC_IOCTL_WAIT_TIMEOUT_MS);
            if wait_rc == WAIT_OBJECT_0 {
                r = GetOverlappedResult(handle, &io_state.overlapped, &mut transferred, 0);
            } else {
                timed_out = wait_rc == WAIT_TIMEOUT;
                let _ = CancelIoEx(handle, &io_state.overlapped);
                let cancel_wait = WaitForSingleObject(event, PARSEC_IOCTL_CANCEL_WAIT_MS);
                if cancel_wait == WAIT_OBJECT_0 {
                    let _ = GetOverlappedResult(handle, &io_state.overlapped, &mut transferred, 0);
                } else {
                    kernel_still_pending = true;
                }
                r = 0;
            }
        }
        r
    };
    if kernel_still_pending {
        tracing::error!(
            ioctl_code = format_args!("0x{code:08x}"),
            "Parsec VDD IOCTL 取消后仍未完成，已刻意保留堆缓冲与事件句柄以防内核悬垂写"
        );
        let _ = Box::into_raw(io_state);
        std::mem::forget(_evt_guard);
        return Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
            message: format!("Parsec VDD IOCTL 0x{code:08x} 等待超时且驱动取消未完成"),
            user_action_hint: "请检查 Parsec VDD 驱动状态，必要时重启被控端主机".to_owned(),
        });
    }
    if ok == 0 {
        let message = if timed_out {
            format!(
                "Parsec VDD IOCTL 0x{code:08x} 等待超时（{}ms）",
                PARSEC_IOCTL_WAIT_TIMEOUT_MS
            )
        } else {
            format!("Parsec VDD IOCTL 0x{code:08x} 失败")
        };
        return Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
            message,
            user_action_hint: "请检查 Parsec VDD 驱动状态".to_owned(),
        });
    }
    Ok(io_state.out_val)
}

/// 发送 Amyuni `usbmmidd_v2` 同步 `DeviceIoControl` 插拔报文。
#[cfg(windows)]
pub(super) fn amyuni_ioctl(code: u32, packet: &[u8]) -> Result<(), VirtualDisplayDiagnostic> {
    let path = first_device_interface_path(AMYUNI_USBMMIDD_GUID_U128).ok_or_else(|| {
        VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "未检测到 Amyuni usbmmidd_v2 在线接口".to_owned(),
            user_action_hint: "请安装 WHQL 签名 MttVDD 虚拟显示器驱动".to_owned(),
        }
    })?;
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_RW,
            SHARE_RW,
            ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE.0 as isize {
        let err = unsafe { GetLastError() };
        let kind = if err == ERROR_ACCESS_DENIED {
            VirtualDisplayDiagKind::ElevationRequired
        } else {
            VirtualDisplayDiagKind::DriverNotInstalled
        };
        return Err(VirtualDisplayDiagnostic {
            kind,
            message: format!("打开 Amyuni usbmmidd_v2 失败（错误码 {}）", err.0),
            user_action_hint: "请以管理员或系统服务运行".to_owned(),
        });
    }
    let _dev_guard = OwnedRawHandle(handle);
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            packet.as_ptr().cast::<c_void>(),
            packet.len() as u32,
            ptr::null_mut(),
            0,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
            message: format!("Amyuni IOCTL 0x{code:08x} 失败"),
            user_action_hint: "Windows 11 24H2+ 建议改用 WHQL MttVDD 驱动".to_owned(),
        });
    }
    Ok(())
}

/// 非 Windows 平台占位：拒绝调用 Parsec IOCTL。
#[cfg(not(windows))]
pub(super) fn parsec_ioctl(
    _code: u32,
    _in_buf: &[u8; 32],
) -> Result<u32, VirtualDisplayDiagnostic> {
    Err(VirtualDisplayDiagnostic {
        kind: VirtualDisplayDiagKind::DriverNotInstalled,
        message: "非 Windows 平台不支持 Parsec IOCTL".to_owned(),
        user_action_hint: String::new(),
    })
}

/// 非 Windows 平台占位：拒绝调用 Amyuni IOCTL。
#[cfg(not(windows))]
pub(super) fn amyuni_ioctl(_code: u32, _packet: &[u8]) -> Result<(), VirtualDisplayDiagnostic> {
    Err(VirtualDisplayDiagnostic {
        kind: VirtualDisplayDiagKind::DriverNotInstalled,
        message: "非 Windows 平台不支持 Amyuni IOCTL".to_owned(),
        user_action_hint: String::new(),
    })
}
