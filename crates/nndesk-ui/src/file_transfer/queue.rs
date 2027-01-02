//! 独立双栏文件传输窗口底部 `220px`「传输列表」面板：批量控制与逐行进度、吞吐与状态操作。
//!
//! 严格使用 `ThemeTokens` 语义色令牌，支持全部暂停、全部开始、全部取消、清除完结任务与单任务操作。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::TransferState;

use crate::{file_transfer::FileTransferView, theme::ThemeTokens};

/// 渲染底部 `220px`「传输列表」区：标题与 4 枚批量按钮、表头与可滚动任务表格。
pub fn render_transfer_queue(
    view: &FileTransferView,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let total_count = view.transfers.len();
    let has_in_progress = view
        .transfers
        .iter()
        .any(|item| item.task.state == TransferState::InProgress);
    let has_paused = view
        .transfers
        .iter()
        .any(|item| item.task.state == TransferState::Paused);
    let has_active = view.transfers.iter().any(|item| {
        matches!(
            item.task.state,
            TransferState::Queued
                | TransferState::InProgress
                | TransferState::Paused
                | TransferState::Verifying
        )
    });
    let has_finished = view.transfers.iter().any(|item| {
        matches!(
            item.task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        )
    });

    let mut rows = div()
        .id("ft-transfer-queue-rows")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col();

    if view.transfers.is_empty() {
        rows = rows.child(
            div()
                .flex_1()
                .py(px(28.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::i18n::t("tools.file_transfer.empty.queue")),
        );
    } else {
        for item in &view.transfers {
            let confirming = view.confirming_cancel_transfer == Some(item.task.id);
            rows = rows.child(super::queue_row::render_transfer_row(
                item, confirming, theme, cx,
            ));
        }
    }

    div()
        .id("ft-transfer-queue-panel")
        .h(px(220.0))
        .w_full()
        .flex_shrink_0()
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .flex_col()
        .child(
            div()
                .h(px(36.0))
                .flex_shrink_0()
                .px(px(14.0))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(crate::i18n::t("tools.file_transfer.queue.title")),
                        )
                        .when(total_count > 0, |header| {
                            header.child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded_full()
                                    .bg(theme.hover)
                                    .text_size(px(11.0))
                                    .text_color(theme.muted)
                                    .child(format!("{total_count}")),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            Button::new("ft-queue-pause-all")
                                .ghost()
                                .xsmall()
                                .disabled(!has_in_progress)
                                .icon(IconName::Pause)
                                .label(crate::i18n::t("tools.file_transfer.action.pause_all"))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.pause_all_transfers(cx);
                                })),
                        )
                        .child(
                            Button::new("ft-queue-resume-all")
                                .ghost()
                                .xsmall()
                                .disabled(!has_paused)
                                .icon(IconName::Play)
                                .label(crate::i18n::t("tools.file_transfer.action.resume_all"))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.resume_all_transfers(cx);
                                })),
                        )
                        .when(!view.confirming_cancel_all, |bar| {
                            bar.child(
                                Button::new("ft-queue-cancel-all")
                                    .ghost()
                                    .xsmall()
                                    .disabled(!has_active)
                                    .icon(IconName::X)
                                    .label(crate::i18n::t("tools.file_transfer.action.cancel_all"))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.confirming_cancel_all = true;
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(view.confirming_cancel_all, |bar| {
                            bar.child(
                                Button::new("ft-queue-cancel-all-keep")
                                    .ghost()
                                    .xsmall()
                                    .label(crate::i18n::t("tools.file_transfer.action.back"))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.confirming_cancel_all = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("ft-queue-cancel-all-confirm")
                                    .danger()
                                    .xsmall()
                                    .label(crate::i18n::t(
                                        "tools.file_transfer.action.confirm_cancel_all",
                                    ))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.cancel_all_transfers(cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new("ft-queue-clear-finished")
                                .ghost()
                                .xsmall()
                                .disabled(!has_finished)
                                .icon(IconName::Trash)
                                .label(crate::i18n::t("tools.file_transfer.action.clear_finished"))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.clear_finished_transfers(cx);
                                })),
                        ),
                ),
        )
        .child(render_queue_table_header(theme))
        .child(rows)
        .into_any_element()
}

/// 渲染传输列表固定 6 列表头：`名称 | 状态 | 大小 | 发送路径 | 接收路径 | 操作`。
fn render_queue_table_header(theme: ThemeTokens) -> AnyElement {
    div()
        .h(px(28.0))
        .flex_shrink_0()
        .px(px(14.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .items_center()
        .gap(px(10.0))
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.subtle)
        .child(
            div()
                .w(px(180.0))
                .flex_shrink_0()
                .child(crate::i18n::t("tools.file_transfer.col.name")),
        )
        .child(
            div()
                .w(px(220.0))
                .flex_shrink_0()
                .child(crate::i18n::t("tools.file_transfer.col.status")),
        )
        .child(
            div()
                .w(px(96.0))
                .flex_shrink_0()
                .child(crate::i18n::t("tools.file_transfer.col.size")),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(crate::i18n::t("tools.file_transfer.col.src_path")),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(crate::i18n::t("tools.file_transfer.col.dst_path")),
        )
        .child(
            div()
                .w(px(148.0))
                .flex_shrink_0()
                .text_right()
                .child(crate::i18n::t("tools.file_transfer.col.actions")),
        )
        .into_any_element()
}

/// 判断路径字符串是否为内部协议占位标记（而非可直接复制使用的真实磁盘路径）。
pub fn is_internal_transfer_marker(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with("/@drop/")
        || trimmed == "/incoming"
        || trimmed.starts_with("/incoming/")
        || trimmed.starts_with("\\incoming\\")
}

/// 将内部传输路径标记（如 `/@drop/0/32604/15659` 或 `/incoming/`）格式化为可读文案，
/// 避免直接向用户暴露原始坐标占位符；被控端回传的真实绝对路径保持原样返回。
pub fn format_display_transfer_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("/@drop/") {
        if let Some((_, rel)) = trimmed.split_once("/@rel/")
            && !rel.is_empty()
        {
            return crate::i18n::tf("tools.file_transfer.path.drop_dir_sub", &[("rel", rel)]);
        }
        return crate::i18n::t("tools.file_transfer.path.drop_dir").to_owned();
    }
    if trimmed == "/incoming" || trimmed == "/incoming/" || trimmed == "\\incoming\\" {
        return crate::i18n::t("tools.file_transfer.path.default_incoming").to_owned();
    }
    if let Some((_, rel)) = trimmed.split_once("/@rel/")
        && trimmed.starts_with("/incoming/")
        && !rel.is_empty()
    {
        return crate::i18n::tf(
            "tools.file_transfer.path.default_incoming_sub",
            &[("path", rel)],
        );
    }
    if let Some(rest) = trimmed
        .strip_prefix("/incoming/")
        .or_else(|| trimmed.strip_prefix("\\incoming\\"))
        && !rest.is_empty()
    {
        return crate::i18n::tf(
            "tools.file_transfer.path.default_incoming_sub",
            &[("path", rest)],
        );
    }
    if let Some(unc) = trimmed.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    if let Some(stripped) = trimmed.strip_prefix(r"\\?\") {
        return stripped.to_owned();
    }
    trimmed.to_owned()
}
