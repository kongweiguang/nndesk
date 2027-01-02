//! 设置页「关于」应用更新卡片的下载进度、待安装、安装中与可恢复错误态视图子模块。
//!
//! 拆离自 `console/settings_update.rs` 以保持单文件 `<500` 行高内聚，统一「前往发布页」文案。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use super::{format_version_tag, release_page_button_label, run_update_action};
use crate::{
    console::MainConsoleView,
    i18n::{t, tf},
    theme::{ThemeTokens, ui_surface::mono_meta_badge},
};

/// 渲染流式下载进度状态：嵌套百分比宽度进度条、已下载/总大小与百分比文案以及 `取消下载` 按钮。
pub(super) fn render_downloading_body(
    version: &str,
    received_bytes: u64,
    total_bytes: u64,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let version_tag = format_version_tag(version);
    let ratio = if total_bytes > 0 {
        (received_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let progress_text = if total_bytes > 0 {
        let pct = (ratio * 100.0).round() as u32;
        format!(
            "{} / {} · {}%",
            format_bytes(received_bytes),
            format_bytes(total_bytes),
            pct
        )
    } else {
        let downloaded = format_bytes(received_bytes);
        tf(
            "settings.update.downloaded_bytes",
            &[("bytes", downloaded.as_str())],
        )
    };

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(tf(
                            "settings.update.downloading_title",
                            &[("version", version_tag.as_str())],
                        )),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.accent)
                        .child(progress_text),
                ),
        )
        .child(
            div()
                .h(px(6.0))
                .w_full()
                .rounded_full()
                .bg(theme.hover)
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(gpui_kit::relative(ratio))
                        .rounded_full()
                        .bg(theme.accent),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(180.0))
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child(if total_bytes > 0 && received_bytes >= total_bytes {
                            t("settings.update.verifying_download")
                        } else {
                            t("settings.update.downloading_verify_hint")
                        }),
                )
                .child(
                    Button::new("settings-update-cancel-download")
                        .ghost()
                        .small()
                        .icon(IconName::X)
                        .label(t("settings.update.cancel_download"))
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.cancel_update_download();
                            run_update_action(view, res, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染更新包验签就绪态：明示 Ed25519 验签与 SHA-256 校验通过，并提供 `重启并安装` 主按钮。
pub(super) fn render_ready_to_install_body(
    version: &str,
    release_tag: &str,
    notes: &str,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let version_tag = format_version_tag(version);
    let tag_trimmed = release_tag.trim();
    let show_tag = !tag_trimmed.is_empty() && tag_trimmed != version_tag;
    let note_lines = summarize_release_notes(notes);

    let mut summary_box = div()
        .px(px(12.0))
        .py(px(10.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.success)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .flex_wrap()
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
                                .text_color(theme.success_text)
                                .child(Icon::new(IconName::Shield).size(px(14.0))),
                        )
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(tf(
                                    "settings.update.ready_title",
                                    &[("version", version_tag.as_str())],
                                )),
                        ),
                )
                .when(show_tag, |row| {
                    row.child(mono_meta_badge(
                        theme,
                        SharedString::from(tag_trimmed.to_owned()),
                    ))
                }),
        );

    if !note_lines.is_empty() {
        let mut notes_col = div().flex().flex_col().gap(px(2.0));
        for line in note_lines {
            notes_col = notes_col.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(line),
            );
        }
        summary_box = summary_box.child(notes_col);
    }

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(summary_box)
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    Button::new("settings-update-install")
                        .primary()
                        .small()
                        .icon(IconName::RotateCw)
                        .label(t("settings.update.restart_and_install"))
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.install_update_and_restart();
                            run_update_action(view, res, cx);
                        })),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child(t("settings.update.install_hint")),
                ),
        )
        .into_any_element()
}

/// 渲染正在应用更新并重启的过渡禁用态。
pub(super) fn render_installing_body(version: &str, theme: ThemeTokens) -> AnyElement {
    let version_tag = format_version_tag(version);
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(tf(
                    "settings.update.installing_hint",
                    &[("version", version_tag.as_str())],
                )),
        )
        .child(
            Button::new("settings-update-installing")
                .primary()
                .small()
                .disabled(true)
                .icon(IconName::RotateCw)
                .label(t("settings.update.installing_button")),
        )
        .into_any_element()
}

/// 渲染更新流程可恢复错误态：红色告警说明 + `重试检查` 与统一命名的 `前往发布页` 恢复动作。
pub(super) fn render_error_body(
    message: &str,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = if message.trim().is_empty() {
        t("settings.update.error_default").to_owned()
    } else {
        message.trim().to_owned()
    };

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.danger)
                .bg(theme.background)
                .flex()
                .items_start()
                .gap(px(8.0))
                .child(
                    div()
                        .mt(px(2.0))
                        .flex_shrink_0()
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::CircleAlert).size(px(14.0))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .text_color(theme.danger)
                        .child(error_text),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    Button::new("settings-update-retry")
                        .small()
                        .icon(IconName::RefreshCw)
                        .label(t("settings.update.retry_check"))
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.check_for_updates();
                            run_update_action(view, res, cx);
                        })),
                )
                .child(
                    Button::new("settings-update-manual-download")
                        .ghost()
                        .small()
                        .icon(IconName::ArrowRight)
                        .label(release_page_button_label())
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.open_releases_page();
                            run_update_action(view, res, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 将更新包字节数格式化为紧凑的 MB / KB / B 展示文案。
pub(crate) fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let val = bytes as f64;
    if val >= MIB {
        format!("{:.1} MB", val / MIB)
    } else if val >= KIB {
        format!("{:.0} KB", val / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 提炼最多 3 行更新说明摘要，按字符边界安全截断以防超长 Release Notes 撑破设置卡片或更新浮层。
pub(crate) fn summarize_release_notes(notes: &str) -> Vec<String> {
    const MAX_LINES: usize = 3;
    const MAX_CHARS_PER_LINE: usize = 120;

    let mut non_empty = notes.lines().map(str::trim).filter(|line| !line.is_empty());
    let mut result = Vec::new();
    for line in non_empty.by_ref().take(MAX_LINES) {
        let mut chars = line.chars();
        let taken: String = chars.by_ref().take(MAX_CHARS_PER_LINE).collect();
        if chars.next().is_some() {
            result.push(format!("{taken}…"));
        } else {
            result.push(taken);
        }
    }
    if non_empty.next().is_some()
        && let Some(last) = result.last_mut()
        && !last.ends_with('…')
    {
        last.push('…');
    }
    result
}
