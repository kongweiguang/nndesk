//! Windows SCM `StartServiceCtrlDispatcherW` 服务生命周期与控制码分发子模块。
//!
//! 关键约束：
//! - `SERVICE_CONTROL_STOP` / `SERVICE_CONTROL_SHUTDOWN` 立即触发回调通知上层按 `ShutdownDeadline` 优雅停机；
//! - `SERVICE_CONTROL_SESSIONCHANGE` 通知上层 Session 0 监管器立即响应控制台会话切换。
//!
//! @author kongweiguang

use std::sync::Arc;
#[cfg(windows)]
use std::sync::Mutex;

use crate::error::InfraError;

#[cfg(windows)]
use super::to_wide_null;
use super::validate_service_name;

/// SCM 控制事件回调契约：供 `nndesk-host` 将 `STOP`/`SHUTDOWN`/`SESSIONCHANGE` 桥接到异步监管器。
pub struct ServiceDispatchHooks {
    pub on_stop: Arc<dyn Fn() + Send + Sync>,
    pub on_session_change: Arc<dyn Fn(u32) + Send + Sync>,
    pub run_body: Box<dyn FnOnce() -> Result<(), InfraError> + Send>,
}

/// 连接 Windows SCM 控制分发器并进入 `ServiceMain`；非 SCM 启动环境将返回清晰 Win32 错误。
#[cfg(windows)]
pub fn run_windows_service_dispatcher(
    service_name: &str,
    hooks: ServiceDispatchHooks,
) -> Result<(), InfraError> {
    use windows::Win32::System::Services::{SERVICE_TABLE_ENTRYW, StartServiceCtrlDispatcherW};
    use windows::core::PWSTR;

    validate_service_name(service_name)?;
    {
        let mut slot = DISPATCH_STATE
            .lock()
            .map_err(|_| InfraError::InvalidInput {
                field: "service_dispatch",
                reason: "Windows 服务分发状态锁已中毒".to_owned(),
            })?;
        if slot.is_some() {
            return Err(InfraError::invalid_input(
                "service_dispatch",
                "当前进程已存在活动中的 Windows 服务分发器",
            ));
        }
        *slot = Some(ActiveServiceState {
            service_name: service_name.to_owned(),
            hooks: Some(hooks),
            status_handle: None,
            on_stop: None,
            on_session_change: None,
            run_result: Ok(()),
        });
    }

    let mut name_wide = to_wide_null(service_name);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_wide.as_mut_ptr()),
            lpServiceProc: Some(windows_service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];

    // SAFETY: `table` 以空 `SERVICE_TABLE_ENTRYW` 结尾，`name_wide` 在整个分发期间保持有效。
    let dispatch_res = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };

    let final_state = DISPATCH_STATE
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());

    if let Err(err) = dispatch_res {
        return Err(InfraError::InvalidInput {
            field: "scm_dispatcher",
            reason: format!(
                "启动 Windows SCM 分发器失败（`--run-service` 须由 Windows 服务管理器拉起，前台调试请改用 `--run-console`）：{err}"
            ),
        });
    }
    match final_state {
        Some(state) => state.run_result,
        None => Ok(()),
    }
}

/// 非 Windows 平台对 SCM 分发返回明确未支持提示。
#[cfg(not(windows))]
pub fn run_windows_service_dispatcher(
    service_name: &str,
    _hooks: ServiceDispatchHooks,
) -> Result<(), InfraError> {
    validate_service_name(service_name)?;
    Err(InfraError::invalid_input(
        "platform",
        "当前平台非 Windows，请使用 `--run-console` 模式运行守护进程",
    ))
}

#[cfg(windows)]
#[derive(Clone, Copy)]
struct SendStatusHandle(windows::Win32::System::Services::SERVICE_STATUS_HANDLE);

#[cfg(windows)]
// SAFETY: `SERVICE_STATUS_HANDLE` 是 SCM 颁发的只读内核标识句柄，Windows 文档明确允许跨线程调用 `SetServiceStatus`。
unsafe impl Send for SendStatusHandle {}

#[cfg(windows)]
struct ActiveServiceState {
    service_name: String,
    hooks: Option<ServiceDispatchHooks>,
    status_handle: Option<SendStatusHandle>,
    on_stop: Option<Arc<dyn Fn() + Send + Sync>>,
    on_session_change: Option<Arc<dyn Fn(u32) + Send + Sync>>,
    run_result: Result<(), InfraError>,
}

