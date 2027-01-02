//! 远程会话连接失败覆盖层的分层可读文案、排障建议分类与诊断复制文本回归测试。
//!
//! @author kongweiguang

use nndesk_session_core::SessionTakeoverConflict;
use nndesk_ui::session::{
    build_failed_card_copy_text, build_failed_card_presentation, build_takeover_conflict_copy_text,
    build_takeover_conflict_presentation, classify_failed_card_guidance,
};

/// 回归测试：针对 Issue #2 旧版被控端透传的裸 `D3D11CreateDevice (0x887A0004)` 双重前缀报错，
/// 前端必须自动提炼清晰中文主因、给出针对性排查建议，并将干净的技术详情下沉至次级等宽行；
/// 而连接新版被控端（已格式化中文建议）时绝不再重复生成冗余等宽技术块。
#[test]
fn failed_card_presentation_refines_issue2_d3d11_unsupported_error() {
    let raw = "被控端媒体管线启动失败：媒体管线错误：D3D11CreateDevice 失败：The specified device interface or feature level is not supported on this system. (0x887A0004)";
    let model = build_failed_card_presentation(raw);

    assert!(model.summary.contains("不支持硬件桌面采集"));
    assert!(model.summary.contains("0x887A0004"));
    assert!(!model.summary.contains("媒体管线错误："));
    assert!(!model.summary.contains("The specified device"));

    let guidance = model.guidance.expect("必须提供针对 0x887A0004 的排查建议");
    assert!(guidance.contains("自动降级"));

    let detail = model
        .technical_detail
        .expect("旧版裸英文 COM 报错应保留精简技术详情供进阶排障");
    assert!(detail.starts_with("D3D11CreateDevice 失败"));
    assert!(!detail.contains("被控端媒体管线启动失败："));

    let friendly_new_host =
        "被控端图形环境或显卡驱动不支持硬件桌面采集（0x887A0004），请检查被控端显卡驱动后重试";
    let clean_model = build_failed_card_presentation(friendly_new_host);
    assert!(clean_model.summary.contains("0x887A0004"));
    assert!(clean_model.guidance.is_some());
    assert!(
        clean_model.technical_detail.is_none(),
        "新版被控端已润色的中文说明不得重复塞入等宽技术块：{clean_model:?}"
    );
}

/// 验证锁屏安全桌面（`0x80070005`）、无活跃显示器、UIPI 高权限与鉴权失败分类准确且文案清晰。
#[test]
fn failed_card_guidance_covers_lock_screen_headless_uipi_and_auth() {
    let lock = build_failed_card_presentation(
        "被控端媒体管线启动失败：媒体管线错误：DuplicateOutput 失败 (0x80070005)",
    );
    assert!(lock.summary.contains("拒绝访问"));
    assert!(lock.summary.contains("0x80070005"));
    assert!(lock.guidance.is_some_and(|g| g.contains("后台系统服务")));
    assert!(
        lock.technical_detail
            .as_deref()
            .is_some_and(|d| d.contains("DuplicateOutput"))
    );

    let friendly_lock = build_failed_card_presentation(
        "被控端屏幕采集被系统拒绝访问（0x80070005）：远端可能正处于息屏锁屏，请启用「后台系统服务」后重试",
    );
    assert!(
        friendly_lock.technical_detail.is_none(),
        "新版中文锁屏提示不应产生冗余等宽重复块"
    );

    assert!(
        classify_failed_card_guidance("被控端当前未检测到可用显示输出")
            .is_some_and(|g| g.contains("虚拟显示器"))
    );
    assert!(
        classify_failed_card_guidance("SendInput 被管理员高权限窗口 UIPI 拦截")
            .is_some_and(|g| g.contains("后台系统服务"))
    );
    assert!(
        classify_failed_card_guidance("鉴权失败：临时 PIN 验证码错误")
            .is_some_and(|g| g.contains("重新输入临时验证码或无人值守密码"))
    );
}

