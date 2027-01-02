//! Windows SCM 服务注册、卸载与 `StartServiceCtrlDispatcherW` 生命周期分发适配器。
//!
//! 关键约束：
//! - 严禁在自动化测试中调用真实 SCM 安装/卸载接口；
//! - 服务分发与控制回调拆离至 `dispatch.rs`，状态查询、ACL 保护与幂等安装/启动拆离至 `ops/`。
//!
//! @author kongweiguang

mod dispatch;
mod ops;

pub use dispatch::{ServiceDispatchHooks, run_windows_service_dispatcher};
#[cfg(windows)]
pub(crate) use ops::apply_sddl_dacl_to_directory_win;
pub use ops::{
    HostServiceRuntimeState, ServiceStartPollOutcome, classify_service_start_poll,
    ensure_service_data_dir_acl, format_service_win32_error, install_or_update_windows_service,
    query_windows_service_status,
};

use std::path::PathBuf;

use crate::error::InfraError;

/// NNDesk 默认 Windows 服务内部名称。
pub const NNDESK_SERVICE_NAME: &str = "NNDeskHostService";

/// NNDesk 默认 Windows 服务显示名称。
pub const NNDESK_SERVICE_DISPLAY_NAME: &str = "NNDesk Remote Desktop Host Service";

/// Windows SCM 服务安装与注册参数。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowsServiceConfig {
    pub service_name: String,
    pub display_name: String,
    pub binary_path: PathBuf,
    pub config_root: Option<PathBuf>,
}

impl WindowsServiceConfig {
    /// 构造指向当前可执行文件并带有 `--run-service` 参数的标准服务安装配置。
    pub fn for_current_exe(service_name: impl Into<String>) -> Result<Self, InfraError> {
        let binary_path = std::env::current_exe()
            .map_err(|err| InfraError::storage_io("获取当前宿主可执行文件路径", err))?;
        Ok(Self {
            service_name: service_name.into(),
            display_name: NNDESK_SERVICE_DISPLAY_NAME.to_owned(),
            binary_path,
            config_root: None,
        })
    }

    /// 构造遵循 `CommandLineToArgvW` 规则的 SCM `lpBinaryPathName` 启动命令行（正确转义尾部反斜杠与内嵌引号）。
    pub fn build_service_command_line(&self) -> Result<String, InfraError> {
        use crate::platform::win_session::quote_windows_command_arg;

        validate_service_name(&self.service_name)?;
        let exe = self.binary_path.to_str().ok_or_else(|| {
            InfraError::invalid_input("binary_path", "可执行文件路径包含非 UTF-8 字符")
        })?;
        if exe.trim().is_empty() {
            return Err(InfraError::invalid_input(
                "binary_path",
                "可执行文件路径不能为空",
            ));
        }
        let mut cmd = format!(
            "{} --run-service --service-name {}",
            quote_windows_command_arg(exe, true)?,
            self.service_name
        );
        if let Some(root) = &self.config_root {
            let root_str = root.to_str().ok_or_else(|| {
                InfraError::invalid_input("config_root", "配置目录路径包含非 UTF-8 字符")
            })?;
            if root_str.trim().is_empty() {
                return Err(InfraError::invalid_input(
                    "config_root",
                    "配置目录路径不能为空",
                ));
            }
            cmd.push_str(" --config-root ");
            cmd.push_str(&quote_windows_command_arg(root_str, true)?);
        }
        Ok(cmd)
    }
}

