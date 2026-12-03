//! `400px` 右侧滑出文件传输抽屉：极简双列信息、实时吞吐率、进度条、BLAKE3 校验状态与取消/重试/清除完结控制。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, PathPromptOptions, SharedString,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{TransferDirection, TransferState, TransportPathKind};

use crate::{
    bridge::TransferProgressItem,
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, panel_card},
    },
};

/// 渲染覆盖在标题栏下方的非破坏性文件传输右侧抽屉（宽 `400px`），零商业化引导。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let target_device_id = view
        .file_drawer_device_id
        .or_else(|| view.selected_device().map(|device| device.id))
        .or_else(|| view.devices.first().map(|device| device.id));
    let target_name = target_device_id
        .and_then(|id| view.devices.iter().find(|item| item.id == id))
        .map(|device| device.name.clone())
        .unwrap_or_else(|| "当前设备".to_owned());

    let visible_transfers: Vec<&TransferProgressItem> = view
        .transfers
        .iter()
        .filter(|item| !view.hidden_finished_transfers.contains(&item.task.id))
        .collect();
    let has_finished = visible_transfers.iter().any(|item| {
        matches!(
            item.task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        )
    });

    let mut list = div()
        .id("file-drawer-transfer-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(10.0));
    if visible_transfers.is_empty() {
        list = list.child(empty_state(
            theme,
            IconName::FolderOpen,
            "暂无文件传输任务",
            Some(SharedString::from(
                "点击下方“发送文件”或直接将文件拖入远程桌面窗口即可通过独立低优流传输",
            )),
        ));
    } else {
        for item in visible_transfers {
            list = list.child(render_transfer_card(item, theme, cx));
        }
    }

    div()
        .id("console-file-drawer-backdrop")
        .occlude()
        .absolute()
        .top(theme.metrics.titlebar_height)
        .left_0()
        .right_0()
        .bottom_0()
        .bg(theme.scrim)
        .flex()
        .justify_end()
        .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .on_click(cx.listener(|view, _, _, cx| {
            cx.stop_propagation();
            view.close_file_drawer(cx);
        }))
        .child(
            div()
                .id("console-file-drawer")
                .occlude()
                .w(theme.metrics.file_drawer_width)
                .h_full()
                .bg(theme.background)
                .border_l_1()
                .border_color(theme.border)
                .shadow_lg()
                .px(px(20.0))
                .py(px(18.0))
                .flex()
                .flex_col()
                .gap(px(14.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(15.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(format!("文件传输 · {target_name}")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .when(has_finished, |header_actions| {
                                    header_actions.child(
                                        Button::new("file-drawer-clear-finished")
                                            .ghost()
                                            .xsmall()
                                            .label("清除已完结")
                                            .on_click(cx.listener(|view, _, _, cx| {
                                                for item in &view.transfers {
                                                    if matches!(
                                                        item.task.state,
                                                        TransferState::Completed
                                                            | TransferState::Cancelled
                                                            | TransferState::Failed
                                                    ) {
                                                        view.hidden_finished_transfers
                                                            .insert(item.task.id);
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("file-drawer-close")
                                        .ghost()
                                        .small()
                                        .icon(IconName::X)
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.close_file_drawer(cx);
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("独立低优先级 QUIC 双向流，传输大文件时绝不抢占远程画面与键鼠输入带宽。"),
                )
                .child(list)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("file-drawer-send")
                                .primary()
                                .flex_1()
                                .icon(IconName::Upload)
                                .label("发送文件…")
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    let Some(device_id) = target_device_id else {
                                        view.show_notice(
                                            NoticeKind::Error,
                                            "请先选择目标设备再发起文件传输",
                                            cx,
                                        );
                                        return;
                                    };
                                    let prompt = cx.prompt_for_paths(PathPromptOptions {
                                        files: true,
                                        directories: false,
                                        multiple: true,
                                        prompt: Some(SharedString::from("选择要发送至远端的文件")),
                                    });
                                    cx.spawn(async move |this, cx| {
                                        let Ok(Ok(Some(paths))) = prompt.await else {
                                            return;
                                        };
                                        let local_paths: Vec<String> = paths
                                            .into_iter()
                                            .map(|path| path.to_string_lossy().into_owned())
                                            .collect();
                                        if local_paths.is_empty() {
                                            return;
                                        }
                                        let _ = this.update(cx, |view, cx| {
                                            match view
                                                .bridge
                                                .start_file_upload(device_id, local_paths)
                                            {
                                                Ok(_) => {
                                                    view.transfers = view.bridge.transfers();
                                                    view.show_notice(
                                                        NoticeKind::Success,
                                                        "已加入文件发送队列",
                                                        cx,
                                                    );
                                                }
                                                Err(err) => {
                                                    view.show_notice(NoticeKind::Error, err, cx);
                                                }
                                            }
                                        });
                                    })
                                    .detach();
                                })),
                        )
                        .child(
                            Button::new("file-drawer-collapse")
                                .label("收起")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.close_file_drawer(cx);
                                })),
                        ),
                ),
        )
        .into_any_element()
}

/// 渲染单条文件传输任务卡片：双列展示文件名、百分比/吞吐率、进度条、BLAKE3 校验与取消/重试。
fn render_transfer_card(
    item: &TransferProgressItem,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let task = &item.task;
    let transfer_id = task.id;
    let effective_state = task.state;
    let ratio = task.progress_ratio().clamp(0.0, 1.0);
    let pct = (ratio * 100.0).round() as u32;
    let throughput = if effective_state == TransferState::Paused {
        "已暂停".to_owned()
    } else {
        format_throughput(item.throughput_bytes_per_sec)
    };
    let state_summary = format_transfer_integrity(effective_state, item.path_kind);
    let dir_icon = match task.direction {
        TransferDirection::Upload => IconName::Upload,
        TransferDirection::Download => IconName::Download,
    };
    let can_cancel = matches!(
        effective_state,
        TransferState::Queued
            | TransferState::InProgress
            | TransferState::Paused
            | TransferState::Verifying
    );
    let can_retry = matches!(
        effective_state,
        TransferState::Failed | TransferState::Cancelled
    );
    let bar_color = match effective_state {
        TransferState::Completed => theme.success,
        TransferState::Failed => theme.danger,
        TransferState::Cancelled | TransferState::Paused => theme.subtle,
        _ => theme.accent,
    };

    panel_card(theme)
        .id(SharedString::from(format!("transfer-card-{transfer_id}")))
        .p(px(12.0))
        .gap(px(8.0))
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
                        .gap(px(6.0))
                        .min_w_0()
                        .child(Icon::new(dir_icon).size(px(13.0)).text_color(theme.muted))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(task.file_name.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.accent)
                        .child(format!("{pct}% · {throughput}")),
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
                        .bg(bar_color),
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
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.0))
                        .text_color(theme.subtle)
                        .truncate()
                        .child(state_summary),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .when(can_cancel, |actions| {
                            actions.child(
                                Button::new(SharedString::from(format!(
                                    "transfer-cancel-{transfer_id}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("取消")
                                .on_click(cx.listener(
                                    move |view, _, _, cx| {
                                        view.cancel_transfer(transfer_id, cx);
                                    },
                                )),
                            )
                        })
                        .when(can_retry, |actions| {
                            actions.child(
                                Button::new(SharedString::from(format!(
                                    "transfer-retry-{transfer_id}"
                                )))
                                .ghost()
                                .xsmall()
                                .icon(IconName::RotateCw)
                                .label("重试")
                                .on_click(cx.listener(
                                    move |view, _, _, cx| {
                                        view.hidden_finished_transfers.remove(&transfer_id);
                                        view.retry_transfer(transfer_id, cx);
                                    },
                                )),
                            )
                        }),
                ),
        )
        .when_some(task.error_message.clone(), |card, err| {
            card.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.danger)
                    .child(err),
            )
        })
        .into_any_element()
}