/// 验证新版与旧版「未启用所选鉴权方式」错误都给出可执行中文引导，且主文案不泄漏枚举名。
#[test]
fn unavailable_auth_method_guidance_is_actionable_and_localized() {
    let trusted = build_failed_card_presentation("被控端未启用所选鉴权方式：受信任设备免密接入");
    assert!(
        trusted.guidance.is_some_and(|guidance| {
            guidance.contains("尚未将本机列入受信任设备")
                && guidance.contains("退出返回主控台")
                && guidance.contains("临时验证码或无人值守密码")
        }),
        "受信任设备分支必须告诉用户如何改用外部凭据：{trusted:?}"
    );

    let legacy = build_failed_card_presentation(
        "被控端未启用所选鉴权方式：TrustedPeerKey（旧版 TemporaryPin / UnattendedPassword）",
    );
    assert!(!legacy.summary.contains("TrustedPeerKey"));
    assert!(!legacy.summary.contains("TemporaryPin"));
    assert!(!legacy.summary.contains("UnattendedPassword"));
    assert!(legacy.summary.contains("受信任设备免密接入"));
    assert!(legacy.summary.contains("临时验证码"));
    assert!(legacy.summary.contains("无人值守密码"));
    assert!(
        legacy
            .guidance
            .is_some_and(|guidance| guidance.contains("受信任设备")),
        "旧版枚举文本也必须进入受信任设备专属引导：{legacy:?}"
    );

    for marker_only in ["受信任设备免密接入", "TrustedPeerKey"] {
        assert!(
            classify_failed_card_guidance(marker_only)
                .is_some_and(|guidance| guidance.contains("退出返回主控台")),
            "即使旧版只保留标记也必须给出可操作引导：{marker_only}"
        );
    }

    let other = build_failed_card_presentation("被控端未启用所选鉴权方式：临时验证码");
    assert!(
        other.guidance.is_some_and(|guidance| {
            guidance.contains("确认对端启用的是临时验证码还是无人值守密码")
                && !guidance.contains("尚未将本机列入受信任设备")
        }),
        "其他未启用方式不得误报为信任关系问题：{other:?}"
    );
}

/// 验证一键复制诊断文本包含状态、目标主机与剥离冗余前缀后的完整错误详情。
#[test]
fn failed_card_copy_text_is_structured_and_clean() {
    let copied = build_failed_card_copy_text(
        "连接失败",
        "OFFICE-PC",
        "被控端媒体管线启动失败：媒体管线错误：D3D11CreateDevice 失败 (0x887A0004)",
    );
    assert!(copied.contains("状态：连接失败"));
    assert!(copied.contains("目标主机：OFFICE-PC"));
    assert!(copied.contains("详情：D3D11CreateDevice 失败 (0x887A0004)"));
    assert!(!copied.contains("媒体管线错误："));
}

