//! 非桌面目标 `UnsupportedHostPlatformAdapter` 回归测试：
//! 验证非桌面平台（或裁剪 `desktop` 特性时）不再误调 Windows 系统适配器或伪报支持能力，
//! 全部宿主控制与自启修改均显式返回 `InvalidState`（源自 `InfraError::Unsupported`），清理路径安全幂等。
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::{
        audio::AudioEndpointPort,
        system::{
            AutoStartPort, HostPowerControlPort, PermissionStatus, PlatformPermissionPort,
            RemotePowerAction, SleepInhibitPort,
        },
    },
};
use nndesk_infrastructure::UnsupportedHostPlatformAdapter;

#[test]
fn unsupported_host_platform_adapter_reports_honest_capabilities_and_fails_closed() {
    let adapter = UnsupportedHostPlatformAdapter::new();

    let caps = adapter.capabilities();
    assert!(!caps.supports_privacy_screen);
    assert!(!caps.supports_lock_input);
    assert!(!caps.supports_host_mute);
    assert!(!caps.supports_virtual_display);
    assert!(!caps.supports_ctrl_alt_del);
    assert!(!caps.supports_system_audio);
    assert!(!caps.supports_clipboard);
    assert!(!caps.supports_mic_passthrough);
    assert!(!caps.supports_display_mode_switch);
    assert!(!caps.supports_display_scale_switch);
    assert!(!caps.supports_quick_launch);
    assert!(!caps.supports_remote_terminal);
    assert!(!caps.missing_permissions.is_empty());

    assert!(matches!(
        adapter.execute_power_action(RemotePowerAction::LockScreen),
        Err(AppError::InvalidState(_))
    ));
    assert!(matches!(
        adapter.set_privacy_screen(true),
        Err(AppError::InvalidState(_))
    ));
    assert!(matches!(
        adapter.set_input_locked(true),
        Err(AppError::InvalidState(_))
    ));
    assert!(matches!(
        adapter.set_host_audio_muted(true),
        Err(AppError::InvalidState(_))
    ));
    assert!(adapter.restore_host_audio_state().is_ok());
    assert!(adapter.restore_display_settings().is_ok());

    assert!(!adapter.is_enabled().expect("query autostart"));
    assert!(matches!(
        adapter.set_enabled(true),
        Err(AppError::InvalidState(_))
    ));

    assert!(!adapter.is_inhibited());
    assert!(matches!(
        adapter.set_inhibited(true, "session active"),
        Err(AppError::InvalidState(_))
    ));
    assert!(adapter.set_inhibited(false, "session ended").is_ok());

    let perms = adapter.check_permissions();
    assert!(!perms.is_ready_for_host());
    assert_eq!(perms.screen_capture, PermissionStatus::Unsupported);
    assert_eq!(perms.input_injection, PermissionStatus::Unsupported);
    assert_eq!(perms.audio_capture, PermissionStatus::Unsupported);
    assert!(matches!(
        adapter.request_missing_permissions(),
        Err(AppError::InvalidState(_))
    ));

    assert!(adapter.list_output_devices().expect("outputs").is_empty());
    assert!(adapter.list_input_devices().expect("inputs").is_empty());
    assert!(matches!(
        adapter.activate_virtual_mic_as_default(None),
        Err(AppError::InvalidState(_))
    ));
    assert!(
        !adapter
            .restore_original_default_mic()
            .expect("restore mic is noop")
    );
}