/// 校验 Windows 服务名合法性（1..=128 字符，仅允许 ASCII 字母、数字、`-` 与 `_`，防命令注入）。
pub fn validate_service_name(name: &str) -> Result<(), InfraError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name || trimmed.len() > 128 {
        return Err(InfraError::invalid_input(
            "service_name",
            "Windows 服务名长度必须在 1 到 128 字节之间且不含首尾空白",
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(InfraError::invalid_input(
            "service_name",
            "Windows 服务名仅允许 ASCII 字母、数字、'-' 与 '_'",
        ));
    }
    Ok(())
}

/// 向 Windows 服务控制管理器（SCM）安装自启动宿主服务（需要管理员权限）。
#[cfg(windows)]
pub fn install_windows_service(config: &WindowsServiceConfig) -> Result<(), InfraError> {
    use windows::Win32::System::Services::{
        CreateServiceW, OpenSCManagerW, SC_MANAGER_CREATE_SERVICE, SERVICE_ALL_ACCESS,
        SERVICE_AUTO_START, SERVICE_ERROR_NORMAL, SERVICE_WIN32_OWN_PROCESS,
    };
    use windows::core::PCWSTR;

    let cmd_line = config.build_service_command_line()?;
    let service_name_w = to_wide_null(&config.service_name);
    let display_name_w = to_wide_null(&config.display_name);
    let cmd_line_w = to_wide_null(&cmd_line);

    // SAFETY: 打开本机默认 SCM 数据库，立即由 RAII 句柄守卫负责释放。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CREATE_SERVICE) }
        .map_err(|err| InfraError::InvalidInput {
            field: "scm",
            reason: format!("打开 Windows 服务管理器失败（请使用管理员权限运行）：{err}"),
        })?;
    let _scm_guard = ScHandleGuard(scm);

    // SAFETY: 所有宽字符串均以 NUL 结尾且在调用期间存活；返回的句柄立即交由 RAII 守卫释放。
    let service = unsafe {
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
    }
    .map_err(|err| InfraError::InvalidInput {
        field: "service",
        reason: format!("注册 Windows 服务 {} 失败：{err}", config.service_name),
    })?;
    let _svc_guard = ScHandleGuard(service);
    Ok(())
}

/// 停止并卸载指定名称的 Windows 服务（需要管理员权限）。
///
/// 设计约束：
/// - 若目标服务在 SCM 中已不存在（`ERROR_SERVICE_DOES_NOT_EXIST`），按幂等已卸载返回 `Ok(())`；
/// - 发出停止请求后有界等待 12 秒确认到达 `SERVICE_STOPPED`，超时则直接报错而非强行 `DeleteService`，
///   防止留下 `ERROR_SERVICE_MARKED_FOR_DELETE` 僵尸状态阻断后续重装。
#[cfg(windows)]
pub fn uninstall_windows_service(service_name: &str) -> Result<(), InfraError> {
    use windows::Win32::{
        Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, GetLastError},
        System::Services::{
            ControlService, DeleteService, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT,
            SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS, SERVICE_STATUS, SERVICE_STOP,
        },
    };
    use windows::core::PCWSTR;

    const DELETE_RIGHT: u32 = 0x0001_0000;
    validate_service_name(service_name)?;
    let service_name_w = to_wide_null(service_name);

    // SAFETY: 打开本机 SCM 并用 RAII 守卫确保句柄关闭。
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map_err(|err| InfraError::InvalidInput {
            field: "scm",
            reason: format!("打开 Windows 服务管理器失败（请使用管理员权限运行）：{err}"),
        })?;
    let _scm_guard = ScHandleGuard(scm);

    // SAFETY: `service_name_w` 以 NUL 结尾，仅申请停止、查询与删除权限。
    let service = match unsafe {
        OpenServiceW(
            scm,
            PCWSTR(service_name_w.as_ptr()),
            SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE_RIGHT,
        )
    } {
        Ok(handle) => handle,
        Err(err) => {
            let last = unsafe { GetLastError() };
            if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult()
                || last == ERROR_SERVICE_DOES_NOT_EXIST
            {
                return Ok(());
            }
            return Err(InfraError::InvalidInput {
                field: "service",
                reason: format!("打开 Windows 服务 {service_name} 失败：{err}"),
            });
        }
    };
    let _svc_guard = ScHandleGuard(service);

    // 卸载前先尽力请求停止服务并有界等待停止完成；超时则中止删除以避免留下挂起删除态。
    let mut status = SERVICE_STATUS::default();
    // SAFETY: `status` 已有效初始化。
    let _ = unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut status) };
    if !ops::wait_service_stopped_bounded(service) {
        return Err(InfraError::InvalidInput {
            field: "service",
            reason: "等待 Windows 服务停止超时，请稍后重试卸载".to_owned(),
        });
    }

    // SAFETY: 句柄持有 `DELETE` 权限且受守卫管理。
    unsafe { DeleteService(service) }.map_err(|err| InfraError::InvalidInput {
        field: "service",
        reason: format!("删除 Windows 服务 {service_name} 失败：{err}"),
    })?;
    Ok(())
}

/// 非 Windows 平台对 SCM 安装返回明确未支持提示。
#[cfg(not(windows))]
pub fn install_windows_service(config: &WindowsServiceConfig) -> Result<(), InfraError> {
    let _ = config.build_service_command_line()?;
    Err(InfraError::invalid_input(
        "platform",
        "当前平台非 Windows，不支持 SCM 服务安装（Linux 请使用 systemd + `--run-console`）",
    ))
}

/// 非 Windows 平台对 SCM 卸载返回明确未支持提示。
#[cfg(not(windows))]
pub fn uninstall_windows_service(service_name: &str) -> Result<(), InfraError> {
    validate_service_name(service_name)?;
    Err(InfraError::invalid_input(
        "platform",
        "当前平台非 Windows，不支持 SCM 服务卸载",
    ))
}

#[cfg(windows)]
pub(super) struct ScHandleGuard(pub(super) windows::Win32::System::Services::SC_HANDLE);

#[cfg(windows)]
impl Drop for ScHandleGuard {
    /// 离开作用域时安全关闭 SCM/Service 句柄。
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 句柄由 `OpenSCManagerW`/`CreateServiceW`/`OpenServiceW` 返回且仅关闭一次。
            let _ = unsafe { windows::Win32::System::Services::CloseServiceHandle(self.0) };
        }
    }
}

/// 将 Rust 字符串编码为以 NUL 结尾的 UTF-16 宽字符缓冲区。
#[cfg(windows)]
pub(super) fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
