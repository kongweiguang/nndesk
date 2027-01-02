//! Windows 服务 `--worker` 进程级 COM 安全描述符构造与初始化守卫。
//!
//! 拆分自 `win_virtual_file_drop.rs`，隔离 `SYSTEM` 进程面向普通用户 `explorer.exe` 暴露
//! 本地 COM 剪贴板对象所需的最小权限绝对安全描述符与 `CoInitializeSecurity` 初始化逻辑。
//!
//! @author kongweiguang

use crate::error::InfraError;

/// Windows 服务 `--worker` 进程生命周期级 COM 安全守卫：
/// 保持一次 `CoInitializeEx(COINIT_MULTITHREADED)` 存活直至进程退出，防止进程内 COM 引用计数归零导致
/// `CoInitializeSecurity` 策略被 Windows 重置。
///
/// 通过 `PhantomData<*mut ()>` 显式禁止跨线程 `Send`/`Sync`，保证 `CoUninitialize` 严格在初始化线程配对释放。
pub struct WorkerComSecurityGuard {
    #[cfg(windows)]
    should_uninit: bool,
    _not_send_sync: std::marker::PhantomData<*mut ()>,
}

impl Drop for WorkerComSecurityGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.should_uninit {
            // SAFETY: 与 `configure_service_worker_com_security` 中成功的 `CoInitializeEx` 严格 1:1 配对。
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

/// 为 Windows 服务拉起的交互式 `--worker` 进程初始化最小权限本地 COM 安全描述符。
#[cfg(windows)]
struct OwnedAbsoluteSecurityDescriptor {
    abs_sd_buf: Vec<u8>,
    _dacl_buf: Vec<u8>,
    _sacl_buf: Vec<u8>,
    _owner_buf: Vec<u8>,
    _group_buf: Vec<u8>,
}

#[cfg(windows)]
impl OwnedAbsoluteSecurityDescriptor {
    fn as_ptr(&mut self) -> windows::Win32::Security::PSECURITY_DESCRIPTOR {
        windows::Win32::Security::PSECURITY_DESCRIPTOR(self.abs_sd_buf.as_mut_ptr().cast())
    }
}

/// 构造并校验证明可用于 `CoInitializeSecurity` 的绝对安全描述符（`ConvertStringSecurityDescriptorToSecurityDescriptorW` + `MakeAbsoluteSD` + `IsValidSecurityDescriptor`）。
#[cfg(windows)]
fn build_worker_com_absolute_sd() -> Result<OwnedAbsoluteSecurityDescriptor, InfraError> {
    use windows::{
        Win32::{
            Foundation::{ERROR_INSUFFICIENT_BUFFER, HLOCAL, LocalFree},
            Security::{
                ACL,
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                IsValidSecurityDescriptor, MakeAbsoluteSD, PSECURITY_DESCRIPTOR, PSID,
                SECURITY_DESCRIPTOR,
            },
        },
        core::PCWSTR,
    };

    // 仅授予本地 COM 执行权限（0x3 = COM_RIGHTS_EXECUTE | COM_RIGHTS_EXECUTE_LOCAL），严禁开放远程 COM；
    // 优先绑定当前已验证交互会话用户 SID，若服务启动时尚无登录用户则回落 `IU`。
    let user_ace = crate::platform::win_session::resolve_active_console_user_identity()
        .map(|(_, sid)| sid)
        .filter(|sid| crate::platform::win_user_process::is_interactive_user_sid(sid))
        .unwrap_or_else(|| "IU".to_owned());
    let sddl = format!("O:SYG:SYD:(A;;0x3;;;SY)(A;;0x3;;;BA)(A;;0x3;;;{user_ace})\0");
    let wide: Vec<u16> = sddl.encode_utf16().collect();
    let mut self_rel_sd = PSECURITY_DESCRIPTOR::default();

    // SAFETY: `wide` 为合法 NUL 结尾 UTF-16 SDDL 字符串，`self_rel_sd` 经 `LocalFree` 释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide.as_ptr()),
            SDDL_REVISION_1,
            &mut self_rel_sd,
            None,
        )
    }
    .map_err(|err| InfraError::Clipboard {
        reason: format!("构造 Worker COM 安全描述符失败：{err}"),
    })?;

    // `CoInitializeSecurity` 严禁传入自相对安全描述符（会报 E_INVALIDARG），必须先经 `MakeAbsoluteSD` 转换。
    let mut abs_sd_size = 0u32;
    let mut dacl_size = 0u32;
    let mut sacl_size = 0u32;
    let mut owner_size = 0u32;
    let mut group_size = 0u32;
    // SAFETY: 首次探测各缓冲区所需字节数，期望返回 `ERROR_INSUFFICIENT_BUFFER`。
    let probe_res = unsafe {
        MakeAbsoluteSD(
            self_rel_sd,
            None,
            &mut abs_sd_size,
            None,
            &mut dacl_size,
            None,
            &mut sacl_size,
            None,
            &mut owner_size,
            None,
            &mut group_size,
        )
    };
    if let Err(err) = probe_res
        && err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult()
    {
        // SAFETY: 释放自相对安全描述符。
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self_rel_sd.0)));
        }
        return Err(InfraError::Clipboard {
            reason: format!("探测绝对 COM 安全描述符缓冲区失败：{err}"),
        });
    }

    let mut abs_sd_buf =
        vec![0u8; abs_sd_size.max(std::mem::size_of::<SECURITY_DESCRIPTOR>() as u32) as usize];
    let mut dacl_buf = vec![0u8; dacl_size as usize];
    let mut sacl_buf = vec![0u8; sacl_size as usize];
    let mut owner_buf = vec![0u8; owner_size as usize];
    let mut group_buf = vec![0u8; group_size as usize];

    let abs_sd_ptr = PSECURITY_DESCRIPTOR(abs_sd_buf.as_mut_ptr().cast());
    let dacl_ptr = (!dacl_buf.is_empty()).then(|| dacl_buf.as_mut_ptr().cast::<ACL>());
    let sacl_ptr = (!sacl_buf.is_empty()).then(|| sacl_buf.as_mut_ptr().cast::<ACL>());
    let owner_ptr = (!owner_buf.is_empty()).then(|| PSID(owner_buf.as_mut_ptr().cast()));
    let group_ptr = (!group_buf.is_empty()).then(|| PSID(group_buf.as_mut_ptr().cast()));

    // SAFETY: 所有缓冲区按首次探测长度精确分配并在返回结构体内保持存活。
    let make_res = unsafe {
        MakeAbsoluteSD(
            self_rel_sd,
            Some(abs_sd_ptr),
            &mut abs_sd_size,
            dacl_ptr,
            &mut dacl_size,
            sacl_ptr,
            &mut sacl_size,
            owner_ptr,
            &mut owner_size,
            group_ptr,
            &mut group_size,
        )
    };
    // SAFETY: `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的自相对描述符已转换完毕，立即释放。
    unsafe {
        let _ = LocalFree(Some(HLOCAL(self_rel_sd.0)));
    }
    make_res.map_err(|err| InfraError::Clipboard {
        reason: format!("转换绝对 COM 安全描述符失败：{err}"),
    })?;

    // SAFETY: `abs_sd_ptr` 及其关联子缓冲区仍在本函数栈上存活，只读校验其结构合法性。
    if !unsafe { IsValidSecurityDescriptor(abs_sd_ptr) }.as_bool() {
        return Err(InfraError::Clipboard {
            reason: "转换后的绝对 COM 安全描述符未通过 IsValidSecurityDescriptor 校验".to_owned(),
        });
    }

    Ok(OwnedAbsoluteSecurityDescriptor {
        abs_sd_buf,
        _dacl_buf: dacl_buf,
        _sacl_buf: sacl_buf,
        _owner_buf: owner_buf,
        _group_buf: group_buf,
    })
}

