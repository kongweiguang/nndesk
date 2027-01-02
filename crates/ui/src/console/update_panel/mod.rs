//! 主控制台右下角轻量非阻塞应用更新浮层渲染（状态机位于同目录 `update_panel_state.rs`）。
//!
//! 设计约束：
//! - 右侧 `file_drawer` 展开时主动暂避，杜绝浮层压在文件抽屉操作区上；
//! - 全部颜色、圆角与字号取自 `ThemeTokens`，动作按钮统一使用 `gpui_kit` 标准语义 `Button`；
//! - 文案面向终端用户精简克制，不暴露底层加密或安装器实现术语，统一「前往发布页」入口命名。
//!
//! @author kongweiguang

mod footer;
mod state;

pub use state::UpdatePanelUiState;

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString, TestSupportExt as _,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        progress::Progress,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::{UpdatePhase, UpdateStatusSnapshot},
    console::{
        MainConsoleView,
        settings_update::{format_bytes, format_version_tag, summarize_release_notes},
    },
    i18n::{t, tf},
    theme::{ThemeTokens, ui_surface::mono_meta_badge},
};

/// 主控制台右下角轻量更新浮层固定宽度（供底部轻提示避让常量共享）。
pub const UPDATE_PANEL_WIDTH_PX: f32 = 360.0;

/// 渲染主控制台右下角 `360px` 轻量非阻塞应用更新浮层。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> Option<AnyElement> {
    if view.file_drawer_open || !view.update_panel.is_open() {
        return None;
    }
    let status = &view.update_status;
    let manual_checking = matches!(status.phase, UpdatePhase::Checking)
        && view.update_panel.is_manual_check_in_progress();
    if !manual_checking && !status.has_titlebar_indicator() {
        return None;
    }

    let (header_icon, header_color, title, badge_text) = match &status.phase {
        UpdatePhase::Available {
            version,
            size_bytes,
            ..
        } => {
            let tag = format_version_tag(version);
            (
                IconName::CircleArrowUp,
                theme.accent,
                tf(
                    "settings.update.available_title",
                    &[("version", tag.as_str())],
                ),
                Some(format_bytes(*size_bytes)),
            )
        }
        UpdatePhase::Checking => (
            IconName::RefreshCw,
            theme.accent,
            t("settings.update.checking_button").to_owned(),
            None,
        ),
        UpdatePhase::Downloading { version, .. } => {
            let tag = format_version_tag(version);
            (
                IconName::Download,
                theme.accent,
                tf(
                    "settings.update_panel.downloading_title",
                    &[("version", tag.as_str())],
                ),
                None,
            )
        }
        UpdatePhase::ReadyToInstall { version, .. } => {
            let tag = format_version_tag(version);
            (
                IconName::Shield,
                theme.success,
                tf(
                    "settings.update_panel.ready_title",
                    &[("version", tag.as_str())],
                ),
                None,
            )
        }
        UpdatePhase::Installing { version } => {
            let tag = format_version_tag(version);
            (
                IconName::RotateCw,
                theme.accent,
                tf(
                    "settings.update_panel.installing_title",
                    &[("version", tag.as_str())],
                ),
                None,
            )
        }
        UpdatePhase::Error { .. } => (
            IconName::CircleAlert,
            theme.danger,
            t("settings.update_panel.error_title").to_owned(),
            None,
        ),
        UpdatePhase::Idle | UpdatePhase::UpToDate { .. } => return None,
    };

    let border_color = if status.is_error() {
        theme.danger
    } else {
        theme.popup_border
    };

    let body = render_panel_body(status, theme);
    let footer = footer::render_panel_footer(status, view.update_action_busy, cx);

    Some(
        div()
            .id("console-update-panel")
            .test_support()
            .absolute()
            .right(px(16.0))
            .bottom(px(16.0))
            .w(px(UPDATE_PANEL_WIDTH_PX))
            .occlude()
            .p(px(14.0))
            .rounded(theme.radius_panel)
            .border_1()
            .border_color(border_color)
            .bg(theme.popup_surface)
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .min_w_0()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(header_color)
                                    .child(Icon::new(header_icon).size(px(15.0))),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .truncate()
                                    .child(title),
                            )
                            .when_some(badge_text, |row, text| {
                                row.child(mono_meta_badge(theme, SharedString::from(text)))
                            }),
                    )
                    .child(
                        Button::new("update-panel-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .tooltip(t("settings.update_panel.close_tooltip"))
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.dismiss_update_panel(cx);
                            })),
                    ),
            )
            .child(body)
            .child(footer)
            .into_any_element(),
    )
}

