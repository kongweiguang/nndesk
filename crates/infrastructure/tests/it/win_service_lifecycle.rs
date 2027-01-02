//! Windows 系统服务数据根目录解析、运行态分类与受控 UAC 运维白名单参数回归测试。
//!
//! @author kongweiguang

use std::path::PathBuf;

use nndesk_infrastructure::{
    DataDirLayout, DriverSetupAction, HOST_INSTALL_SERVICE_ARG, HOST_UNINSTALL_SERVICE_ARG,
    HostServiceRuntimeState, NNDESK_SERVICE_NAME, query_windows_service_status,
};

/// 验证 Windows 系统服务默认根目录优先尊重 `NNDESK_CONFIG_ROOT`，否则稳定落于 `%ProgramData%\nnDesk\host`。
#[test]
fn windows_service_default_root_respects_override_and_program_data() {
    let custom = DataDirLayout::resolve_windows_service_with_inputs(
        Some("D:\\Isolated\\Host"),
        Some("C:\\ProgramData"),
    )
    .expect("显式覆盖根目录应解析成功");
    assert_eq!(custom.root(), PathBuf::from("D:\\Isolated\\Host").as_path());

    let default_pd =
        DataDirLayout::resolve_windows_service_with_inputs(None, Some("E:\\ProgramData"))
            .expect("ProgramData 默认根目录应解析成功");
    assert_eq!(
        default_pd.root(),
        PathBuf::from("E:\\ProgramData").join("nnDesk").join("host")
    );

    let fallback = DataDirLayout::resolve_windows_service_with_inputs(Some("  "), None)
        .expect("空白覆盖与缺失 ProgramData 应回退 C:\\ProgramData");
    assert_eq!(
        fallback.root(),
        PathBuf::from(r"C:\ProgramData").join("nnDesk").join("host")
    );
}

/// 验证系统服务启停参数严格收敛于固定白名单，且只读状态判定语义准确。
#[test]
fn host_service_admin_actions_and_state_classification_are_strict() {
    assert_eq!(
        DriverSetupAction::InstallHostService.cli_arg(),
        HOST_INSTALL_SERVICE_ARG
    );
    assert_eq!(
        DriverSetupAction::UninstallHostService.cli_arg(),
        HOST_UNINSTALL_SERVICE_ARG
    );
    assert!(HostServiceRuntimeState::Running.is_active_or_starting());
    assert!(HostServiceRuntimeState::StartPending.is_active_or_starting());
    assert!(!HostServiceRuntimeState::Stopped.is_active_or_starting());
    assert!(!HostServiceRuntimeState::NotInstalled.is_active_or_starting());
    assert!(!HostServiceRuntimeState::StopPending.is_active_or_starting());
    assert!(!HostServiceRuntimeState::Unsupported.is_active_or_starting());

    // 只读查询不应触发任何 UAC 或修改动作，在 Windows 与非 Windows 均应合法返回状态。
    let queried = query_windows_service_status(NNDESK_SERVICE_NAME)
        .expect("只读查询服务状态在当前平台应成功返回");
    #[cfg(not(windows))]
    assert_eq!(queried, HostServiceRuntimeState::Unsupported);
    #[cfg(windows)]
    let _ = queried;
}