/// 回归测试（Issue #74 二期）：结构化接管冲突在允许与禁止接管时均生成准确分层文案与引导。
#[test]
fn takeover_conflict_presentation_distinguishes_allowed_and_denied_states() {
    let allowed = build_takeover_conflict_presentation(&SessionTakeoverConflict {
        holder_name: "Office-PC".to_owned(),
        takeover_allowed: true,
        reason: "SessionConflict { active_kind: Desktop }".to_owned(),
    });
    assert!(allowed.summary.contains("Office-PC"));
    assert!(allowed.summary.contains("接管"));
    assert!(
        allowed
            .guidance
            .is_some_and(|g| g.contains("优雅断开原设备") && g.contains("独占虚拟屏"))
    );
    assert!(allowed.technical_detail.is_none());

    let allowed_unknown = build_takeover_conflict_presentation(&SessionTakeoverConflict {
        holder_name: "   ".to_owned(),
        takeover_allowed: true,
        reason: "SessionConflict { active_kind: Desktop }".to_owned(),
    });
    assert!(allowed_unknown.summary.contains("另一台同账号设备"));
    assert!(allowed_unknown.guidance.is_some());

    let denied_named = build_takeover_conflict_presentation(&SessionTakeoverConflict {
        holder_name: "Guest-Laptop".to_owned(),
        takeover_allowed: false,
        reason: "当前占用交互桌面的会话不属于同账号受信任设备，禁止抢占".to_owned(),
    });
    assert!(denied_named.summary.contains("Guest-Laptop"));
    assert!(denied_named.summary.contains("不允许接管"));
    assert!(
        denied_named
            .summary
            .contains("不属于同账号受信任设备，禁止抢占"),
        "禁止接管时应保留被控端返回的可读策略原因：{denied_named:?}"
    );
    assert!(denied_named.guidance.is_none());

    let denied_raw_conflict = build_takeover_conflict_presentation(&SessionTakeoverConflict {
        holder_name: "Other-PC".to_owned(),
        takeover_allowed: false,
        reason: "SessionConflict { active_kind: Desktop }".to_owned(),
    });
    assert!(denied_raw_conflict.summary.contains("Other-PC"));
    assert!(!denied_raw_conflict.summary.contains("SessionConflict"));

    let denied_unnamed = build_takeover_conflict_presentation(&SessionTakeoverConflict {
        holder_name: String::new(),
        takeover_allowed: false,
        reason: "被控端未开启同账号接管或当前设备非同账号受信任设备，禁止接管".to_owned(),
    });
    assert!(denied_unnamed.summary.contains("禁止接管"));

    let denied_unnamed_raw_conflict =
        build_takeover_conflict_presentation(&SessionTakeoverConflict {
            holder_name: String::new(),
            takeover_allowed: false,
            reason: "SessionConflict { active_kind: Desktop }".to_owned(),
        });
    assert_eq!(
        denied_unnamed_raw_conflict.summary,
        "当前会话已被其他设备占用，策略不允许接管。"
    );
    assert!(
        !denied_unnamed_raw_conflict
            .summary
            .contains("SessionConflict")
    );

    let denied_unnamed_empty = build_takeover_conflict_presentation(&SessionTakeoverConflict {
        holder_name: "  ".to_owned(),
        takeover_allowed: false,
        reason: "   ".to_owned(),
    });
    assert_eq!(
        denied_unnamed_empty.summary,
        "当前会话已被其他设备占用，策略不允许接管。"
    );
    assert!(
        classify_failed_card_guidance("当前会话不允许同账号接管").is_none(),
        "普通禁止接管策略提示不得误命中被顶替旧端的停止自动重连引导"
    );
}

/// 回归测试（Issue #74 收尾）：接管冲突卡片的复制详情在允许与禁止接管下均包含占用设备名与可读主文，
/// 绝不向用户泄漏裸 `SessionConflict` 变体，且仅在 `raw_reason` 提供额外不重复可读诊断时追加。
#[test]
fn takeover_conflict_copy_text_contains_holder_and_readable_summary() {
    let allowed_copy = build_takeover_conflict_copy_text(
        "会话已被其他设备占用",
        "HOME-PC",
        &SessionTakeoverConflict {
            holder_name: "Office-PC".to_owned(),
            takeover_allowed: true,
            reason: "SessionConflict { active_kind: Desktop }".to_owned(),
        },
        "操作冲突：SessionConflict { active_kind: Desktop }",
    );
    assert!(allowed_copy.contains("状态：会话已被其他设备占用"));
    assert!(allowed_copy.contains("目标主机：HOME-PC"));
    assert!(allowed_copy.contains("Office-PC"));
    assert!(allowed_copy.contains("是否接管当前远控会话"));
    assert!(!allowed_copy.contains("SessionConflict"));

    let denied_copy = build_takeover_conflict_copy_text(
        "会话已被其他设备占用",
        "HOME-PC",
        &SessionTakeoverConflict {
            holder_name: "Guest-Laptop".to_owned(),
            takeover_allowed: false,
            reason: "被控端已关闭同账号会话接管".to_owned(),
        },
        "权限不足：仅同账号受信任设备可接管",
    );
    assert!(denied_copy.contains("状态：会话已被其他设备占用"));
    assert!(denied_copy.contains("目标主机：HOME-PC"));
    assert!(denied_copy.contains("Guest-Laptop"));
    assert!(denied_copy.contains("不允许接管"));
    assert!(denied_copy.contains("被控端已关闭同账号会话接管"));
    assert!(denied_copy.contains("权限不足：仅同账号受信任设备可接管"));
    assert!(!denied_copy.contains("SessionConflict"));

    let denied_duplicate_copy = build_takeover_conflict_copy_text(
        "会话已被其他设备占用",
        "HOME-PC",
        &SessionTakeoverConflict {
            holder_name: "Guest-Laptop".to_owned(),
            takeover_allowed: false,
            reason: "被控端已关闭同账号会话接管".to_owned(),
        },
        "权限受限：被控端已关闭同账号会话接管",
    );
    assert_eq!(
        denied_duplicate_copy
            .matches("被控端已关闭同账号会话接管")
            .count(),
        1,
        "应用层封装前缀后的重复原因不得再次拼接：{denied_duplicate_copy}"
    );
    assert!(!denied_duplicate_copy.contains("权限受限："));

    let denied_empty_raw_copy = build_takeover_conflict_copy_text(
        "会话已被其他设备占用",
        "HOME-PC",
        &SessionTakeoverConflict {
            holder_name: "Guest-Laptop".to_owned(),
            takeover_allowed: false,
            reason: "被控端已关闭同账号会话接管".to_owned(),
        },
        "   ",
    );
    assert!(denied_empty_raw_copy.contains("Guest-Laptop"));
    assert!(!denied_empty_raw_copy.ends_with('\n'));

    let denied_raw_copy = build_takeover_conflict_copy_text(
        "会话已被其他设备占用",
        "HOME-PC",
        &SessionTakeoverConflict {
            holder_name: String::new(),
            takeover_allowed: false,
            reason: "SessionConflict { active_kind: Desktop }".to_owned(),
        },
        "资源冲突：SessionConflict { active_kind: Desktop }",
    );
    assert!(denied_raw_copy.contains("当前会话已被其他设备占用，策略不允许接管。"));
    assert!(!denied_raw_copy.contains("SessionConflict"));
}

