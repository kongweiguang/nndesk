//! Windows SCM 服务幂等安装、升级路径校准、崩溃自动重启策略配置与启动就绪轮询子模块。
//!
//! 设计约束：
//! - 兼容首次安装与既有服务路径更新，所有 SCM/Service 句柄均由 `ScHandleGuard` 立即托管；
//! - 对 `ERROR_SERVICE_MARKED_FOR_DELETE`、`SERVICE_STOP_PENDING` 与 `ERROR_SERVICE_ALREADY_RUNNING` 做有界重试与状态核验。
//!
//! @author kongweiguang

#[cfg(windows)]
use super::{
    SERVICE_STOP_POLL_INTERVAL_MS, SERVICE_STOP_POLL_MAX_ATTEMPTS, ServiceStartPollOutcome,
    classify_service_start_poll, ensure_service_data_dir_acl, extract_win32_error_code,
    format_service_win32_error, wait_service_stopped_bounded,
};
use crate::error::InfraError;

use super::super::WindowsServiceConfig;

/// 等待 Windows 服务进入 `SERVICE_RUNNING` 的最大预算（吸收新装未签名二进制首跑杀软扫描耗时）。
#[cfg(windows)]
const SERVICE_START_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// `CreateServiceW` 遇到 `ERROR_SERVICE_MARKED_FOR_DELETE` 时的最大退避重试次数（20 × 250ms = 5s）。
#[cfg(windows)]
const CREATE_SERVICE_DELETE_RETRY_LIMIT: usize = 20;

