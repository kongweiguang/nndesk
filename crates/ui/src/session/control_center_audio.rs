//! 控制中心「音频」分页：本地播放音量滑块 + 一键静音、远端声音开关、本地播放输出设备单选列表，
//! 以及虚拟麦克风直通 / 语音对讲互斥开关与本地麦克风输入设备列表。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, MouseButton, SharedString,
    assets::IconName,
    component::{Icon, slider::Slider, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center_kit::{
            AppleSwitchRowSpec, apple_group_card, apple_option_row, apple_section_header,
            apple_switch_row,
        },
    },
    theme::ThemeTokens,
};

/// 渲染控制中心「音频」分页。
pub(crate) fn render_audio_tab(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(render_playback_card(view, theme, cx))
        .child(render_voice_card(view, theme, cx))
        .into_any_element()
}

/// 渲染「本地播放音量与输出设备」分组卡片。
fn render_playback_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let audio_cap = view.feature_capability(SessionFeature::SystemAudio);
    let audio_enabled = view.snapshot.profile.audio_enabled;
    let vol_pct = (view.audio_volume * 100.0).round().clamp(0.0, 100.0) as u8;
    let muted = !audio_enabled || vol_pct == 0;
    let audio_reason = audio_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| crate::i18n::t("session.actions.system_audio_unsupported").to_owned());
    let mute_disabled_reason = audio_reason.clone();
    let mute_tip = SharedString::from(if !audio_cap.enabled {
        audio_reason.clone()
    } else if muted {
        crate::i18n::t("session.control_center.audio_unmute").to_owned()
    } else {
        crate::i18n::t("session.control_center.audio_mute_quick").to_owned()
    });

    let mut card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.audio_volume_header"),
            Some(SharedString::from(if !audio_cap.enabled {
                crate::i18n::t("session.control_center.status_unavailable").to_owned()
            } else if muted {
                crate::i18n::t("session.control_center.audio_muted").to_owned()
            } else {
                format!("{vol_pct}%")
            })),
        ))
        .child(
            div()
                .flex_shrink_0()
                .px(px(2.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .id("cc-audio-mute-quick")
                        .w(px(28.0))
                        .h(px(28.0))
                        .flex_shrink_0()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.surface)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(if !audio_cap.enabled {
                            theme.subtle
                        } else if muted {
                            theme.danger
                        } else {
                            theme.foreground
                        })
                        .when(audio_cap.enabled, |btn| {
                            btn.cursor_pointer().hover(move |s| s.bg(theme.hover))
                        })
                        .when(!audio_cap.enabled, |btn| {
                            btn.opacity(0.45).cursor_not_allowed()
                        })
                        .tooltip(move |w, cx| Tooltip::new(mute_tip.clone()).build(w, cx))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |view, _, window, cx| {
                            if audio_cap.enabled {
                                view.toggle_audio_mute_quick(Some(window), cx);
                            } else {
                                view.show_banner_with_tone(
                                    BannerTone::Info,
                                    mute_disabled_reason.clone(),
                                    cx,
                                );
                            }
                        }))
                        .child(
                            Icon::new(if !audio_cap.enabled || muted {
                                IconName::VolumeX
                            } else {
                                IconName::Volume2
                            })
                            .size(px(14.0)),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(!audio_cap.enabled, |el| el.opacity(0.45))
                        .child(Slider::new(&view.volume_slider).disabled(!audio_cap.enabled)),
                ),
        )
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-audio-remote-play",
                label: SharedString::from(crate::i18n::t(
                    "session.control_center.audio_play_remote",
                )),
                subtitle: None,
                checked: audio_enabled,
                disabled: !audio_cap.enabled,
                disabled_badge: (!audio_cap.enabled).then(|| audio_cap.badge_or_default()),
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_remote_audio_enabled(*checked, cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, audio_reason.clone(), cx);
            }))),
        ));

    let output_devices = &view.cached_audio_output_devices;
    if !output_devices.is_empty() {
        let selected_out = view
            .selected_output_device
            .as_deref()
            .filter(|s| !s.is_empty());
        card = card.child(
            div()
                .pt(px(4.0))
                .border_t_1()
                .border_color(theme.border)
                .child(apple_section_header(
                    theme,
                    crate::i18n::t("session.control_center.audio_output_devices"),
                    None,
                )),
        );
        for (idx, dev) in output_devices.iter().enumerate() {
            let is_default_item = dev.id.is_empty() || dev.id == "default";
            let checked = match selected_out {
                None => is_default_item || (idx == 0 && dev.is_default),
                Some(sel) => dev.id == sel,
            };
            let target_id = (!is_default_item).then(|| dev.id.clone());
            let dev_name = dev.name.clone();
            card = card.child(
                apple_option_row(
                    SharedString::from(format!("cc-audio-out-{idx}")),
                    theme,
                    dev.name.clone(),
                    None,
                    checked,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.select_audio_output_device(target_id.clone(), &dev_name, cx);
                })),
            );
        }
    }

    card.into_any_element()
}

