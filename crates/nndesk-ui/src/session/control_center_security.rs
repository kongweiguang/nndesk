//! 控制中心「安全」分页：隐私防窥模式三段直选（关闭 / 隐私黑屏 / 关闭物理屏）、
//! 锁定远端键鼠、静音远端扬声器、断开后自动锁屏/恢复音量及快捷安全指令 `Ctrl+Alt+Del`。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, SharedString, assets::IconName, div, prelude::*, px};
use nndesk_domain::{AccessMode, PrivacyScreenMode};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center_kit::{
            AppleSwitchRowSpec, apple_action_button, apple_group_card, apple_section_header,
            apple_segment_item, apple_segmented_trough, apple_switch_row,
        },
        input_bridge::{LocalShortcutAction, format_local_shortcut},
    },
    theme::ThemeTokens,
};

pub use super::control_center_security_model::*;

/// 渲染控制中心「安全」分页：高频隐私三态一步直选，彻底消除飞出子菜单。
pub(crate) fn render_security_tab(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let privacy_cap = view.feature_capability(SessionFeature::PrivacyScreen);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let mute_cap = view.feature_capability(SessionFeature::HostMute);
    let lock_cap = view.feature_capability(SessionFeature::LockRemoteInput);
    let cad_cap = view.feature_capability(SessionFeature::CtrlAltDel);

    let control_ack = view.control_ack_snapshot();
    let privacy_pending = control_ack.pending_privacy_screen.is_some();
    let privacy_reconcile = control_ack.privacy_reconcile_required();
    let privacy_recovery_pending = control_ack.privacy_recovery_pending;
    let mute_pending = control_ack.pending_host_mute.is_some();
    // 恢复策略与静音共用同一控制通道且没有独立回执；静音请求在途时保守锁定恢复开关，避免竞态。
    let restore_pending = mute_pending;
    let lock_pending = control_ack.pending_remote_input_lock.is_some();
    let lock_reconcile = control_ack.input_lock_reconcile_required();
    let lock_recovery_pending = control_ack.input_lock_recovery_pending;
    let privacy_mode = control_ack.privacy_mode;
    let host_audio_gate = evaluate_host_audio_switch_gates_with_confirmation(
        view.is_streaming(),
        view.effective_access_mode() == AccessMode::FullControl,
        mute_cap.enabled,
        mute_pending,
        restore_pending,
        view.snapshot.remote_capabilities.is_some(),
    );

    let privacy_disabled = !privacy_cap.enabled || privacy_pending;
    let privacy_reason = if privacy_pending {
        crate::i18n::t("session.control_center.sec_privacy_pending_toast").to_owned()
    } else {
        privacy_cap.disabled_reason.clone().unwrap_or_else(|| {
            crate::i18n::t("session.control_center.sec_privacy_unsupported").to_owned()
        })
    };
    let privacy_status = if !privacy_cap.enabled {
        privacy_cap.badge_or_default()
    } else if privacy_pending {
        crate::i18n::t("session.control_center.sec_status_confirming")
    } else if privacy_recovery_pending {
        crate::i18n::t("session.control_center.sec_status_recovery_pending")
    } else if privacy_reconcile {
        crate::i18n::t("session.control_center.sec_status_reconcile")
    } else {
        match privacy_mode {
            PrivacyScreenMode::Off => crate::i18n::t("session.control_center.sec_status_off"),
            PrivacyScreenMode::BlackoutCurtain => {
                crate::i18n::t("session.control_center.sec_priv_curtain")
            }
            PrivacyScreenMode::MonitorPowerOff => {
                crate::i18n::t("session.control_center.sec_status_poweroff")
            }
        }
    };

    let mut privacy_trough = apple_segmented_trough(theme);
    for (id, label, mode) in [
        (
            "cc-sec-priv-off",
            crate::i18n::t("session.control_center.sec_priv_off"),
            PrivacyScreenMode::Off,
        ),
        (
            "cc-sec-priv-curtain",
            crate::i18n::t("session.control_center.sec_priv_curtain"),
            PrivacyScreenMode::BlackoutCurtain,
        ),
        (
            "cc-sec-priv-poweroff",
            crate::i18n::t("session.control_center.sec_priv_poweroff"),
            PrivacyScreenMode::MonitorPowerOff,
        ),
    ] {
        // 待对账或恢复未完成时仅保留「关闭」可点用于安全恢复，其余开启/切屏分段置灰并提示先恢复。
        let recovery_blocked =
            (privacy_reconcile || privacy_recovery_pending) && mode != PrivacyScreenMode::Off;
        let item_disabled = privacy_disabled || recovery_blocked;
        let reason = if recovery_blocked && !privacy_disabled {
            if privacy_recovery_pending {
                crate::i18n::t("session.control_center.sec_priv_blocked_recovery")
            } else {
                crate::i18n::t("session.control_center.sec_priv_blocked_reconcile")
            }
            .to_owned()
        } else {
            privacy_reason.clone()
        };
        privacy_trough = privacy_trough.child(apple_segment_item(
            id,
            label,
            privacy_mode == mode,
            item_disabled,
            theme,
            cx.listener(move |view, _, _, cx| {
                if item_disabled {
                    view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
                } else {
                    view.set_privacy_mode(mode, cx);
                }
            }),
        ));
    }

    let privacy_hint = format_privacy_recovery_hint(
        privacy_cap.enabled,
        privacy_pending,
        privacy_reconcile,
        privacy_recovery_pending,
    )
    .map(str::to_owned)
    .unwrap_or_else(|| {
        format_privacy_mode_hint(
            privacy_mode,
            view.snapshot.remote_os,
            vd_cap.enabled,
            privacy_cap.enabled,
            privacy_pending,
            privacy_cap.disabled_reason.as_deref(),
        )
    });

    let privacy_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.sec_privacy_header"),
            Some(SharedString::from(privacy_status)),
        ))
        .child(privacy_trough)
        .child(
            div()
                .px(px(2.0))
                .text_size(px(11.0))
                .line_height(px(15.0))
                .text_color(theme.muted)
                .child(privacy_hint),
        );

    let lock_reason = if lock_pending {
        crate::i18n::t("session.control_center.sec_lock_pending_toast").to_owned()
    } else {
        lock_cap
            .disabled_reason
            .clone()
            .unwrap_or_else(|| crate::i18n::t("session.actions.lock_input_unsupported").to_owned())
    };
    let mute_reason = if mute_pending {
        crate::i18n::t("session.control_center.sec_mute_pending_toast").to_owned()
    } else {
        host_audio_gate
            .disabled_reason
            .clone()
            .or_else(|| mute_cap.disabled_reason.clone())
            .unwrap_or_else(|| {
                crate::i18n::t("session.control_center.sec_mute_unsupported").to_owned()
            })
    };
    let mute_disabled_badge =
        if !view.is_streaming() || view.effective_access_mode() != AccessMode::FullControl {
            Some(crate::i18n::t("session.control_center.status_unavailable"))
        } else if !mute_cap.enabled {
            Some(mute_cap.badge_or_default())
        } else {
            None
        };
    let restore_disabled =
        restore_host_audio_switch_disabled(&host_audio_gate, control_ack.restore_host_audio);
    let restore_reason = host_audio_gate
        .restore_disabled_reason
        .clone()
        .or_else(|| host_audio_gate.disabled_reason.clone())
        .unwrap_or_else(|| crate::i18n::t("session.actions.restore_audio_unavailable").to_owned());
    let restore_disabled_badge = if !view.is_streaming() {
        Some(crate::i18n::t("session.control_center.badge_not_streaming"))
    } else if view.effective_access_mode() != AccessMode::FullControl {
        Some(crate::i18n::t("session.control_center.badge_view_only"))
    } else if !mute_cap.enabled {
        Some(crate::i18n::t("session.capabilities.badge_unsupported"))
    } else if host_audio_gate.restore_disabled_reason.is_some() {
        Some(crate::i18n::t("session.control_center.badge_unconfirmed"))
    } else {
        None
    };
    let restore_subtitle = if restore_disabled {
        restore_reason.clone()
    } else {
        crate::i18n::t("session.control_center.sec_restore_audio_desc").to_owned()
    };

    let switches_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.sec_switches_header"),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-sec-lock-input",
                label: SharedString::from(crate::i18n::t("session.control_center.sec_lock_input")),
                subtitle: Some(SharedString::from(
                    format_control_center_input_lock_subtitle(
                        lock_pending,
                        lock_reconcile,
                        lock_recovery_pending,
                    ),
                )),
                checked: control_ack.remote_input_locked,
                disabled: !lock_cap.enabled || lock_pending,
                disabled_badge: (!lock_cap.enabled).then(|| lock_cap.badge_or_default()),
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_lock_remote_input(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, lock_reason.clone(), cx);
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-sec-host-mute",
                label: SharedString::from(crate::i18n::t("session.control_center.sec_host_mute")),
                subtitle: Some(SharedString::from(if mute_pending {
                    crate::i18n::t("session.control_center.waiting_remote_ack")
                } else {
                    crate::i18n::t("session.control_center.sec_host_mute_desc")
                })),
                checked: control_ack.host_muted,
                disabled: !host_audio_gate.mute_enabled,
                disabled_badge: mute_disabled_badge,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_host_muted(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, mute_reason.clone(), cx);
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-sec-autolock",
                label: SharedString::from(crate::i18n::t("session.control_center.sec_autolock")),
                subtitle: Some(SharedString::from(crate::i18n::t(
                    "session.control_center.sec_autolock_desc",
                ))),
                checked: view.lock_on_disconnect,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_lock_on_disconnect(*checked, cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-sec-restore-audio",
                label: SharedString::from(crate::i18n::t(
                    "session.control_center.sec_restore_audio",
                )),
                subtitle: Some(SharedString::from(restore_subtitle)),
                checked: control_ack.restore_host_audio,
                disabled: restore_disabled,
                disabled_badge: restore_disabled_badge,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_restore_host_audio(*checked, cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, restore_reason.clone(), cx);
            }))),
        ));

    let cad_sc = format_local_shortcut(LocalShortcutAction::SendCtrlAltDel);
    let cad_reason = cad_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| crate::i18n::t("session.actions.cad_unsupported").to_owned());
    let elevation_pending = view.uipi_elevation.is_pending();
    let elevation_gate = evaluate_remote_elevation_action_gate(
        view.is_streaming(),
        view.effective_access_mode() == AccessMode::FullControl,
        view.snapshot.remote_os,
        elevation_pending,
    );
    let elevation_enabled = elevation_gate.enabled;
    let elevation_reason = elevation_gate
        .localized_disabled_reason()
        .unwrap_or("")
        .to_owned();
    let elevation_label = if elevation_pending {
        crate::i18n::t("session.overlays.requesting_ellipsis")
    } else {
        crate::i18n::t("session.overlays.uipi_elevation_action")
    };
    let cad_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.sec_cad_header"),
            Some(SharedString::from(cad_sc)),
        ))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(apple_action_button(
                    "cc-sec-cad",
                    Some(IconName::Shield),
                    crate::i18n::t("session.control_center.sec_send_cad"),
                    false,
                    !cad_cap.enabled,
                    theme,
                    cx.listener(move |view, _, window, cx| {
                        if cad_cap.enabled {
                            view.send_ctrl_alt_del(Some(window), cx);
                        } else {
                            view.show_banner_with_tone(BannerTone::Info, cad_reason.clone(), cx);
                        }
                    }),
                ))
                .child(apple_action_button(
                    "cc-sec-request-elevation",
                    Some(IconName::Shield),
                    elevation_label,
                    false,
                    !elevation_enabled,
                    theme,
                    cx.listener(move |view, _, window, cx| {
                        if elevation_enabled {
                            view.close_control_center_with_focus(window, cx);
                            view.request_remote_input_elevation(window, cx);
                        } else {
                            view.show_banner_with_tone(
                                BannerTone::Info,
                                elevation_reason.clone(),
                                cx,
                            );
                        }
                    }),
                )),
        );

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(privacy_card)
        .child(switches_card)
        .child(cad_card)
        .into_any_element()
}