/// 渲染轻量更新浮层的中部摘要、下载进度条或错误提示。
fn render_panel_body(status: &UpdateStatusSnapshot, theme: ThemeTokens) -> AnyElement {
    match &status.phase {
        UpdatePhase::Available { notes, .. } => {
            let lines = summarize_release_notes(notes);
            let mut col = div().flex().flex_col().gap(px(3.0));
            if lines.is_empty() {
                col = col.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(t("settings.update_panel.available_default_desc")),
                );
            } else {
                for line in lines {
                    col = col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(line),
                    );
                }
            }
            if !status.can_self_install {
                let reason = status
                    .manual_update_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(t("settings.update_panel.manual_default_desc"));
                col = col.child(
                    div()
                        .mt(px(2.0))
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child(reason.to_owned()),
                );
            }
            col.into_any_element()
        }
        UpdatePhase::Checking => div()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(t("settings.update_panel.checking_desc"))
            .into_any_element(),
        UpdatePhase::Downloading {
            received_bytes,
            total_bytes,
            ..
        } => {
            let progress_label = if *total_bytes > 0 {
                let pct = ((*received_bytes as f32 / *total_bytes as f32).clamp(0.0, 1.0) * 100.0)
                    .round() as u32;
                format!(
                    "{} / {} · {}%",
                    format_bytes(*received_bytes),
                    format_bytes(*total_bytes),
                    pct
                )
            } else {
                let downloaded = format_bytes(*received_bytes);
                tf(
                    "settings.update.downloaded_bytes",
                    &[("bytes", downloaded.as_str())],
                )
            };
            let bar: AnyElement = if *total_bytes > 0 {
                let pct = (*received_bytes as f32 / *total_bytes as f32).clamp(0.0, 1.0) * 100.0;
                Progress::new("update-panel-progress")
                    .value(pct)
                    .into_any_element()
            } else {
                // 总大小未知时渲染真实不确定态进度条，绝不伪造 22% 或 4% 假进度。
                div()
                    .id("update-panel-progress-indeterminate")
                    .test_support()
                    .h(px(6.0))
                    .w_full()
                    .rounded_full()
                    .bg(theme.hover)
                    .border_1()
                    .border_color(theme.accent.opacity(0.35))
                    .into_any_element()
            };
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.accent)
                        .child(progress_label),
                )
                .child(bar)
                .into_any_element()
        }
        UpdatePhase::ReadyToInstall { notes, .. } => {
            let mut col = div().flex().flex_col().gap(px(3.0)).child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.foreground)
                    .child(t("settings.update_panel.ready_desc")),
            );
            for line in summarize_release_notes(notes).into_iter().take(2) {
                col = col.child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(line),
                );
            }
            col.into_any_element()
        }
        UpdatePhase::Installing { .. } => div()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .child(t("settings.update_panel.installing_desc"))
            .into_any_element(),
        UpdatePhase::Error { message } => {
            let text = if message.trim().is_empty() {
                t("settings.update_panel.error_default_desc")
            } else {
                message.trim()
            };
            div()
                .text_size(theme.text_xs)
                .text_color(theme.danger)
                .child(text.to_owned())
                .into_any_element()
        }
        UpdatePhase::Idle | UpdatePhase::UpToDate { .. } => div().into_any_element(),
    }
}
