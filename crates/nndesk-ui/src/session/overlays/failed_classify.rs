//! 连接失败与接管冲突卡片的纯分类及分层文案模型（兼容中英文）。
//!
//! 拆离自 `session/overlays/failed.rs` 以保持单文件 `<= 500` 行高内聚，零 GPUI 依赖。
//!
//! @author kongweiguang

use nndesk_session_core::{
    SessionTakeoverConflict, is_graphics_capture_unsupported_reason,
    is_windows_access_denied_reason, strip_redundant_media_error_prefix,
};

/// 连接失败卡片的分层展示数据模型（零 GPUI 渲染依赖，便于独立单测校验文案与归类）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FailedCardPresentation {
    /// 面向用户的简明中文主因，剥离嵌套错误前缀与裸英文 COM 异常。
    pub summary: String,
    /// 可选的针对性排查建议，以柔和次级提示块展示。
    pub guidance: Option<&'static str>,
    /// 当原始错误包含底层技术细节（如 Win32 HRESULT / 英文 API 报错）时保留精简等宽诊断行。
    pub technical_detail: Option<String>,
}

/// 判断断开原因是否属于同账号其他设备主动接管（中英文均识别）。
pub fn is_taken_over_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    reason.contains("已被您的另一台设备")
        || (reason.contains("会话") && reason.contains("已被") && reason.contains("接管"))
        || lower.contains("taken over")
        || lower.contains("another device") && lower.contains("control")
}

/// 判断失败原因是否属于认证/凭据错误（中英文均识别），决定是否在失败卡片内嵌 PIN/密码重输框。
pub fn is_auth_failed_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    reason.contains("鉴权")
        || reason.contains("密码")
        || reason.contains("验证码")
        || reason.contains("认证失败")
        || reason.contains("受信任设备免密接入")
        || reason.contains("未启用所选鉴权方式")
        || reason.contains("TrustedPeerKey")
        || reason.contains("TemporaryPin")
        || reason.contains("UnattendedPassword")
        || lower.contains("authfailed")
        || lower.contains("auth failed")
        || lower.contains("authentication")
        || lower.contains("password")
        || lower.contains("pin")
        || lower.contains("credential")
        || lower.contains("verification code")
}

/// 根据失败/中断原因区分锁屏安全桌面、图形采集不支持、无活跃显示器、UIPI 高权限窗口与鉴权错误（兼容中英文）。
pub fn classify_failed_card_guidance(reason: &str) -> Option<&'static str> {
    let lower = reason.to_ascii_lowercase();
    if is_windows_access_denied_reason(reason)
        || reason.contains("锁屏")
        || lower.contains("lock screen")
        || lower.contains("secure desktop")
    {
        return Some(crate::i18n::t(
            "session.overlays.failed_guide_access_denied",
        ));
    }
    if is_graphics_capture_unsupported_reason(reason) {
        return Some(crate::i18n::t(
            "session.overlays.failed_guide_graphics_unsupported",
        ));
    }
    if reason.contains("未检测到任何活跃的桌面")
        || reason.contains("无可用活跃 DXGI 显示输出")
        || reason.contains("未检测到可用显示输出")
        || lower.contains("no active display")
        || lower.contains("no display output")
    {
        return Some(crate::i18n::t("session.overlays.failed_guide_no_display"));
    }
    if lower.contains("uipi")
        || lower.contains("sendinput")
        || reason.contains("高权限窗口")
        || reason.contains("管理员")
        || lower.contains("elevated")
        || lower.contains("administrator")
    {
        return Some(crate::i18n::t("session.overlays.failed_guide_uipi"));
    }
    if is_taken_over_reason(reason) {
        return Some(crate::i18n::t("session.overlays.failed_guide_taken_over"));
    }
    if reason.contains("受信任设备免密接入")
        || reason.contains("TrustedPeerKey")
        || lower.contains("not trusted")
    {
        return Some(crate::i18n::t("session.overlays.failed_guide_trusted_peer"));
    }
    if reason.contains("未启用所选鉴权方式") || lower.contains("method disabled") {
        return Some(crate::i18n::t(
            "session.overlays.failed_guide_auth_method_disabled",
        ));
    }
    if is_auth_failed_reason(reason) {
        return Some(crate::i18n::t("session.overlays.failed_guide_auth_hint"));
    }
    None
}

/// 判断清理后的错误文本是否包含真正的底层技术异常（如 Win32 API 名或英文 COM 描述），
/// 仅在确实携带技术线索时才展示等宽诊断行，避免将新版被控端已润色的中文引导再重复展示一遍。
fn contains_raw_technical_detail(clean: &str) -> bool {
    let lower = clean.to_ascii_lowercase();
    lower.contains("d3d11createdevice")
        || lower.contains("duplicateoutput")
        || lower.contains("acquirenextframe")
        || lower.contains("createdxgifactory")
        || lower.contains("feature level")
        || lower.contains("not supported")
        || lower.contains("access is denied")
        || lower.contains("e_accessdenied")
        || lower.contains("dxgi_error_")
        || lower.contains("hresult")
}

