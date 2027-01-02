//! `nndesk-ui` 集成测试共享夹具构造函数：
//! 收拢重复的 `EndpointIdentity::parse`、`Device::new`、`Keystroke` 与 `SystemControlAck` 构造样板，
//! 确保测试文件聚焦不变量与业务断言而非机械字段拼装。
//!
//! @author kongweiguang

use chrono::Utc;
use nndesk_proto::{
    AccessMode, Device, DeviceOs, EndpointIdentity, PrivacyScreenMode, SessionGeneration,
    SessionId, SessionPhase, StreamProfile, TelemetrySnapshot,
};
use nndesk_session_core::{
    DisplayDescriptor, SystemControlKind, ViewerSessionSnapshot, ports::storage::AppSettings,
};
use nndesk_ui::TrackedSystemControlAck;
use nndesk_ui::bridge::{SessionCommandBridge, SystemControlAck};
use nndesk_ui::gpui_kit::{Keystroke, Modifiers};

use super::InMemoryUiBridge;

/// 仅实现必填方法的无操作 `SessionCommandBridge` 测试桩，供只需默认实现的测试直接复用。
pub struct NoopSessionBridge;

/// 按方法名生成 `SessionCommandBridge` 必填方法的无操作默认实现，
/// 让各测试桩仅显式编写自己关心的 1–3 个覆盖方法，消除 6 份重复样板。
#[macro_export]
macro_rules! stub_session_methods {
    (send_reliable_input) => {
        fn send_reliable_input(
            &self,
            _event: nndesk_session_core::ReliableInputEvent,
        ) -> Result<(), String> {
            Ok(())
        }
    };
    (send_mouse_move) => {
        fn send_mouse_move(&self, _d: u16, _x: u16, _y: u16) -> Result<(), String> {
            Ok(())
        }
    };
    (send_mouse_relative) => {
        fn send_mouse_relative(&self, _dx: i16, _dy: i16) -> Result<(), String> {
            Ok(())
        }
    };
    (release_all_modifiers) => {
        fn release_all_modifiers(&self) -> Result<(), String> {
            Ok(())
        }
    };
    (switch_display) => {
        fn switch_display(&self, _id: u16) -> Result<(), String> {
            Ok(())
        }
    };
    (request_virtual_display) => {
        fn request_virtual_display(
            &self,
            _spec: nndesk_session_core::ports::media::VirtualDisplaySpec,
        ) -> Result<(), String> {
            Ok(())
        }
    };
    (restore_physical_displays) => {
        fn restore_physical_displays(&self) -> Result<(), String> {
            Ok(())
        }
    };
    (update_profile) => {
        fn update_profile(&self, _profile: nndesk_proto::StreamProfile) -> Result<(), String> {
            Ok(())
        }
    };
    (request_idr) => {
        fn request_idr(&self, _reason: nndesk_session_core::IdrReason) -> Result<(), String> {
            Ok(())
        }
    };
    (set_privacy_screen) => {
        fn set_privacy_screen(&self, _enabled: bool) -> Result<(), String> {
            Ok(())
        }
    };
    (set_lock_remote_input) => {
        fn set_lock_remote_input(&self, _locked: bool) -> Result<(), String> {
            Ok(())
        }
    };
    (set_host_muted) => {
        fn set_host_muted(&self, _muted: bool) -> Result<(), String> {
            Ok(())
        }
    };
    (set_mic_passthrough) => {
        fn set_mic_passthrough(&self, _enabled: bool) -> Result<(), String> {
            Ok(())
        }
    };
    (set_always_on_top) => {
        fn set_always_on_top(&self, _enabled: bool) -> Result<(), String> {
            Ok(())
        }
    };
    (send_power_action) => {
        fn send_power_action(
            &self,
            _action: nndesk_session_core::RemotePowerAction,
        ) -> Result<(), String> {
            Ok(())
        }
    };
    (capture_screenshot) => {
        fn capture_screenshot(&self) -> Result<String, String> {
            Ok(String::new())
        }
    };
    (export_diagnostics) => {
        fn export_diagnostics(&self) -> Result<String, String> {
            Ok(String::new())
        }
    };
    (upload_dropped_files) => {
        fn upload_dropped_files(&self, _paths: Vec<String>) -> Result<(), String> {
            Ok(())
        }
    };
    (open_file_transfer) => {
        fn open_file_transfer(&self) -> Result<(), String> {
            Ok(())
        }
    };
    (open_port_forward) => {
        fn open_port_forward(&self) -> Result<(), String> {
            Ok(())
        }
    };
    (reconnect) => {
        fn reconnect(&self) -> Result<(), String> {
            Ok(())
        }
    };
    (disconnect) => {
        fn disconnect(&self, _reason: &str) -> Result<(), String> {
            Ok(())
        }
    };
    ($($name:ident),+ $(,)?) => {
        $( $crate::stub_session_methods!($name); )+
    };
}

