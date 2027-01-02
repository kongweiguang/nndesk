//! Issue #89 诊断包增强回归测试：验证虚拟显示器操作错误摘要的脱敏、截断与导出 JSON 完整性。
//!
//! @author kongweiguang

use nndesk_desktop::viewer_session::redact_diagnostic_error;

#[test]
fn redact_diagnostic_error_masks_paths_tickets_and_tokens() {
    let raw = "挂载虚拟屏失败：path=C:\\Users\\alice\\AppData\\Local\\MttVDD\\log.txt \
               ticket=nnd1:secretTicketPayload123 auth=Bearer eyJhbGciOiJIUzI1NiJ9.abc \
               unix=/Users/bob/.config/nndesk linux=/home/charlie/vdd.log";
    let redacted = redact_diagnostic_error(raw);

    assert!(
        !redacted.contains("alice"),
        "Windows 用户名未脱敏：{redacted}"
    );
    assert!(!redacted.contains("bob"), "macOS 用户名未脱敏：{redacted}");
    assert!(
        !redacted.contains("charlie"),
        "Linux 用户名未脱敏：{redacted}"
    );
    assert!(
        !redacted.contains("secretTicketPayload123"),
        "协助票据未脱敏：{redacted}"
    );
    assert!(
        !redacted.contains("eyJhbGciOiJIUzI1NiJ9"),
        "Bearer 令牌未脱敏：{redacted}"
    );
    assert!(redacted.contains("挂载虚拟屏失败"));
    assert!(redacted.contains("<ticket>"));
    assert!(redacted.contains("Bearer <token>"));
    assert!(redacted.contains("\\Users\\<redacted>"));
    assert!(redacted.contains("/Users/<redacted>"));
    assert!(redacted.contains("/home/<redacted>"));
}

#[test]
fn redact_diagnostic_error_truncates_on_unicode_char_boundary() {
    let long_msg = "驱动返回错误：".to_owned() + &"错".repeat(400);
    let redacted = redact_diagnostic_error(&long_msg);
    assert!(redacted.ends_with('…'));
    assert!(redacted.chars().count() <= 301);
}