/// 规范化旧版错误中的 Rust 鉴权枚举名，保证失败卡片主文案只展示稳定的中文业务术语。
///
/// 保留原始诊断复制文本不变，仅净化直接呈现给用户的 `summary`，避免旧被控端也导致界面泄漏。
fn localize_auth_method_enum_names(text: &str) -> String {
    text.replace(
        "TrustedPeerKey",
        crate::i18n::t("session.overlays.auth_trusted_peer_key"),
    )
    .replace(
        "TemporaryPin",
        crate::i18n::t("session.overlays.auth_temporary_pin"),
    )
    .replace(
        "UnattendedPassword",
        crate::i18n::t("session.overlays.auth_unattended_password"),
    )
}

/// 将底层会话错误文本提炼为分层展示模型：主文一句点明原因，引导只讲下一步，底层英文/API 异常退居等宽诊断行。
///
/// 设计取舍：
/// - 连接旧版被控端（回传裸 `D3D11CreateDevice 失败 ... 0x887A0004`）时，自动提炼清晰中文主因并将底层异常下沉；
/// - 连接新版被控端（已格式化为可读中文建议）时，不重复生成冗余等宽技术块，保持卡片极简无重复语义。
pub fn build_failed_card_presentation(reason: &str) -> FailedCardPresentation {
    let trimmed = reason.trim();
    let clean = strip_redundant_media_error_prefix(trimmed);
    let guidance = classify_failed_card_guidance(trimmed);

    if is_graphics_capture_unsupported_reason(trimmed) {
        let summary = crate::i18n::t("session.overlays.failed_summary_graphics").to_owned();
        let technical_detail = contains_raw_technical_detail(clean).then(|| clean.to_owned());
        return FailedCardPresentation {
            summary,
            guidance,
            technical_detail,
        };
    }

    if is_windows_access_denied_reason(trimmed) {
        let summary = crate::i18n::t("session.overlays.failed_summary_access_denied").to_owned();
        let technical_detail = contains_raw_technical_detail(clean).then(|| clean.to_owned());
        return FailedCardPresentation {
            summary,
            guidance,
            technical_detail,
        };
    }

    let localized_clean = localize_auth_method_enum_names(clean);
    let summary = if localized_clean.is_empty() {
        crate::i18n::t("session.overlays.failed_summary_default").to_owned()
    } else {
        localized_clean
    };
    FailedCardPresentation {
        summary,
        guidance,
        technical_detail: None,
    }
}

/// 将结构化 `SessionTakeoverConflict` 提炼为冲突卡片展示模型（零 GPUI 依赖，便于独立单测）。
///
/// 设计约束：禁止接管且未提供占用设备名时，仅在 `reason` 为可读业务文案时复用通用失败提炼；
/// 遇到空串或裸协议变体 `SessionConflict { ... }` 时回退到本地化拒绝兜底文案，绝不向用户泄漏内部结构。
pub fn build_takeover_conflict_presentation(
    conflict: &SessionTakeoverConflict,
) -> FailedCardPresentation {
    let holder = conflict.holder_name.trim();
    if conflict.takeover_allowed {
        let summary = if holder.is_empty() {
            crate::i18n::t("session.overlays.takeover_conflict_allowed_summary_unknown").to_owned()
        } else {
            crate::i18n::tf(
                "session.overlays.takeover_conflict_allowed_summary",
                &[("holder", holder)],
            )
        };
        return FailedCardPresentation {
            summary,
            guidance: Some(crate::i18n::t(
                "session.overlays.takeover_conflict_guidance",
            )),
            technical_detail: None,
        };
    }

    let clean_reason = conflict.reason.trim();
    let has_readable_reason = !clean_reason.is_empty() && !clean_reason.contains("SessionConflict");
    let summary = if !holder.is_empty() {
        let base = crate::i18n::tf(
            "session.overlays.takeover_conflict_denied_summary",
            &[("holder", holder)],
        );
        if has_readable_reason {
            format!("{base}\n{clean_reason}")
        } else {
            base
        }
    } else if has_readable_reason {
        build_failed_card_presentation(clean_reason).summary
    } else {
        crate::i18n::t("session.overlays.takeover_conflict_denied_summary_unknown").to_owned()
    };
    let guidance = classify_failed_card_guidance(&conflict.reason);
    FailedCardPresentation {
        summary,
        guidance,
        technical_detail: None,
    }
}

pub use crate::session::overlays_failed_copy::{
    build_failed_card_copy_text, build_takeover_conflict_copy_text,
};
