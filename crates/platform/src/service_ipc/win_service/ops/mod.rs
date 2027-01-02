//! Windows SCM 服务运行态只读查询、幂等安装/路径校准、崩溃自动重启配置与机器级数据目录 ACL 保护子模块。
//!
//! 设计约束：
//! - `query_windows_service_status` 仅申请 `SC_MANAGER_CONNECT | SERVICE_QUERY_STATUS`，普通标准用户进程可直接只读探测；
//! - 目录所有权接管与 SDDL ACL 保护拆离至 `dir_acl.rs`，幂等安装/启动与恢复策略拆离至 `install.rs`。
//!
//! @author kongweiguang

mod dir_acl;
mod install;
#[cfg(windows)]
mod secret_acl;

#[cfg(windows)]
pub(crate) use dir_acl::apply_sddl_dacl_to_directory_win;
pub use dir_acl::ensure_service_data_dir_acl;
pub use install::install_or_update_windows_service;
#[cfg(windows)]
pub(crate) use secret_acl::apply_owner_system_admins_file_dacl;

use crate::error::InfraError;

use super::{ScHandleGuard, to_wide_null, validate_service_name};

/// Windows 后台系统服务（`NNDeskHostService`）当前运行状态分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostServiceRuntimeState {
    /// 尚未在 Windows SCM 中注册服务。
    NotInstalled,
    /// 已注册服务，但当前处于停止态。
    Stopped,
    /// 服务正在启动过渡中。
    StartPending,
    /// 服务正在稳定运行。
    Running,
    /// 服务正在停止过渡中。
    StopPending,
    /// 非 Windows 平台不支持 Windows SCM 系统服务。
    Unsupported,
}

impl HostServiceRuntimeState {
    /// 判断服务是否已处于运行或正在启动态（桌面端据此进入委派等待而非启动重复内置监听）。
    pub const fn is_active_or_starting(self) -> bool {
        matches!(self, Self::Running | Self::StartPending)
    }
}

/// 只读探测指定 Windows 服务在 SCM 中的当前状态（普通标准用户进程可调用，无副作用）。
#[cfg(windows)]
pub fn query_windows_service_status(
    service_name: &str,
) -> Result<HostServiceRuntimeState, InfraError> {
    use windows::Win32::{
        Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, GetLastError},
        System::Services::{
            OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
            SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
            SERVICE_STOP_PENDING, SERVICE_STOPPED,
        },
    };
    use windows::core::PCWSTR;

    use super::{ScHandleGuard, to_wide_null};

    validate_service_name(service_name)?;
    let name_w = to_wide_null(service_name);

    // SAFETY: 仅申请只读连接权限打开本机 SCM，句柄立即交由 RAII 守卫释放。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map_err(|err| InfraError::InvalidInput {
            field: "scm",
            reason: format!("连接 Windows 服务管理器查询状态失败：{err}"),
        })?;
    let _scm_guard = ScHandleGuard(scm);

    // SAFETY: `name_w` 以 NUL 结尾，仅请求只读 `SERVICE_QUERY_STATUS`。
    let service = match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) }
    {
        Ok(handle) => handle,
        Err(err) => {
            let last = unsafe { GetLastError() };
            if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult()
                || last == ERROR_SERVICE_DOES_NOT_EXIST
            {
                return Ok(HostServiceRuntimeState::NotInstalled);
            }
            return Err(InfraError::InvalidInput {
                field: "service",
                reason: format!("查询 Windows 服务 {service_name} 失败：{err}"),
            });
        }
    };
    let _svc_guard = ScHandleGuard(service);

    let mut status = SERVICE_STATUS::default();
    // SAFETY: `service` 句柄有效且具备 `SERVICE_QUERY_STATUS` 权限。
    unsafe { QueryServiceStatus(service, &mut status) }.map_err(|err| {
        InfraError::InvalidInput {
            field: "service_status",
            reason: format!("读取 Windows 服务 {service_name} 状态失败：{err}"),
        }
    })?;

    Ok(match status.dwCurrentState {
        SERVICE_RUNNING => HostServiceRuntimeState::Running,
        SERVICE_START_PENDING => HostServiceRuntimeState::StartPending,
        SERVICE_STOP_PENDING => HostServiceRuntimeState::StopPending,
        SERVICE_STOPPED => HostServiceRuntimeState::Stopped,
        _ => HostServiceRuntimeState::Stopped,
    })
}

/// 非 Windows 平台始终返回 `HostServiceRuntimeState::Unsupported`。
#[cfg(not(windows))]
pub fn query_windows_service_status(
    service_name: &str,
) -> Result<HostServiceRuntimeState, InfraError> {
    validate_service_name(service_name)?;
    Ok(HostServiceRuntimeState::Unsupported)
}

/// 启动轮询时连续看到无错误码且未经历 `START_PENDING` 的 `SERVICE_STOPPED` 上限次数。
const SERVICE_STOPPED_POLL_FAILURE_THRESHOLD: usize = 6;