/// 回归测试（Issue #74 二期）：被同账号另一台设备接管断开后，失败覆盖层给出“已停止自动重连”引导。
#[test]
fn taken_over_disconnect_reason_surfaces_auto_reconnect_suppressed_guidance() {
    let model = build_failed_card_presentation("会话已被您的另一台设备（My-Phone）接管");
    assert!(model.summary.contains("My-Phone"));
    assert!(
        model
            .guidance
            .is_some_and(|g| g.contains("已停止自动重连") && g.contains("重试连接")),
        "被接管提示必须说明已停止自动重连并告知可手动取回控制权：{model:?}"
    );
}

/// 回归测试（Wave 4A UX-1 / UX-2 / UX-5 / UX-7）：
/// - `PromptPeerPassword` 在渲染帧内不被误清空凭据与错误；
/// - 会话根 `Enter` 守卫焦点并在允许接管时触发 `trigger_takeover_from_overlay`；
/// - 英文认证/接管/UIPI/编码回退原因与中文分类一致。
#[test]
fn wave4a_ux_guards_and_english_classifiers_match_zh_behavior() {
    let console_render = include_str!("../../src/console/render.rs");
    assert!(
        console_render.contains("ConsoleModal::PromptPeerPassword"),
        "PromptPeerPassword 必须加入 should_clear_lan_credential 白名单"
    );

    let session_render = include_str!("../../src/session/render_view.rs");
    assert!(session_render.contains("view.focus_handle.is_focused(window)"));
    assert!(session_render.contains("view.trigger_takeover_from_overlay(cx)"));

    assert!(classify_failed_card_guidance("Authentication failed: invalid PIN").is_some());
    assert!(classify_failed_card_guidance("Wrong unattended password").is_some());
    assert!(classify_failed_card_guidance("Session was taken over by another device").is_some());
    assert!(classify_failed_card_guidance("Host foreground window is elevated (UIPI)").is_some());
    assert!(
        !nndesk_ui::session::uipi_elevation_model::is_passive_uipi_block_probe(
            &crate::support::fixtures::ack(
                nndesk_session_core::SystemControlKind::InputElevationRequired,
                false,
                Some("View-only sessions cannot request elevation"),
            )
        )
    );
    assert!(
        nndesk_ui::session::control_center_quality::collect_applicable_codec_adjustment_reasons(&[
            "Hardware codec unavailable, fell back to software encoder".to_owned()
        ])
        .len()
            == 1
    );
    assert!(
        nndesk_ui::session::control_center_quality::collect_applicable_codec_adjustment_reasons(&[
            "Automatically recovered".to_owned()
        ])
        .is_empty()
    );
}
