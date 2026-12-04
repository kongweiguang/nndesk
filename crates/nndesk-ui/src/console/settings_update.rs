//! 设置页「常规」分页内的应用内签名自更新卡片：展示当前版本、Ed25519 验签与 SHA-256 校验状态、
//! 下载进度条与全部交互动作（检查更新、下载、取消、重启安装、打开发布页）。
//!
//! 严禁引入 `tokio`、`std::fs`、`std::process` 或直接网络调用，所有更新动作均通过 `UiAppBridge` 委派。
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

use crate::{
    bridge::UpdatePhase,
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{mono_meta_badge, panel_card, section_header},
    },
};

/// 渲染「常规」分页底部的应用内签名自更新卡片，依据 `UpdateStatusSnapshot` 状态机展示对应信息与操作。
pub(crate) fn render_update_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let status = &view.update_status;
    let current_version = format_version_tag(&status.current_version);
    let body = if !status.configured {
        render_unconfigured_body(status.unavailable_reason.as_deref(), theme, cx)
    } else {
        match &status.phase {
            UpdatePhase::Idle => render_idle_or_up_to_date_body(None, theme, cx),
            UpdatePhase::UpToDate { checked_at } => {
                render_idle_or_up_to_date_body(Some(checked_at.as_str()), theme, cx)
            }
            UpdatePhase::Checking => render_checking_body(theme),
            UpdatePhase::Available {
                version,
                release_tag,
                notes,
                published_at,
                size_bytes,
            } => render_available_body(
                version,
                release_tag,
                notes,
                published_at,
                *size_bytes,
                theme,
                cx,
            ),
            UpdatePhase::Downloading {
                version,
                received_bytes,
                total_bytes,
            } => render_downloading_body(version, *received_bytes, *total_bytes, theme, cx),
            UpdatePhase::ReadyToInstall {
                version,
                release_tag,
                notes,
            } => render_ready_to_install_body(version, release_tag, notes, theme, cx),
            UpdatePhase::Installing { version } => render_installing_body(version, theme),
            UpdatePhase::Error { message } => render_error_body(message, theme, cx),
        }
    };

    panel_card(theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(div().flex_1().min_w_0().child(section_header(
                    theme,
                    "应用更新",
                    Some(SharedString::from("Ed25519 签名清单 · SHA-256 完整性校验")),
                )))
                .child(mono_meta_badge(
                    theme,
                    SharedString::from(format!("当前版本 {current_version}")),
                )),
        )
        .child(body)
        .into_any_element()
}

/// 渲染未配置更新信任根时的只读说明与手动前往 GitHub Releases 的入口按钮。
fn render_unconfigured_body(
    unavailable_reason: Option<&str>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let reason = unavailable_reason
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("当前构建未配置更新信任根，请前往 GitHub Releases 获取新版本")
        .to_owned();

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
                .border_color(theme.border)
                .bg(theme.background)
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(theme.muted)
                        .child(Icon::new(IconName::Info).size(px(14.0))),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(reason),
                ),
        )
        .child(
            div().flex().items_center().gap(px(8.0)).child(
                Button::new("settings-update-open-releases-unconfigured")
                    .small()
                    .icon(IconName::ArrowRight)
                    .label("打开 Release 页面")
                    .on_click(cx.listener(|view, _, _, cx| {
                        let res = view.bridge.open_releases_page();
                        run_update_action(view, res, cx);
                    })),
            ),
        )
        .into_any_element()
}

/// 渲染空闲或已是最新版本态：展示最新确认文案（含上次检查时间）、`检查更新` 与 `打开发布页`。
fn render_idle_or_up_to_date_body(
    checked_at: Option<&str>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let checked_time = checked_at.map(str::trim).filter(|text| !text.is_empty());
    let (icon, icon_color, status_text) = match checked_time {
        Some(ts) => (
            IconName::CircleCheck,
            theme.success,
            format!("当前已是最新版本 · 检查于 {ts}"),
        ),
        None => (
            IconName::Shield,
            theme.muted,
            "当前已是最新版本，点击“检查更新”拉取并校验官方签名清单".to_owned(),
        ),
    };

    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .min_w_0()
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(icon_color)
                        .child(Icon::new(icon).size(px(14.0))),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .text_color(if checked_time.is_some() {
                            theme.foreground
                        } else {
                            theme.muted
                        })
                        .child(status_text),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .flex_shrink_0()
                .child(
                    Button::new("settings-update-check")
                        .small()
                        .icon(IconName::RefreshCw)
                        .label("检查更新")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.check_for_updates();
                            run_update_action(view, res, cx);
                        })),
                )
                .child(
                    Button::new("settings-update-open-releases")
                        .ghost()
                        .small()
                        .label("打开发布页")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.open_releases_page();
                            run_update_action(view, res, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染检查更新进行中状态：显示禁用态 `正在检查...` 按钮防止重复发起请求。
fn render_checking_body(theme: ThemeTokens) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("正在拉取官方签名更新清单并校验版本元数据…"),
        )
        .child(
            Button::new("settings-update-checking")
                .small()
                .disabled(true)
                .icon(IconName::RefreshCw)
                .label("正在检查..."),
        )
        .into_any_element()
}