impl SessionCommandBridge for NoopSessionBridge {
    crate::stub_session_methods!(
        send_reliable_input,
        send_mouse_move,
        send_mouse_relative,
        release_all_modifiers,
        switch_display,
        request_virtual_display,
        restore_physical_displays,
        update_profile,
        request_idr,
        set_privacy_screen,
        set_lock_remote_input,
        set_host_muted,
        set_mic_passthrough,
        set_always_on_top,
        send_power_action,
        capture_screenshot,
        export_diagnostics,
        upload_dropped_files,
        open_file_transfer,
        open_port_forward,
        reconnect,
        disconnect,
    );
}

/// 构造最小推流态 `ViewerSessionSnapshot` 测试夹具。
pub fn streaming_snapshot(remote_os: Option<DeviceOs>) -> ViewerSessionSnapshot {
    ViewerSessionSnapshot {
        session_id: SessionId::new(),
        generation: SessionGeneration(1),
        phase: SessionPhase::Streaming,
        target_endpoint: ep("b87e34129900aabbccddfaae"),
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::default(),
        negotiated: None,
        negotiation_revision: 0,
        local_supports_hevc: true,
        local_supports_yuv444: false,
        local_supports_hdr10: false,
        displays: Vec::new(),
        active_display_id: Some(0),
        subscribed_displays: Vec::new(),
        force_relay: false,
        remote_os,
        remote_host_name: None,
        remote_capabilities: None,
        remote_video_capabilities: None,
        telemetry: TelemetrySnapshot::default(),
        last_error: None,
    }
}

/// 构造测试用显示器描述符。
pub fn display(
    id: u16,
    name: &str,
    width: u32,
    height: u32,
    is_primary: bool,
    is_virtual: bool,
) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: name.to_owned(),
        width,
        height,
        is_primary,
        is_virtual,
        ..DisplayDescriptor::default()
    }
}

/// 构造带序号系统控制回执夹具。
pub fn tracked_ack(
    action: SystemControlKind,
    request_seq: u64,
    accepted: bool,
    effective_privacy_mode: PrivacyScreenMode,
    input_locked: bool,
    recovery_pending: bool,
    detail: Option<&str>,
) -> TrackedSystemControlAck {
    TrackedSystemControlAck {
        action,
        request_seq,
        accepted,
        effective_privacy_mode,
        input_locked,
        recovery_pending,
        detail: detail.map(str::to_owned),
    }
}

/// 解析静态合法节点标识（仅限确定性测试夹具使用）。
#[allow(clippy::expect_used)]
pub fn ep(raw: &str) -> EndpointIdentity {
    EndpointIdentity::parse(raw).expect("valid test endpoint id")
}

/// 构造默认 Windows 在线测试设备。
#[allow(clippy::expect_used)]
pub fn make_device(name: &str, endpoint: &str) -> Device {
    Device::new(name, ep(endpoint), DeviceOs::Windows, Utc::now()).expect("valid test device")
}

/// 构造带单台设备与默认设置的内存桥接夹具。
pub fn make_bridge_with_device(
    local_ep: &str,
    device_name: &str,
    device_ep: &str,
) -> (InMemoryUiBridge, Device) {
    let device = make_device(device_name, device_ep);
    let bridge = InMemoryUiBridge::new(
        ep(local_ep),
        vec![device.clone()],
        Vec::new(),
        AppSettings::default(),
    );
    (bridge, device)
}

use std::sync::{Mutex, MutexGuard};

/// 串行化会切换进程级全局 `i18n::set_locale` 的测试，消除 `tests/it` 同进程并发下的语言竞态。
static LOCALE_TEST_LOCK: Mutex<()> = Mutex::new(());

/// 获取全局语言测试互斥守卫（对中毒锁容错恢复，避免单个失败级联污染后续测试）。
pub fn lock_global_locale() -> MutexGuard<'static, ()> {
    LOCALE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 构造无修饰键或指定修饰键的 `Keystroke` 夹具。
pub fn keystroke(key: &str, modifiers: Modifiers) -> Keystroke {
    Keystroke {
        modifiers,
        key: key.to_owned(),
        key_char: None,
    }
}

/// 构造系统控制回执夹具。
pub fn ack(action: SystemControlKind, accepted: bool, detail: Option<&str>) -> SystemControlAck {
    SystemControlAck {
        action,
        accepted,
        detail: detail.map(str::to_owned),
    }
}
