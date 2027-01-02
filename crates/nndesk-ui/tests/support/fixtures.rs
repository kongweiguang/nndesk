//! `nndesk-ui` 集成测试共享夹具构造函数：
//! 收拢重复的 `EndpointIdentity::parse`、`Device::new`、`Keystroke` 与 `SystemControlAck` 构造样板，
//! 确保测试文件聚焦不变量与业务断言而非机械字段拼装。
//!
//! @author kongweiguang

use chrono::Utc;
use nndesk_application::{SystemControlKind, ports::storage::AppSettings};
use nndesk_domain::{Device, DeviceOs, EndpointIdentity};
use nndesk_ui::bridge::SystemControlAck;
use nndesk_ui::gpui_kit::{Keystroke, Modifiers};

use super::InMemoryUiBridge;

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