/// Windows 服务启动轮询单次采样判定结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceStartPollOutcome {
    /// 服务已进入 `SERVICE_RUNNING`。
    Running,
    /// 仍处于启动过渡或允许短暂观察的初始停止态。
    Pending,
    /// 启动失败或意外停止，附带可展示的诊断原因。
    Failed { reason: String },
}

/// 纯函数：根据 SCM 返回的当前状态码与退出码判定本次服务启动轮询结果。
///
/// 设计原因：部分主机在 `StartServiceW` 返回成功后前几拍仍短暂汇报 `SERVICE_STOPPED`，
/// 但若带有非零退出码、曾进入 `START_PENDING` 后退回停止态，或连续 6 拍滞留停止态，
/// 则说明服务进程未能正常启动，应尽早失败返回具体退出码而非傻等满 20 秒超时。
pub fn classify_service_start_poll(
    service_name: &str,
    state_code: u32,
    win32_exit: u32,
    service_specific_exit: u32,
    saw_start_pending: bool,
    consecutive_stopped_polls: usize,
) -> ServiceStartPollOutcome {
    const STATE_STOPPED: u32 = 1;
    const STATE_START_PENDING: u32 = 2;
    const STATE_RUNNING: u32 = 4;

    match state_code {
        STATE_RUNNING => ServiceStartPollOutcome::Running,
        STATE_STOPPED => {
            if win32_exit != 0
                || service_specific_exit != 0
                || saw_start_pending
                || consecutive_stopped_polls >= SERVICE_STOPPED_POLL_FAILURE_THRESHOLD
            {
                ServiceStartPollOutcome::Failed {
                    reason: format!(
                        "Windows 服务 {service_name} 启动后意外停止（win32_exit={win32_exit}, service_exit={service_specific_exit}）"
                    ),
                }
            } else {
                ServiceStartPollOutcome::Pending
            }
        }
        STATE_START_PENDING => ServiceStartPollOutcome::Pending,
        _ => ServiceStartPollOutcome::Pending,
    }
}

/// 纯函数：将 SCM 关键操作失败时的 Win32 错误码映射为面向排查的中文错误文案。
///
/// 针对桌面用户最常遇到的 `5`（拒绝访问）、`1072`（待删除挂起）与 `1053`（启动超时）
/// 给出直接可执行的排查建议，其余错误码保留原始编号便于定位。
pub fn format_service_win32_error(
    stage: &str,
    service_name: &str,
    raw_code: u32,
    detail: &str,
) -> String {
    match raw_code {
        5 => format!(
            "{stage} Windows 服务 {service_name} 失败（Win32=5，拒绝访问）：可能被安全软件（如 360/火绒/Defender）拦截，或 LocalSystem 无权访问自定义安装目录（{detail}）"
        ),
        1072 => format!(
            "{stage} Windows 服务 {service_name} 失败（Win32=1072）：服务已被标记为删除，请关闭服务管理器（services.msc）/任务管理器或重启系统后重试（{detail}）"
        ),
        1053 => format!(
            "{stage} Windows 服务 {service_name} 失败（Win32=1053）：服务启动响应超时，可能被安全软件拦截或系统高负载，请稍后重试（{detail}）"
        ),
        _ => format!("{stage} Windows 服务 {service_name} 失败（Win32={raw_code}）：{detail}"),
    }
}

/// 从 `windows::core::Error` 或紧随调用捕获的 `GetLastError()` 中提取真实 Win32 错误码。
#[cfg(windows)]
pub(super) fn extract_win32_error_code(err: &windows::core::Error, last_error: u32) -> u32 {
    let hr = err.code().0 as u32;
    if (hr & 0xFFFF_0000) == 0x8007_0000 {
        hr & 0xFFFF
    } else if last_error != 0 {
        last_error
    } else {
        hr
    }
}

/// 等待 Windows 服务退出过渡态的轮询步长（250ms）。
#[cfg(windows)]
pub(super) const SERVICE_STOP_POLL_INTERVAL_MS: u64 = 250;

/// 等待 Windows 服务停止或退出 `STOP_PENDING` 的最大轮询次数（48 × 250ms = 12s）。
#[cfg(windows)]
pub(super) const SERVICE_STOP_POLL_MAX_ATTEMPTS: usize = 48;

/// 在卸载服务前轮询等待服务到达 `SERVICE_STOPPED`（上限 12 秒，48 × 250ms），
/// 确认停止返回 `true`，超时或无法查询返回 `false`，防止立刻删除触发挂起标记阻断重装。
#[cfg(windows)]
pub(super) fn wait_service_stopped_bounded(
    service: windows::Win32::System::Services::SC_HANDLE,
) -> bool {
    use std::time::Duration;
    use windows::Win32::System::Services::{QueryServiceStatus, SERVICE_STATUS, SERVICE_STOPPED};

    for _ in 0..SERVICE_STOP_POLL_MAX_ATTEMPTS {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service, &mut status) }.is_ok()
            && status.dwCurrentState == SERVICE_STOPPED
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(SERVICE_STOP_POLL_INTERVAL_MS));
    }
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(service, &mut status) }.is_ok()
        && status.dwCurrentState == SERVICE_STOPPED
}