/// 将字节每秒吞吐率格式化为紧凑人类可读字符串。
fn format_throughput(bytes_per_sec: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let bps = bytes_per_sec as f64;
    if bps >= MIB {
        format!("{:.1} MB/s", bps / MIB)
    } else if bps >= KIB {
        format!("{:.0} KB/s", bps / KIB)
    } else {
        format!("{bytes_per_sec} B/s")
    }
}

/// 组合 BLAKE3 校验阶段与传输路径的真实说明文本。
fn format_transfer_integrity(state: TransferState, path: TransportPathKind) -> String {
    let integrity = match state {
        TransferState::Queued => "等待独立 QUIC 批量流",
        TransferState::InProgress => "BLAKE3 实时校验中",
        TransferState::Paused => "传输已暂停",
        TransferState::Verifying => "BLAKE3 最终摘要校验中",
        TransferState::Completed => "BLAKE3 校验通过",
        TransferState::Cancelled => "任务已取消",
        TransferState::Failed => "传输失败",
    };
    let path_label = match path {
        TransportPathKind::DirectLan => "P2P Direct (LAN)",
        TransportPathKind::DirectWan => "P2P Direct (WAN)",
        TransportPathKind::Relay => "Relay (Encrypted)",
        TransportPathKind::Connecting => "Connecting",
    };
    format!("{integrity} · {path_label}")
}