/// 供确定性回归测试直接验证绝对 COM 安全描述符构造与合法性（不受进程内 `RPC_E_TOO_LATE` 干扰）。
#[doc(hidden)]
pub fn validate_worker_com_absolute_security_descriptor() -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        let _ = build_worker_com_absolute_sd()?;
    }
    Ok(())
}

/// 允许 `LocalSystem`（`SY`）、管理员（`BA`）与交互式登录用户（`IU`）进行本地 COM 调用（`COM_RIGHTS_EXECUTE | COM_RIGHTS_EXECUTE_LOCAL = 0x3`），
/// 解决 `SYSTEM` 权限 `--worker` 调用 `OleSetClipboard` 后普通用户权限的 `explorer.exe` 粘贴被 COM 拦截（`E_ACCESSDENIED`）的问题。
pub fn configure_service_worker_com_security() -> Result<WorkerComSecurityGuard, InfraError> {
    #[cfg(windows)]
    {
        use windows::Win32::{
            Foundation::{RPC_E_CHANGED_MODE, RPC_E_TOO_LATE},
            System::Com::{
                COINIT_MULTITHREADED, CoInitializeEx, CoInitializeSecurity, CoUninitialize,
                EOAC_NONE, RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IDENTIFY,
            },
        };

        let mut abs_sd = build_worker_com_absolute_sd()?;
        let abs_sd_ptr = abs_sd.as_ptr();

        // SAFETY: `CoInitializeSecurity` 要求当前线程已初始化 COM；显式区分成功、`RPC_E_CHANGED_MODE` 与真实错误，
        // 仅在 `CoInitializeEx` 成功时由 `WorkerComSecurityGuard` 负责配对 `CoUninitialize`。
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_init_ok = if com_hr.is_ok() {
            true
        } else if com_hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(InfraError::Clipboard {
                reason: format!("初始化 Worker COM 套件失败：{com_hr:?}"),
            });
        };

        // SAFETY: `abs_sd` 在 `CoInitializeSecurity` 完成前保持存活，重复调用返回 `RPC_E_TOO_LATE` 视为幂等成功。
        let init_res = unsafe {
            CoInitializeSecurity(
                Some(abs_sd_ptr),
                -1,
                None,
                None,
                RPC_C_AUTHN_LEVEL_DEFAULT,
                RPC_C_IMP_LEVEL_IDENTIFY,
                None,
                EOAC_NONE,
                None,
            )
        };

        match init_res {
            Ok(()) => Ok(WorkerComSecurityGuard {
                should_uninit: com_init_ok,
                _not_send_sync: std::marker::PhantomData,
            }),
            Err(err) if err.code() == RPC_E_TOO_LATE => Ok(WorkerComSecurityGuard {
                should_uninit: com_init_ok,
                _not_send_sync: std::marker::PhantomData,
            }),
            Err(err) => {
                if com_init_ok {
                    // SAFETY: 失败路径立即释放刚初始化的 COM 引用。
                    unsafe {
                        CoUninitialize();
                    }
                }
                Err(InfraError::Clipboard {
                    reason: format!("初始化 Worker COM 安全策略失败：{err}"),
                })
            }
        }
    }

    #[cfg(not(windows))]
    {
        Ok(WorkerComSecurityGuard {
            _not_send_sync: std::marker::PhantomData,
        })
    }
}
