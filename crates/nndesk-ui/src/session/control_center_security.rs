//! 控制中心`安全`二级子菜单与`被控端防窥模式 ›`三级飞出面板。
//!
//! 1:1 复刻 UU 远程：
//! - `远程结束后，被控端自动锁屏`
//! - `被控端静音运行`（附说明“开启后会将被控端设置为静音，控制端仍能播放被控端声音”）
//! - `远程结束后，恢复被控端声音设置`
//! - `被控端防窥模式 ›`
//! - `发送 Ctrl+Alt+Del` / `锁定远端键鼠`
//!
//! @author kongweiguang

use gpui_kit::{Context, Div, MouseButton, SharedString, prelude::*};
use nndesk_domain::PrivacyScreenMode;

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center::ControlCenterFlyout,
        input_bridge::{LocalShortcutAction, format_local_shortcut},
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            PopupSwitchRowSpec, popup_divider, popup_switch_row, submenu_cascade_row,
            submenu_group_title, submenu_option_row, submenu_option_row_disabled,
        },
    },
};

/// 渲染控制中心`安全`二级子菜单内容。
pub(crate) fn render_security_submenu(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let privacy_cap = view.feature_capability(SessionFeature::PrivacyScreen);
    let mute_cap = view.feature_capability(SessionFeature::HostMute);
    let lock_cap = view.feature_capability(SessionFeature::LockRemoteInput);
    let cad_cap = view.feature_capability(SessionFeature::CtrlAltDel);

    let privacy_pending = view.control_ack.pending_privacy_screen.is_some();
    let mute_pending = view.control_ack.pending_host_mute.is_some();
    let lock_pending = view.control_ack.pending_remote_input_lock.is_some();
    let privacy_mode = view.control_ack.privacy_mode;

    panel = panel
        .child(submenu_group_title(theme, "会话安全策略"))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-sec-autolock",
                label: SharedString::from("远程结束后，被控端自动锁屏"),
                subtitle: None,
                checked: view.lock_on_disconnect,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_lock_on_disconnect(*checked, cx);
            }),
            None,
        ));

    panel = if mute_cap.enabled {
        panel.child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-sec-host-mute",
                label: SharedString::from("被控端静音运行"),
                subtitle: Some(SharedString::from(if mute_pending {
                    "正在等待被控端确认…"
                } else {
                    "开启后会将被控端设置为静音，控制端仍能播放被控端声音"
                })),
                checked: view.control_ack.host_muted,
                disabled: mute_pending,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_host_muted(cx);
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, "正在等待被控端确认静音切换…", cx);
            }))),
        ))
    } else {
        let reason = mute_cap
            .disabled_reason
            .unwrap_or_else(|| "远端不支持静音外放".to_owned());
        panel.child(submenu_option_row_disabled(
            "sub-sec-host-mute",
            theme,
            "被控端静音运行",
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ))
    };

    panel = panel
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sub-sec-restore-audio",
                label: SharedString::from("远程结束后，恢复被控端声音设置"),
                subtitle: None,
                checked: view.control_ack.restore_host_audio,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_restore_host_audio(*checked, cx);
            }),
            None,
        ))
        .child(popup_divider(theme));

    if privacy_cap.enabled {
        let flyout_open = view.control_center.open_flyout == Some(ControlCenterFlyout::PrivacyMode);
        let summary = if privacy_pending {
            "确认中…"
        } else {
            match privacy_mode {
                PrivacyScreenMode::Off => "不开启",
                PrivacyScreenMode::BlackoutCurtain => "隐私屏保",
                PrivacyScreenMode::MonitorPowerOff => "关闭显示屏",
            }
        };
        panel = panel.child(
            submenu_cascade_row(
                "sub-sec-priv-cascade",
                theme,
                "被控端防窥模式",
                Some(SharedString::from(summary)),
                flyout_open,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                if *hovered
                    && view
                        .control_center
                        .set_open_flyout(Some(ControlCenterFlyout::PrivacyMode))
                {
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|view, _, _, cx| {
                view.control_center
                    .set_open_flyout(Some(ControlCenterFlyout::PrivacyMode));
                cx.notify();
            })),
        );
    } else {
        let reason = privacy_cap
            .disabled_reason
            .unwrap_or_else(|| "远端不支持防窥模式".to_owned());
        panel = panel.child(submenu_option_row_disabled(
            "sub-sec-priv-disabled",
            theme,
            "被控端防窥模式",
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ));
    }

    panel = panel.child(popup_divider(theme));

    let cad_label = format!(
        "发送 Ctrl+Alt+Del ({})",
        format_local_shortcut(LocalShortcutAction::SendCtrlAltDel)
    );
    panel = if cad_cap.enabled {
        panel.child(
            submenu_option_row("sub-sec-cad", theme, cad_label, false, false)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.send_ctrl_alt_del(Some(window), cx);
                })),
        )
    } else {
        let reason = cad_cap
            .disabled_reason
            .unwrap_or_else(|| "远端不支持 Ctrl+Alt+Del".to_owned());
        panel.child(submenu_option_row_disabled(
            "sub-sec-cad",
            theme,
            "发送 Ctrl+Alt+Del",
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ))
    };

    if lock_cap.enabled {
        let lock_label = if lock_pending {
            "锁定远端键鼠（确认中…）"
        } else {
            "锁定远端键鼠"
        };
        panel.child(
            submenu_option_row(
                "sub-sec-lock-input",
                theme,
                lock_label,
                view.control_ack.remote_input_locked,
                false,
            )
            .when(lock_pending, |r| r.opacity(0.55).cursor_not_allowed())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |view, _, _, cx| {
                if lock_pending {
                    view.show_banner_with_tone(
                        BannerTone::Info,
                        "正在等待被控端确认键鼠锁定状态…",
                        cx,
                    );
                } else {
                    view.toggle_lock_remote_input(cx);
                }
            })),
        )
    } else {
        let reason = lock_cap
            .disabled_reason
            .unwrap_or_else(|| "远端不支持锁定键鼠".to_owned());
        panel.child(submenu_option_row_disabled(
            "sub-sec-lock-input",
            theme,
            "锁定远端键鼠",
            reason.clone(),
            cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }),
        ))
    }
}

/// 渲染`被控端防窥模式 ›`三级飞出面板（`不开启 / 隐私屏保 / 关闭显示屏`）。
pub(crate) fn render_privacy_flyout(
    mut panel: Div,
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Div {
    let privacy_pending = view.control_ack.pending_privacy_screen.is_some();
    let privacy_mode = view.control_ack.privacy_mode;
    let options = [
        ("flyout-priv-off", "不开启", PrivacyScreenMode::Off),
        (
            "flyout-priv-curtain",
            "隐私屏保",
            PrivacyScreenMode::BlackoutCurtain,
        ),
        (
            "flyout-priv-poweroff",
            "关闭显示屏",
            PrivacyScreenMode::MonitorPowerOff,
        ),
    ];

    panel = panel.child(submenu_group_title(
        theme,
        if privacy_pending {
            "防窥方式（确认中…）"
        } else {
            "防窥方式"
        },
    ));
    for (id, label, mode) in options {
        panel = panel.child(
            submenu_option_row(id, theme, label, privacy_mode == mode, false)
                .when(privacy_pending, |r| r.opacity(0.55).cursor_not_allowed())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    if privacy_pending {
                        view.show_banner_with_tone(
                            BannerTone::Info,
                            "正在等待被控端确认防窥切换…",
                            cx,
                        );
                    } else {
                        view.set_privacy_mode(mode, cx);
                    }
                })),
        );
    }
    panel
}