#[cfg(windows)]
static DISPATCH_STATE: Mutex<Option<ActiveServiceState>> = Mutex::new(None);

/// Win32 `ServiceMain` 入口：注册控制处理函数、上报 `RUNNING`、执行业务主体并在退出前上报 `STOPPED`。
#[cfg(windows)]
unsafe extern "system" fn windows_service_main(_argc: u32, _argv: *mut windows::core::PWSTR) {
    use windows::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN,
        SERVICE_ACCEPT_STOP, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STOP_PENDING,
        SERVICE_STOPPED,
    };
    use windows::core::PCWSTR;

    let (service_name, hooks) = {
        let Ok(mut guard) = DISPATCH_STATE.lock() else {
            return;
        };
        let Some(state) = guard.as_mut() else {
            return;
        };
        let Some(hooks) = state.hooks.take() else {
            return;
        };
        state.on_stop = Some(Arc::clone(&hooks.on_stop));
        state.on_session_change = Some(Arc::clone(&hooks.on_session_change));
        (state.service_name.clone(), hooks)
    };

    let name_wide = to_wide_null(&service_name);
    // SAFETY: `name_wide` 以 NUL 结尾，`windows_service_control_handler` 为合法 `extern "system"` 回调。
    let Ok(status_handle) = (unsafe {
        RegisterServiceCtrlHandlerExW(
            PCWSTR(name_wide.as_ptr()),
            Some(windows_service_control_handler),
            None,
        )
    }) else {
        return;
    };

    if let Ok(mut guard) = DISPATCH_STATE.lock()
        && let Some(state) = guard.as_mut()
    {
        state.status_handle = Some(SendStatusHandle(status_handle));
    }

    report_service_status(status_handle, SERVICE_START_PENDING, 0, 0, 5_000);
    report_service_status(
        status_handle,
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
        0,
        0,
    );

    let outcome = (hooks.run_body)();
    let exit_code = u32::from(outcome.is_err());

    report_service_status(status_handle, SERVICE_STOP_PENDING, 0, exit_code, 5_000);
    if let Ok(mut guard) = DISPATCH_STATE.lock()
        && let Some(state) = guard.as_mut()
    {
        state.run_result = outcome;
    }
    report_service_status(status_handle, SERVICE_STOPPED, 0, exit_code, 0);
}

/// Win32 SCM 控制码回调：处理停机、系统关机、会话切换与状态探活。
#[cfg(windows)]
unsafe extern "system" fn windows_service_control_handler(
    control: u32,
    event_type: u32,
    _event_data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    use windows::Win32::{
        Foundation::{ERROR_CALL_NOT_IMPLEMENTED, NO_ERROR},
        System::Services::{
            SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
            SERVICE_CONTROL_STOP, SERVICE_STOP_PENDING,
        },
    };

    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            let (status_handle, on_stop) = DISPATCH_STATE
                .lock()
                .ok()
                .and_then(|guard| guard.as_ref().map(|s| (s.status_handle, s.on_stop.clone())))
                .unwrap_or((None, None));
            if let Some(handle) = status_handle {
                report_service_status(handle.0, SERVICE_STOP_PENDING, 0, 0, 8_000);
            }
            if let Some(callback) = on_stop {
                callback();
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            let on_change = DISPATCH_STATE
                .lock()
                .ok()
                .and_then(|guard| guard.as_ref().and_then(|s| s.on_session_change.clone()));
            if let Some(callback) = on_change {
                callback(event_type);
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

/// 向 SCM 上报最新 `SERVICE_STATUS` 状态快照。
#[cfg(windows)]
fn report_service_status(
    handle: windows::Win32::System::Services::SERVICE_STATUS_HANDLE,
    current_state: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE,
    controls_accepted: u32,
    exit_code: u32,
    wait_hint_ms: u32,
) {
    use windows::Win32::System::Services::{
        SERVICE_STATUS, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
    };

    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: current_state,
        dwControlsAccepted: controls_accepted,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint_ms,
    };
    // SAFETY: `handle` 来自当前进程 `RegisterServiceCtrlHandlerExW`，`status` 栈上有效。
    let _ = unsafe { SetServiceStatus(handle, &status) };
}
