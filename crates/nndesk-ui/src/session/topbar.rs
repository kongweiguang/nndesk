//! 远程桌面会话窗口 `36px` 超薄多 Tab 顶栏：
//! - 左侧纯粹聚焦「设备与屏幕」：`[2B 图标]` → `[设备名]` → `[多屏页签簇 + [+][▾]]` → 拖动区；
//! - 右侧统一编排「遥测与状态 → 快捷操作 → 安全防护 → 控制中心 → 窗口控制」：
//!   `[信号格 + 计时器]` `[🔗 N / 观看模式]` `[还原(小窗)]` `[🎙]` `[🔊]` `[🛡 安全防护]` `[控制中心]` + 窗口三键；
//! - 520×340 紧凑小窗自动收紧右侧宽度预算（隐藏控制中心文字与冗余计时、紧凑排列图标），确保左侧页签与 `[+][▾]` 零裁切。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, SharedString, Window,
    anchored,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    deferred, div,
    prelude::*,
    px,
};
use nndesk_domain::AccessMode;

use crate::{
    session::{
        DEFERRED_PRIORITY_TOPBAR_POPOVER, RemoteSessionView, TopbarPopover,
        capabilities::SessionFeature,
        capture_policy::can_open_session_topbar_popovers,
        input_bridge::{LocalShortcutAction, current_local_os, format_local_shortcut},
        network_popover::{render_network_stats_popover, render_signal_indicator_trigger},
        security_popover::{render_security_popover, render_security_status_trigger},
        topbar_tabs::render_display_tabs_cluster,
    },
    theme::{
        ThemeTokens,
        ui_surface::{
            brand_mark, native_window_controls, session_topbar_budget, soft_tag,
            titlebar_separator, visible_window_control_count,
        },
    },
    window_drag::{TitlebarInteractiveExt, WindowDragRegion},
};

pub use crate::session::{
    topbar_popovers::{
        TopbarMicButtonState, TopbarMicClickAction, render_audio_toggle_button,
        render_display_picker_popover, render_mic_toggle_button, resolve_topbar_mic_button_state,
    },
    topbar_tabs::{
        ResolvedDisplayLabel, display_tab_label, effective_display_tabs,
        find_next_available_virtual_slot, format_display_tab_title, is_exclusive_virtual_display,
        reconcile_virtual_display_slots, resolve_display_labels,
    },
};

pub use super::topbar_layout::*;

