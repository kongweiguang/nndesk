//! 传输队列单行渲染（自 `file_transfer/queue.rs` 拆离）。
//!
//! @author kongweiguang

//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{TransferDirection, TransferState};

use crate::{
    bridge::TransferProgressItem,
    file_transfer::{
        FileTransferView,
        state::{format_bytes, format_throughput, format_transfer_eta},
    },
    theme::ThemeTokens,
};

use super::queue::{format_display_transfer_path, is_internal_transfer_marker};

/// 渲染单条文件传输任务表格行：方向图标、流式进度条、实时吞吐/ETA/BLAKE3 校验与行内二次取消确认。
pub(super) fn render_transfer_row(
    item: &TransferProgressItem,
    confirming_cancel: bool,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let task = &item.task;
    let transfer_id = task.id;
    let state = task.state;
    let ratio = task.progress_ratio().clamp(0.0, 1.0);
    let pct = (ratio * 100.0).round() as u32;
    let remaining = task.total_bytes.saturating_sub(task.transferred_bytes);

    let (dir_icon, src_raw, dst_raw) = match task.direction {
        TransferDirection::Upload => (
            IconName::Upload,
            task.local_path.as_str(),
            task.remote_path.as_str(),
        ),
        TransferDirection::Download => (
            IconName::Download,
            task.remote_path.as_str(),
            task.local_path.as_str(),
        ),
    };
    let src_path = format_display_transfer_path(src_raw);
    let dst_path = format_display_transfer_path(dst_raw);
    let src_copyable = (!src_raw.trim().is_empty() && !is_internal_transfer_marker(src_raw))
        .then(|| src_path.clone());
    let dst_copyable = (!dst_raw.trim().is_empty() && !is_internal_transfer_marker(dst_raw))
        .then(|| dst_path.clone());

    let (status_text, bar_color, status_color) = match state {
        TransferState::Queued => (
            crate::i18n::t("tools.file_transfer.status.queued").to_owned(),
            theme.accent,
            theme.muted,
        ),
        TransferState::InProgress => {
            let speed = format_throughput(item.throughput_bytes_per_sec);
            let txt =
                if let Some(eta) = format_transfer_eta(remaining, item.throughput_bytes_per_sec) {
                    format!("{pct}% · {speed} · {eta}")
                } else {
                    format!("{pct}% · {speed}")
                };
            (txt, theme.accent, theme.accent)
        }
        TransferState::Paused => (
            crate::i18n::tf(
                "tools.file_transfer.status.paused",
                &[("pct", &pct.to_string())],
            ),
            theme.subtle,
            theme.muted,
        ),
        TransferState::Verifying => (
            crate::i18n::t("tools.file_transfer.status.verifying").to_owned(),
            theme.accent,
            theme.accent,
        ),
        TransferState::Completed => (
            crate::i18n::t("tools.file_transfer.status.completed").to_owned(),
            theme.success,
            theme.success_text,
        ),
        TransferState::Cancelled => (
            crate::i18n::t("tools.file_transfer.status.cancelled").to_owned(),
            theme.subtle,
            theme.muted,
        ),
        TransferState::Failed => (
            task.error_message
                .as_deref()
                .map(|msg| {
                    crate::i18n::tf("tools.file_transfer.status.failed_msg", &[("msg", msg)])
                })
                .unwrap_or_else(|| crate::i18n::t("tools.file_transfer.status.failed").to_owned()),
            theme.danger,
            theme.danger,
        ),
    };
    let size_label = if matches!(state, TransferState::InProgress | TransferState::Paused) {
        format!(
            "{}/{}",
            format_bytes(task.transferred_bytes),
            format_bytes(task.total_bytes)
        )
    } else {
        format_bytes(task.total_bytes)
    };
    let needs_confirm = matches!(
        state,
        TransferState::InProgress | TransferState::Paused | TransferState::Verifying
    ) && task.transferred_bytes > 0;

    let can_pause = state == TransferState::InProgress;
    let can_resume = state == TransferState::Paused;
    let can_cancel = matches!(
        state,
        TransferState::Queued
            | TransferState::InProgress
            | TransferState::Paused
            | TransferState::Verifying
    );
    let can_retry = matches!(state, TransferState::Failed | TransferState::Cancelled);

    div()
        .id(SharedString::from(format!("ft-queue-row-{transfer_id}")))
        .h(px(38.0))
        .flex_shrink_0()
        .px(px(14.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .hover(move |style| style.bg(theme.hover))
        .flex()
        .items_center()
        .gap(px(10.0))
        .text_size(theme.text_xs)
        .child(
            div()
                .w(px(180.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(Icon::new(dir_icon).size(px(13.0)).text_color(theme.accent))
                .child(
                    div()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(task.file_name.clone()),
                ),
        )
        .child(
            div()
                .w(px(220.0))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .h(px(4.0))
                        .w_full()
                        .rounded_full()
                        .bg(theme.hover)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(gpui_kit::relative(ratio))
                                .rounded_full()
                                .bg(bar_color),
                        ),
                )
                .child(
                    div()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.0))
                        .text_color(status_color)
                        .truncate()
                        .child(status_text),
                ),
        )
        .child(
            div()
                .w(px(96.0))
                .flex_shrink_0()
                .font_family(ThemeTokens::mono_font_family())
                .text_color(theme.muted)
                .truncate()
                .child(size_label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .truncate()
                        .child(src_path),
                )
                .when_some(src_copyable, |cell, copy_path| {
                    cell.child(
                        Button::new(SharedString::from(format!("ft-row-copy-src-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.copy_transfer_path(&copy_path, cx);
                            })),
                    )
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.5))
                        .text_color(theme.muted)
                        .truncate()
                        .child(dst_path),
                )
                .when_some(dst_copyable, |cell, copy_path| {
                    cell.child(
                        Button::new(SharedString::from(format!("ft-row-copy-dst-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.copy_transfer_path(&copy_path, cx);
                            })),
                    )
                }),
        )
        .child(
            div()
                .w(px(148.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(2.0))
                .when(can_pause, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-pause-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label(crate::i18n::t("tools.file_transfer.action.pause"))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.pause_transfer(transfer_id, cx);
                            })),
                    )
                })
                .when(can_resume, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-resume-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label(crate::i18n::t("tools.file_transfer.action.resume"))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.resume_transfer(transfer_id, cx);
                            })),
                    )
                })
                .when(can_cancel && !confirming_cancel, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-cancel-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label(crate::i18n::t("tools.file_transfer.action.cancel"))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if needs_confirm {
                                    view.confirming_cancel_transfer = Some(transfer_id);
                                    cx.notify();
                                } else {
                                    view.cancel_transfer(transfer_id, cx);
                                }
                            })),
                    )
                })
                .when(can_cancel && confirming_cancel, |actions| {
                    actions
                        .child(
                            Button::new(SharedString::from(format!(
                                "ft-row-cancel-keep-{transfer_id}"
                            )))
                            .ghost()
                            .xsmall()
                            .label(crate::i18n::t("tools.file_transfer.action.back"))
                            .on_click(cx.listener(
                                |view, _, _, cx| {
                                    view.confirming_cancel_transfer = None;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            Button::new(SharedString::from(format!(
                                "ft-row-cancel-confirm-{transfer_id}"
                            )))
                            .danger()
                            .xsmall()
                            .label(crate::i18n::t("tools.file_transfer.action.confirm"))
                            .on_click(cx.listener(
                                move |view, _, _, cx| {
                                    view.cancel_transfer(transfer_id, cx);
                                },
                            )),
                        )
                })
                .when(can_retry, |actions| {
                    actions.child(
                        Button::new(SharedString::from(format!("ft-row-retry-{transfer_id}")))
                            .ghost()
                            .xsmall()
                            .label(crate::i18n::t("tools.file_transfer.action.retry"))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.retry_transfer(transfer_id, cx);
                            })),
                    )
                }),
        )
        .into_any_element()
}