/// 渲染发现新版本高亮提示区：展示版本号、包体大小、更新说明摘要、`下载更新` 主按钮与 `打开发布页`。
fn render_available_body(
    version: &str,
    release_tag: &str,
    notes: &str,
    published_at: &str,
    size_bytes: u64,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let version_tag = format_version_tag(version);
    let size_label = format_bytes(size_bytes);
    let published = published_at.trim();
    let tag_trimmed = release_tag.trim();
    let meta_suffix = if !published.is_empty() {
        format!("发布于 {published}")
    } else if !tag_trimmed.is_empty() && tag_trimmed != version_tag {
        tag_trimmed.to_owned()
    } else {
        "已通过 Ed25519 签名清单校验".to_owned()
    };

    let note_lines = summarize_release_notes(notes);
    let mut notes_box = div().flex().flex_col().gap(px(2.0));
    if note_lines.is_empty() {
        notes_box = notes_box.child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child("包含稳定性与性能优化，下载完成后将自动校验 SHA-256 摘要。"),
        );
    } else {
        for line in note_lines {
            notes_box = notes_box.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(line),
            );
        }
    }

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .px(px(12.0))
                .py(px(10.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.accent)
                .bg(theme.accent_soft)
                .flex()
                .flex_col()
                .gap(px(6.0))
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
                                .gap(px(8.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(theme.text_sm)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(format!("发现新版本 {version_tag}")),
                                )
                                .child(mono_meta_badge(theme, SharedString::from(size_label))),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.text_xs)
                                .text_color(theme.subtle)
                                .child(meta_suffix),
                        ),
                )
                .child(notes_box),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    Button::new("settings-update-download")
                        .primary()
                        .small()
                        .icon(IconName::Download)
                        .label("下载更新")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.download_update();
                            run_update_action(view, res, cx);
                        })),
                )
                .child(
                    Button::new("settings-update-open-releases-avail")
                        .ghost()
                        .small()
                        .label("打开发布页")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.open_releases_page();
                            run_update_action(view, res, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染流式下载进度状态：嵌套百分比宽度进度条、已下载/总大小与百分比文案以及 `取消下载` 按钮。
fn render_downloading_body(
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
        format!("已下载 {}", format_bytes(received_bytes))
    };

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(format!("正在下载更新 {version_tag}")),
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
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child("下载完成后将自动校验 SHA-256 与目录安全边界"),
                )
                .child(
                    Button::new("settings-update-cancel-download")
                        .ghost()
                        .small()
                        .icon(IconName::X)
                        .label("取消下载")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.cancel_update_download();
                            run_update_action(view, res, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染更新包验签就绪态：明示 Ed25519 验签与 SHA-256 校验通过，并提供 `重启并安装` 主按钮。
fn render_ready_to_install_body(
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
                                .text_color(theme.success)
                                .child(Icon::new(IconName::Shield).size(px(14.0))),
                        )
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(format!("{version_tag} 已通过 Ed25519 验签与 SHA-256 校验")),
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
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    Button::new("settings-update-install")
                        .primary()
                        .small()
                        .icon(IconName::RotateCw)
                        .label("重启并安装")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.install_update_and_restart();
                            run_update_action(view, res, cx);
                        })),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child("安装过程中将优雅退出当前实例并自动重启新版"),
                ),
        )
        .into_any_element()
}

/// 渲染正在应用更新并重启的过渡禁用态。
fn render_installing_body(version: &str, theme: ThemeTokens) -> AnyElement {
    let version_tag = format_version_tag(version);
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(format!("正在应用 {version_tag} 更新载荷并准备重启应用…")),
        )
        .child(
            Button::new("settings-update-installing")
                .primary()
                .small()
                .disabled(true)
                .icon(IconName::RotateCw)
                .label("正在安装并重启..."),
        )
        .into_any_element()
}

/// 渲染更新流程可恢复错误态：红色告警说明 + `重试检查` 与 `手动下载` 恢复动作。
fn render_error_body(
    message: &str,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = if message.trim().is_empty() {
        "检查或下载更新失败，请稍后重试或前往发布页手动下载".to_owned()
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
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::CircleAlert).size(px(14.0))),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .text_color(theme.danger)
                        .child(error_text),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    Button::new("settings-update-retry")
                        .small()
                        .icon(IconName::RefreshCw)
                        .label("重试检查")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.check_for_updates();
                            run_update_action(view, res, cx);
                        })),
                )
                .child(
                    Button::new("settings-update-manual-download")
                        .ghost()
                        .small()
                        .icon(IconName::Download)
                        .label("手动下载")
                        .on_click(cx.listener(|view, _, _, cx| {
                            let res = view.bridge.open_releases_page();
                            run_update_action(view, res, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 在点击更新动作后立即同步桥接状态快照；失败时通过底部错误轻提示反馈并刷新界面。
fn run_update_action(
    view: &mut MainConsoleView,
    result: Result<(), String>,
    cx: &mut Context<MainConsoleView>,
) {
    view.update_status = view.bridge.update_status();
    if let Err(err) = result {
        view.show_notice(NoticeKind::Error, err, cx);
    }
    cx.notify();
}

/// 将版本号规范化为单 `v` 前缀标签，避免来源字符串已含 `v` 时出现重复前缀。
fn format_version_tag(version: &str) -> String {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        "v0.0.0".to_owned()
    } else if let Some(rest) = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
    {
        format!("v{rest}")
    } else {
        format!("v{trimmed}")
    }
}

/// 将更新包字节数格式化为紧凑的 MB / KB / B 展示文案。
fn format_bytes(bytes: u64) -> String {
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

/// 提炼最多 3 行更新说明摘要，按字符边界安全截断以防超长 Release Notes 撑破设置卡片。
fn summarize_release_notes(notes: &str) -> Vec<String> {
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