/// 渲染「语音与麦克风」分组卡片（虚拟麦克风直通 / 语音对讲互斥开关 + 本地麦克风输入列表）。
fn render_voice_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let mic_cap = view.feature_capability(SessionFeature::MicPassthrough);
    let intercom_cap = view.feature_capability(SessionFeature::VoiceIntercom);
    let control_ack = view.control_ack_snapshot();
    let mic_pending = control_ack.pending_mic_passthrough.is_some();
    let intercom_pending = control_ack.pending_voice_intercom.is_some();
    let voice_busy = mic_pending || intercom_pending;

    let mic_allowed = mic_cap.enabled || control_ack.mic_passthrough_enabled;
    let intercom_allowed = intercom_cap.enabled || control_ack.voice_intercom_enabled;
    let mic_reason = mic_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| crate::i18n::t("session.actions.mic_missing_driver").to_owned());
    let intercom_reason = intercom_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| crate::i18n::t("session.actions.intercom_no_speaker").to_owned());

    let mic_toast = if voice_busy {
        crate::i18n::t("session.control_center.voice_waiting_ack").to_owned()
    } else {
        mic_reason
    };
    let intercom_toast = if voice_busy {
        crate::i18n::t("session.control_center.voice_waiting_ack").to_owned()
    } else {
        intercom_reason
    };

    let mut card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            crate::i18n::t("session.control_center.voice_header"),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-audio-mic-pass",
                label: SharedString::from(crate::i18n::t("session.control_center.mic_passthrough")),
                subtitle: Some(SharedString::from(if mic_pending {
                    crate::i18n::t("session.control_center.waiting_remote_ack")
                } else {
                    crate::i18n::t("session.control_center.mic_passthrough_desc")
                })),
                checked: control_ack.mic_passthrough_enabled,
                disabled: !mic_allowed || voice_busy,
                disabled_badge: (!mic_allowed).then(|| mic_cap.badge_or_default()),
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_mic_passthrough(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, mic_toast.clone(), cx);
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-audio-intercom",
                label: SharedString::from(crate::i18n::t("session.control_center.voice_intercom")),
                subtitle: Some(SharedString::from(if intercom_pending {
                    crate::i18n::t("session.control_center.waiting_remote_ack")
                } else {
                    crate::i18n::t("session.control_center.voice_intercom_desc")
                })),
                checked: control_ack.voice_intercom_enabled,
                disabled: !intercom_allowed || voice_busy,
                disabled_badge: (!intercom_allowed).then(|| intercom_cap.badge_or_default()),
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_voice_intercom(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, intercom_toast.clone(), cx);
            }))),
        ));

    let input_devices = &view.cached_audio_input_devices;
    if !input_devices.is_empty() {
        let selected_in = view
            .selected_input_device
            .as_deref()
            .filter(|s| !s.is_empty());
        card = card.child(
            div()
                .pt(px(4.0))
                .border_t_1()
                .border_color(theme.border)
                .child(apple_section_header(
                    theme,
                    crate::i18n::t("session.control_center.audio_input_devices"),
                    None,
                )),
        );
        for (idx, dev) in input_devices.iter().enumerate() {
            let is_default_item = dev.id.is_empty() || dev.id == "default";
            let checked = match selected_in {
                None => is_default_item || (idx == 0 && dev.is_default),
                Some(sel) => dev.id == sel,
            };
            let target_id = (!is_default_item).then(|| dev.id.clone());
            let dev_name = dev.name.clone();
            card = card.child(
                apple_option_row(
                    SharedString::from(format!("cc-audio-in-{idx}")),
                    theme,
                    dev.name.clone(),
                    None,
                    checked,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.select_audio_input_device(target_id.clone(), &dev_name, cx);
                })),
            );
        }
    }

    card.into_any_element()
}