/// 幂等安装或更新 Windows 宿主服务、配置崩溃自动重启策略并立即启动至运行态（需要管理员权限）。
///
/// 关键稳健性处理：
/// - 打开 SCM 显式申请 `SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE`，确保既有服务更新与新建均具合法权限；
/// - `CreateServiceW` / `OpenServiceW` 取得的句柄在循环内立即由 `ScHandleGuard` 接管，避免 `ChangeServiceConfigW` 失败时句柄泄漏；
/// - `CreateServiceW` 若遇 `ERROR_SERVICE_MARKED_FOR_DELETE`（1072），最多退避 20 × 250ms 等待 SCM 清理；
/// - 若现有服务处于 `SERVICE_STOP_PENDING`，等待预算放宽至 12s（48 × 250ms），超时仍未退出停止态直接报错；
/// - `StartServiceW` 若遇 `ERROR_SERVICE_ALREADY_RUNNING`（1056），立即复查 SCM 真实状态：
///   若已运行则直接成功返回，若处于 `SERVICE_STOP_PENDING` 则等待停止后再重试启动，若已为 `SERVICE_STOPPED` 则单次重试启动再等待就绪。
#[cfg(windows)]
pub fn install_or_update_windows_service(config: &WindowsServiceConfig) -> Result<(), InfraError> {
    use std::time::{Duration, Instant};

    use windows::Win32::{
        Foundation::{
            ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_EXISTS, ERROR_SERVICE_MARKED_FOR_DELETE,
            GetLastError,
        },
        System::Services::{
            ChangeServiceConfig2W, ChangeServiceConfigW, CreateServiceW, OpenSCManagerW,
            OpenServiceW, QueryServiceStatus, SC_ACTION, SC_ACTION_RESTART, SC_MANAGER_CONNECT,
            SC_MANAGER_CREATE_SERVICE, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
            SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_ERROR_NORMAL,
            SERVICE_FAILURE_ACTIONSW, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
            SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STOP_PENDING, SERVICE_STOPPED,
            SERVICE_WIN32_OWN_PROCESS, StartServiceW,
        },
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::{ScHandleGuard, to_wide_null};

    if !crate::platform::win_power_win32::is_current_process_elevated()? {
        return Err(InfraError::PermissionDenied {
            action: "install_service",
            reason: "安装或启动后台系统服务需要管理员权限（请确认 UAC 授权或以管理员身份运行）"
                .to_owned(),
        });
    }

    if let Some(root) = &config.config_root {
        ensure_service_data_dir_acl(root)?;
    }

    // 幂等启用 SoftwareSASGeneration（位 0），确保 Windows Server 锁屏下 SendSAS(FALSE) 可直接弹出密码框；
    // 若域组策略只读锁定则仅记录告警，不阻断系统服务安装本身。
    if let Err(err) = crate::platform::win_power_win32::ensure_software_sas_generation_enabled() {
        tracing::warn!(
            %err,
            "安装 Windows 服务时自动启用 SoftwareSASGeneration 策略失败，锁屏 Ctrl+Alt+Del 可能受组策略限制"
        );
    }

    let cmd_line = config.build_service_command_line()?;
    let service_name_w = to_wide_null(&config.service_name);
    let display_name_w = to_wide_null(&config.display_name);
    let cmd_line_w = to_wide_null(&cmd_line);

    // SAFETY: 显式申请 `SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE` 打开本机 SCM（需要管理员权限），立即交由 RAII 守卫释放。
    let scm = unsafe {
        OpenSCManagerW(
            PCWSTR::null(),
            PCWSTR::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
        )
    }
    .map_err(|err| {
        let last = unsafe { GetLastError() }.0;
        let code = extract_win32_error_code(&err, last);
        InfraError::InvalidInput {
            field: "scm",
            reason: format_service_win32_error(
                "打开 SCM 管理",
                &config.service_name,
                code,
                &err.to_string(),
            ),
        }
    })?;
    let _scm_guard = ScHandleGuard(scm);

    let mut marked_delete_retries = 0usize;
    let service = loop {
        // SAFETY: 所有宽字符串均以 NUL 结尾且在调用期间存活；返回的句柄立即交由 `ScHandleGuard` 释放。
        match unsafe {
            CreateServiceW(
                scm,
                PCWSTR(service_name_w.as_ptr()),
                PCWSTR(display_name_w.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(cmd_line_w.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        } {
            Ok(handle) => break ScHandleGuard(handle),
            Err(err) => {
                let last = unsafe { GetLastError() };
                if (err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult()
                    || last == ERROR_SERVICE_MARKED_FOR_DELETE)
                    && marked_delete_retries < CREATE_SERVICE_DELETE_RETRY_LIMIT
                {
                    marked_delete_retries += 1;
                    std::thread::sleep(Duration::from_millis(SERVICE_STOP_POLL_INTERVAL_MS));
                    continue;
                }
                if err.code() == ERROR_SERVICE_EXISTS.to_hresult() || last == ERROR_SERVICE_EXISTS {
                    // 已存在同名服务：按最小必需权限打开并立即交由 `ScHandleGuard` 包装，防止配置更新失败时泄漏句柄。
                    let existing = ScHandleGuard(
                        unsafe {
                            OpenServiceW(
                                scm,
                                PCWSTR(service_name_w.as_ptr()),
                                SERVICE_QUERY_STATUS | SERVICE_CHANGE_CONFIG | SERVICE_START,
                            )
                        }
                        .map_err(|open_err| {
                            let open_last = unsafe { GetLastError() }.0;
                            let code = extract_win32_error_code(&open_err, open_last);
                            InfraError::InvalidInput {
                                field: "service",
                                reason: format_service_win32_error(
                                    "打开既有",
                                    &config.service_name,
                                    code,
                                    &open_err.to_string(),
                                ),
                            }
                        })?,
                    );
                    // SAFETY: 所有宽字符串均以 NUL 结尾且在调用期间存活。
                    unsafe {
                        ChangeServiceConfigW(
                            existing.0,
                            SERVICE_WIN32_OWN_PROCESS,
                            SERVICE_AUTO_START,
                            SERVICE_ERROR_NORMAL,
                            PCWSTR(cmd_line_w.as_ptr()),
                            PCWSTR::null(),
                            None,
                            PCWSTR::null(),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            PCWSTR(display_name_w.as_ptr()),
                        )
                    }
                    .map_err(|cfg_err| {
                        let cfg_last = unsafe { GetLastError() }.0;
                        let code = extract_win32_error_code(&cfg_err, cfg_last);
                        InfraError::InvalidInput {
                            field: "service",
                            reason: format_service_win32_error(
                                "更新启动配置",
                                &config.service_name,
                                code,
                                &cfg_err.to_string(),
                            ),
                        }
                    })?;
                    break existing;
                }
                let code = extract_win32_error_code(&err, last.0);
                return Err(InfraError::InvalidInput {
                    field: "service",
                    reason: format_service_win32_error(
                        "注册",
                        &config.service_name,
                        code,
                        &err.to_string(),
                    ),
                });
            }
        }
    };

    // 配置 SCM 崩溃自愈恢复策略：1/2/后续异常退出分别延迟 5s 自动拉起，1 天无崩溃复位计数。
    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 10_000,
        },
    ];
    let failure_actions = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `failure_actions` 与 `actions` 栈上存活，长度与指针精确匹配。
    let _ = unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some((&failure_actions as *const SERVICE_FAILURE_ACTIONSW).cast()),
        )
    };

    // 若服务恰处于 STOP_PENDING，有界等待至多 12s（48 × 250ms）待其退出停止过渡态后再启动；
    // 若等待结束后仍停留在 STOP_PENDING，则直接返回超时错误，避免盲目调 StartServiceW。
    let mut last_stop_poll_state = None;
    for _ in 0..SERVICE_STOP_POLL_MAX_ATTEMPTS {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service.0, &mut status) }.is_err() {
            last_stop_poll_state = None;
            break;
        }
        last_stop_poll_state = Some(status.dwCurrentState);
        if status.dwCurrentState == SERVICE_RUNNING {
            return Ok(());
        }
        if status.dwCurrentState != SERVICE_STOP_PENDING {
            break;
        }
        std::thread::sleep(Duration::from_millis(SERVICE_STOP_POLL_INTERVAL_MS));
    }
    if last_stop_poll_state == Some(SERVICE_STOP_PENDING) {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() {
            if status.dwCurrentState == SERVICE_RUNNING {
                return Ok(());
            }
            if status.dwCurrentState == SERVICE_STOP_PENDING {
                return Err(InfraError::InvalidInput {
                    field: "service_start",
                    reason: "Windows 服务正在停止中，超时未完成停机，请稍后重试".to_owned(),
                });
            }
        }
    }

    // SAFETY: 无额外启动参数；若服务返回 1056（ERROR_SERVICE_ALREADY_RUNNING），
    // 立即查询 SCM 真实状态区分「已在运行」「正在停止过渡」与「刚停止退出」竞态窗口。
    if let Err(err) = unsafe { StartServiceW(service.0, None) } {
        let last = unsafe { GetLastError() };
        if err.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult()
            || last == ERROR_SERVICE_ALREADY_RUNNING
        {
            let mut status = SERVICE_STATUS::default();
            if unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() {
                if status.dwCurrentState == SERVICE_RUNNING {
                    return Ok(());
                }
                let should_retry_start = match status.dwCurrentState {
                    SERVICE_STOP_PENDING => {
                        if !wait_service_stopped_bounded(service.0) {
                            return Err(InfraError::InvalidInput {
                                field: "service_start",
                                reason: "Windows 服务正在停止中，超时未完成停机，请稍后重试"
                                    .to_owned(),
                            });
                        }
                        true
                    }
                    SERVICE_STOPPED => true,
                    _ => false,
                };
                if should_retry_start
                    && let Err(retry_err) = unsafe { StartServiceW(service.0, None) }
                {
                    let retry_last = unsafe { GetLastError() };
                    if retry_err.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult()
                        && retry_last != ERROR_SERVICE_ALREADY_RUNNING
                    {
                        let code = extract_win32_error_code(&retry_err, retry_last.0);
                        return Err(InfraError::InvalidInput {
                            field: "service_start",
                            reason: format_service_win32_error(
                                "重试启动",
                                &config.service_name,
                                code,
                                &retry_err.to_string(),
                            ),
                        });
                    }
                }
            }
        } else {
            let code = extract_win32_error_code(&err, last.0);
            return Err(InfraError::InvalidInput {
                field: "service_start",
                reason: format_service_win32_error(
                    "启动",
                    &config.service_name,
                    code,
                    &err.to_string(),
                ),
            });
        }
    }

    // 有界等待至多 20s 确认服务进入 `SERVICE_RUNNING`；若服务带错停止、启动后退回停止态或连续多拍滞留停止态则立即返回诊断错误。
    let start_deadline = Instant::now() + SERVICE_START_WAIT_TIMEOUT;
    let mut saw_start_pending = false;
    let mut consecutive_stopped_polls = 0usize;
    let mut last_state = SERVICE_STOPPED;
    while Instant::now() < start_deadline {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok() {
            last_state = status.dwCurrentState;
            match status.dwCurrentState {
                SERVICE_START_PENDING => {
                    saw_start_pending = true;
                    consecutive_stopped_polls = 0;
                }
                SERVICE_STOPPED => {
                    consecutive_stopped_polls += 1;
                }
                _ => {
                    consecutive_stopped_polls = 0;
                }
            }
            match classify_service_start_poll(
                &config.service_name,
                status.dwCurrentState.0,
                status.dwWin32ExitCode,
                status.dwServiceSpecificExitCode,
                saw_start_pending,
                consecutive_stopped_polls,
            ) {
                ServiceStartPollOutcome::Running => return Ok(()),
                ServiceStartPollOutcome::Failed { reason } => {
                    return Err(InfraError::InvalidInput {
                        field: "service_start",
                        reason,
                    });
                }
                ServiceStartPollOutcome::Pending => {}
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(InfraError::InvalidInput {
        field: "service_start",
        reason: format!(
            "等待 Windows 服务 {} 进入运行态超时（20s，最后状态码：{:?}）",
            config.service_name, last_state
        ),
    })
}

/// 非 Windows 平台对 SCM 安装/更新返回明确未支持提示。
#[cfg(not(windows))]
pub fn install_or_update_windows_service(config: &WindowsServiceConfig) -> Result<(), InfraError> {
    let _ = config.build_service_command_line()?;
    Err(InfraError::invalid_input(
        "platform",
        "当前平台非 Windows，不支持 SCM 服务安装",
    ))
}
