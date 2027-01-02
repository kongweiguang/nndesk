//! 账号范围与设备来源持久化编码契约回归测试。
//!
//! @author kongweiguang

use nndesk_domain::{AccountScope, LocalDeviceProvenance};

/// 确认账号范围按服务器地址规范化，同时保留用户标识大小写。
#[test]
fn account_scope_normalizes_server_and_user_fields() {
    let scope = AccountScope::new("  HTTPS://Example.COM/path///  ", "  User-A  ");
    assert_eq!(scope.server_url, "https://example.com/path");
    assert_eq!(scope.user_id, "User-A");
}

/// 固定来源文本编码，防止数据库升级后设备来源含义漂移。
#[test]
fn local_device_provenance_round_trips_stable_values() {
    for (value, encoded) in [
        (LocalDeviceProvenance::ExplicitLocal, "local"),
        (LocalDeviceProvenance::AccountOnly, "account_only"),
    ] {
        assert_eq!(value.as_str(), encoded);
        assert_eq!(LocalDeviceProvenance::parse(encoded), Some(value));
    }
    assert_eq!(LocalDeviceProvenance::parse("legacy_unknown"), None);
    assert_eq!(LocalDeviceProvenance::parse("future_value"), None);
}