/// 渲染 `36px` 超薄远程会话顶栏，让 95% 以上窗口面积留给远端画面：
/// 整条顶栏作为外层 `WindowDragRegion`，所有非按钮像素（含红绿灯避让区、页签间隙与右侧按钮间隙）可拖，
/// 可交互触发器与页签各自精确 `.occlude()`，避免邻接空白形成拖动死区。
pub fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let height = theme.metrics.session_topbar_height;
    let budget = session_topbar_budget(
        current_local_os(),
        f32::from(theme.metrics.window_control_width),
        visible_window_control_count(window),
    );
    let elapsed_text = view.formatted_elapsed();
    let active_pf_count = view.bridge.active_port_forward_count();
    let audio_enabled = view.snapshot.profile.audio_enabled && view.audio_volume > 0.0;
    let audio_cap = view.feature_capability(SessionFeature::SystemAudio);
    let control_ack = view.control_ack_snapshot();
    let mic_enabled = control_ack.mic_passthrough_enabled;
    let voice_intercom_enabled = control_ack.voice_intercom_enabled;
    let mic_pending = control_ack.pending_mic_passthrough.is_some()
        || control_ack.pending_voice_intercom.is_some();
    let mic_cap = view.feature_capability(SessionFeature::MicPassthrough);
    let intercom_cap = view.feature_capability(SessionFeature::VoiceIntercom);
    let mic_button_state = resolve_topbar_mic_button_state(
        mic_cap.enabled,
        mic_cap.disabled_reason.as_deref(),
        intercom_cap.enabled,
        intercom_cap.disabled_reason.as_deref(),
        mic_enabled,
        voice_intercom_enabled,
        mic_pending,
    );
    let popovers_allowed = can_open_session_topbar_popovers(view.snapshot.phase);
    let cc_open = popovers_allowed && view.control_center.open;
    // 仅真正的全窗阻断层（控制中心或模态弹框）禁用拖动；顶栏互斥弹层由按下回调收起。
    let overlay_blocked = view.control_center.open || view.has_modal_dialog();
    let popover_open = view.active_topbar_popover.is_some();
    let security_open =
        popovers_allowed && view.active_topbar_popover == Some(TopbarPopover::Security);
    let network_open =
        popovers_allowed && view.active_topbar_popover == Some(TopbarPopover::NetworkStats);
    let view_only = view.snapshot.access_mode == AccessMode::ViewOnly;
    let layout_policy = compute_topbar_layout_policy(
        f32::from(window.viewport_size().width),
        view.mini_window_mode,
    );
    let compact_bar = layout_policy.compact_bar;
    let brand_gap = if view.mini_window_mode {
        theme.metrics.gap_sm * (2.0 / 3.0)
    } else {
        theme.metrics.gap_sm
    };
    let btn_w = px(if compact_bar { 26.0 } else { 28.0 });
    let cc_shortcut = format_local_shortcut(LocalShortcutAction::ToggleControlCenter);

    WindowDragRegion::new("session-topbar")
        .overlay_blocked(overlay_blocked)
        .when(popover_open, |region| {
            region.on_press(cx.listener(dismiss_topbar_popover_on_drag))
        })
        .h(height)
        .w_full()
        .flex_shrink_0()
        .pl(px(budget.left_inset_px))
        .pr(px(budget.right_edge_padding_px))
        .bg(theme.sidebar)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        // 左侧纯粹聚焦「设备与屏幕」：2B 图标 → 设备名 → 多屏页签簇 + [+][▾] → 窗口拖动区
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .items_center()
                .h_full()
                .child(
                    div()
                        .id("session-topbar-brand-drag")
                        .flex()
                        .items_center()
                        .h_full()
                        .flex_shrink_0()
                        .gap(brand_gap)
                        // 将原外层间隙合并进品牌区右内边距，扩大 520px 迷你窗可拖命中区。
                        .pr(brand_gap)
                        .child(brand_mark(20.0))
                        .when(layout_policy.show_device_name, |brand_drag| {
                            brand_drag.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(theme.text_sm)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .max_w(px(if compact_bar { 76.0 } else { 120.0 }))
                                    .child(view.device_name.clone()),
                            )
                        }),
                )
                .child(
                    div()
                        .id("session-topbar-display-tabs-slot")
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .h_full()
                        .flex()
                        .items_center()
                        .child(render_display_tabs_cluster(
                            view,
                            compact_bar,
                            theme,
                            window,
                            cx,
                        ))
                        .child(
                            div()
                                .id("session-topbar-drag-space")
                                .flex_1()
                                .min_w(px(if compact_bar { 4.0 } else { 14.0 }))
                                .h_full(),
                        ),
                ),
        )
        // 右侧统一编排：遥测与状态 → 快捷操作 → 安全防护 → 控制面板 → 窗口控制
        .child(
            div()
                .flex()
                .items_center()
                .h_full()
                .flex_shrink_0()
                .gap(px(if view.mini_window_mode { 2.0 } else { 4.0 }))
                // 1. 信号格 + 计时器胶囊（点击展开 Anchor::TopRight 链路与性能详情浮层）
                .when(layout_policy.show_signal_indicator, |right| {
                    right.child(
                        div()
                            .relative()
                            .flex_shrink_0()
                            .child(render_signal_indicator_trigger(
                                &view.snapshot.telemetry,
                                elapsed_text,
                                layout_policy.show_elapsed_timer,
                                network_open,
                                !popovers_allowed,
                                theme,
                                cx,
                            ))
                            .when(network_open, |anchor_host| {
                                anchor_host.child(
                                    div().absolute().top_full().right_0().child(
                                        deferred(
                                            anchored()
                                                .anchor(Anchor::TopRight)
                                                .snap_to_window_with_margin(px(8.0))
                                                .child(render_network_stats_popover(
                                                    view, theme, window, cx,
                                                )),
                                        )
                                        .with_priority(DEFERRED_PRIORITY_TOPBAR_POPOVER),
                                    ),
                                )
                            }),
                    )
                })
                // 2. 按需呈现：端口映射活跃角标 / 只读观看模式徽章
                .when(active_pf_count > 0 && !view.mini_window_mode, |right| {
                    let pf_tip = SharedString::from(if popovers_allowed {
                        crate::i18n::tf(
                            "session.topbar.pf_active_tooltip",
                            &[("count", &active_pf_count.to_string())],
                        )
                    } else {
                        crate::i18n::t("session.topbar.pf_ended_tooltip").to_owned()
                    });
                    right.child(
                        div()
                            .id("session-topbar-pf-badge")
                            .titlebar_occlude()
                            .h(px(20.0))
                            .px(px(6.0))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.accent)
                            .bg(theme.accent_soft)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.accent)
                            .when(popovers_allowed, |badge| {
                                badge.cursor_pointer().hover(move |s| s.bg(theme.selected))
                            })
                            .when(!popovers_allowed, |badge| badge.opacity(0.45))
                            .tooltip(move |w, cx| Tooltip::new(pf_tip.clone()).build(w, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .when(popovers_allowed, |badge| {
                                badge.on_click(cx.listener(|view, _, window, cx| {
                                    view.open_session_port_forward_modal(window, cx);
                                    cx.stop_propagation();
                                }))
                            })
                            .child(Icon::new(IconName::Link).size(px(11.0)))
                            .child(format!("{active_pf_count}")),
                    )
                })
                .when(view.window_input_lock && !view.mini_window_mode, |right| {
                    let lock_shortcut =
                        format_local_shortcut(LocalShortcutAction::ToggleWindowInputLock);
                    let lock_tip = SharedString::from(crate::i18n::tf(
                        "session.topbar.input_lock_tooltip",
                        &[("shortcut", lock_shortcut)],
                    ));
                    right.child(
                        div()
                            .id("session-topbar-input-lock-badge")
                            .titlebar_occlude()
                            .h(px(20.0))
                            .px(px(6.0))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.accent)
                            .bg(theme.accent_soft)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.accent)
                            .cursor_pointer()
                            .hover(move |s| s.bg(theme.selected))
                            .tooltip(move |w, cx| Tooltip::new(lock_tip.clone()).build(w, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.toggle_window_input_lock(Some(window), cx);
                                cx.stop_propagation();
                            }))
                            .child(Icon::new(IconName::Lock).size(px(11.0)))
                            .when(!compact_bar, |badge| {
                                badge.child(crate::i18n::t("session.topbar.input_lock_tag"))
                            }),
                    )
                })
                .when(view_only && !view.mini_window_mode, |right| {
                    right.child(soft_tag(
                        theme,
                        crate::i18n::t("session.topbar.view_only_tag"),
                    ))
                })
                // 3. 紧凑小窗一键「还原」按钮
                .when(layout_policy.show_mini_restore_button, |right| {
                    right.child(
                        div()
                            .id("session-mini-restore-btn")
                            .titlebar_occlude()
                            .h(px(24.0))
                            .px(px(6.0))
                            .rounded(theme.radius_ctrl)
                            .border_1()
                            .border_color(theme.accent)
                            .bg(theme.accent_soft)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .cursor_pointer()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.accent)
                            .hover(move |style| style.bg(theme.selected))
                            .tooltip(|w, cx| {
                                Tooltip::new(crate::i18n::t("session.topbar.mini_restore_tooltip"))
                                    .build(w, cx)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.toggle_mini_window_mode(window, cx);
                                cx.stop_propagation();
                            }))
                            .child(Icon::new(IconName::Maximize2).size(px(12.0)))
                            .child(crate::i18n::t("session.topbar.mini_restore")),
                    )
                })
                // 4. [🎙 麦克风] + [🔊 本地静音]
                .child(render_mic_toggle_button(
                    mic_button_state,
                    compact_bar,
                    theme,
                    cx,
                ))
                .child(render_audio_toggle_button(
                    audio_cap.enabled,
                    audio_cap.disabled_reason,
                    audio_enabled,
                    btn_w,
                    theme,
                    cx,
                ))
                // 5. [🛡 安全防护盾牌]（紧邻控制中心，Anchor::TopRight 右缘对齐）
                .when(layout_policy.show_security_trigger, |right| {
                    right.child(
                        div()
                            .relative()
                            .flex_shrink_0()
                            .child(render_security_status_trigger(
                                view,
                                security_open,
                                compact_bar,
                                theme,
                                cx,
                            ))
                            .when(security_open, |anchor_host| {
                                anchor_host.child(
                                    div().absolute().top_full().right_0().child(
                                        deferred(
                                            anchored()
                                                .anchor(Anchor::TopRight)
                                                .snap_to_window_with_margin(px(8.0))
                                                .child(render_security_popover(
                                                    view, theme, window, cx,
                                                )),
                                        )
                                        .with_priority(DEFERRED_PRIORITY_TOPBAR_POPOVER),
                                    ),
                                )
                            }),
                    )
                })
                // 6. [控制中心] 按钮（紧凑小窗下仅显示图标 + Tooltip；会话终态禁用防叠层）
                .child({
                    let show_label = layout_policy.show_control_center_label;
                    let cc_tip = SharedString::from(if popovers_allowed {
                        crate::i18n::tf(
                            "session.topbar.control_center_tooltip",
                            &[("shortcut", cc_shortcut)],
                        )
                    } else {
                        crate::i18n::t("session.topbar.control_center_ended_tooltip").to_owned()
                    });
                    div()
                        .id("session-control-center-trigger")
                        .titlebar_occlude()
                        .h(px(26.0))
                        .when(!show_label, |btn| btn.w(btn_w).justify_center())
                        .when(show_label, |btn| btn.px(px(9.0)).gap(px(5.0)))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(if cc_open {
                            theme.border_strong
                        } else {
                            theme.background.opacity(0.0)
                        })
                        .bg(if cc_open {
                            theme.selected
                        } else {
                            theme.background.opacity(0.0)
                        })
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .when(popovers_allowed, |btn| {
                            btn.cursor_pointer().hover(move |style| {
                                style.bg(theme.hover).border_color(theme.border)
                            })
                        })
                        .when(!popovers_allowed, |btn| {
                            btn.opacity(0.45).cursor_not_allowed()
                        })
                        .when(!cc_open, |btn| {
                            btn.tooltip(move |w, cx| Tooltip::new(cc_tip.clone()).build(w, cx))
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |view, _, window, cx| {
                            if popovers_allowed {
                                view.toggle_control_center(Some(window), cx);
                            }
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::SlidersHorizontal).size(px(14.0)))
                        .when(show_label, |btn| {
                            btn.child(crate::i18n::t("session.topbar.control_center"))
                        })
                })
                // 7. 细竖线 + 原生窗口三键
                .when(budget.show_right_window_controls, |right| {
                    right
                        .child(titlebar_separator(theme))
                        .child(native_window_controls(
                            "session-win-ctrl",
                            height,
                            window,
                            theme,
                        ))
                }),
        )
        .into_any_element()
}
