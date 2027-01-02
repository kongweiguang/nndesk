//! 应用更新浮层底部动作区（自 `update_panel.rs` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::{UpdatePhase, UpdateStatusSnapshot},
    console::{MainConsoleView, settings_update::run_update_action},
    i18n::t,
};

/// 渲染轻量更新浮层底部操作栏：左侧安静直达「更新详情」，右侧呈现当前阶段主次动作。
pub(super) fn render_panel_footer(
    status: &UpdateStatusSnapshot,
    action_busy: bool,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let detail_btn = Button::new("update-panel-open-about")
        .ghost()
        .small()
        .label(t("settings.update_panel.details_button"))
        .on_click(cx.listener(|view, _, _, cx| {
            view.open_about_settings_tab(cx);
        }));

    let right_actions = match &status.phase {
        UpdatePhase::Available { .. } if status.can_self_install => div()
            .flex()
            .flex_wrap()
            .justify_end()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-later")
                    .ghost()
                    .small()
                    .label(t("settings.update_panel.later_button"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-download")
                    .primary()
                    .small()
                    .loading(action_busy)
                    .disabled(action_busy)
                    .icon(IconName::Download)
                    .label(t("settings.update.download_button"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        if view.update_action_busy {
                            return;
                        }
                        let _ticket = view.update_action_gate.begin();
                        view.update_action_busy = true;
                        let res = view.bridge.download_update();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Available { .. } => div()
            .flex()
            .flex_wrap()
            .justify_end()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-later-manual")
                    .ghost()
                    .small()
                    .label(t("settings.update_panel.later_button"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-open-releases")
                    .primary()
                    .small()
                    .icon(IconName::ArrowRight)
                    .label(t("settings.update.release_page_button"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.open_releases_page();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Checking => div().flex().items_center().child(
            Button::new("update-panel-checking")
                .small()
                .loading(true)
                .disabled(true)
                .icon(IconName::RefreshCw)
                .label(t("settings.update.checking_button")),
        ),
        UpdatePhase::Downloading { .. } => div()
            .flex()
            .flex_wrap()
            .justify_end()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-background")
                    .ghost()
                    .small()
                    .label(t("settings.update_panel.background_button"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-cancel")
                    .small()
                    .icon(IconName::X)
                    .label(t("settings.update.cancel_download"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.update_action_busy = false;
                        view.update_action_gate.cancel();
                        let res = view.bridge.cancel_update_download();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::ReadyToInstall { .. } => div()
            .flex()
            .flex_wrap()
            .justify_end()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-later-ready")
                    .ghost()
                    .small()
                    .label(t("settings.update_panel.later_button"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.dismiss_update_panel(cx);
                    })),
            )
            .child(
                Button::new("update-panel-install")
                    .primary()
                    .small()
                    .loading(action_busy)
                    .disabled(action_busy)
                    .icon(IconName::RotateCw)
                    .label(t("settings.update.restart_and_install"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        if view.update_action_busy {
                            return;
                        }
                        let _ticket = view.update_action_gate.begin();
                        view.update_action_busy = true;
                        let res = view.bridge.install_update_and_restart();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Installing { .. } => div().flex().items_center().child(
            Button::new("update-panel-installing")
                .primary()
                .small()
                .loading(true)
                .disabled(true)
                .icon(IconName::RotateCw)
                .label(t("settings.update.installing_button")),
        ),
        UpdatePhase::Error { .. } => div()
            .flex()
            .flex_wrap()
            .justify_end()
            .items_center()
            .gap(px(6.0))
            .child(
                Button::new("update-panel-manual-dl")
                    .ghost()
                    .small()
                    .label(t("settings.update.release_page_button"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.open_releases_page();
                        run_update_action(view, res, cx);
                    })),
            )
            .child(
                Button::new("update-panel-retry")
                    .small()
                    .loading(action_busy)
                    .disabled(action_busy)
                    .icon(IconName::RefreshCw)
                    .label(t("settings.update.retry_check"))
                    .on_click(cx.listener(|view, _, _, cx| {
                        if view.update_action_busy {
                            return;
                        }
                        let _ticket = view.update_action_gate.begin();
                        view.update_action_busy = true;
                        view.update_panel.begin_manual_check_from_panel();
                        let res = view.bridge.check_for_updates();
                        run_update_action(view, res, cx);
                    })),
            ),
        UpdatePhase::Idle | UpdatePhase::UpToDate { .. } => div(),
    };

    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(detail_btn)
        .child(right_actions)
        .into_any_element()
}
