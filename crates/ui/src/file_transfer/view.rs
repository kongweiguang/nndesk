//! 双栏文件传输独立窗口标题栏与 `Render` 实现（自 `file_transfer/mod.rs` 拆离）。
//!
//! @author kongweiguang

use super::state::FilePaneSide;

use gpui_kit::{
    AnyElement, Context, FontWeight, IntoElement, KeyDownEvent, MouseButton, Render, Role,
    TestSupportExt as _, Window, div, prelude::*, px,
};

use crate::{
    console::NoticeKind,
    session::input_bridge::current_local_os,
    theme::{
        ThemeTokens,
        ui_surface::{
            brand_mark, console_titlebar_budget, native_window_controls,
            visible_window_control_count,
        },
    },
    window_drag::WindowDragRegion,
};

use super::{FileTransferView, pane, queue};

/// 渲染独立文件传输窗口的 `40px` 自定义无框标题栏（对齐主控台风格与跨平台红绿灯/三键预算）：
/// 整条标题栏作为外层 `WindowDragRegion`，品牌、空白与边距均可拖；原生三键各自精确 `.occlude()` 保留点击，
/// 快捷跳转遮罩打开时通过 `overlay_blocked` 阻断拖动防止穿透。
fn render_titlebar(view: &FileTransferView, theme: ThemeTokens, window: &Window) -> AnyElement {
    let height = theme.metrics.titlebar_height;
    let overlay_blocked = view.local_quick_jump_open || view.remote_quick_jump_open;
    let budget = console_titlebar_budget(
        current_local_os(),
        f32::from(theme.metrics.window_control_width),
        visible_window_control_count(window),
    );

    WindowDragRegion::new("file-transfer-titlebar")
        .overlay_blocked(overlay_blocked)
        .h(height)
        .w_full()
        .flex_shrink_0()
        .pl(px(budget.left_inset_px()))
        .pr(px(budget.right_edge_padding_px()))
        .bg(theme.background)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .id("file-transfer-titlebar-brand")
                .flex()
                .items_center()
                .gap(px(9.0))
                .h_full()
                .flex_shrink_0()
                .child(brand_mark(20.0))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(crate::i18n::tf(
                            "tools.file_transfer.titlebar",
                            &[("device", &view.device_name)],
                        )),
                ),
        )
        .child(
            div()
                .id("file-transfer-titlebar-drag-space")
                .flex_1()
                .min_w(px(48.0))
                .h_full(),
        )
        .when(budget.show_right_controls(), |bar| {
            bar.child(native_window_controls(
                "file-transfer-win-ctrl",
                height,
                theme,
            ))
        })
        .into_any_element()
}

impl Render for FileTransferView {
    /// 组装无框标题栏、左右等分双栏文件浏览器、底部 `220px` 传输列表、快捷跳转点击遮罩与底部轻提示条。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_root_focus {
            self.pending_root_focus = false;
            window.focus(&self.focus_handle, cx);
        }
        let current_locale = crate::i18n::current_locale();
        if current_locale != self.last_locale {
            self.last_locale = current_locale;
            self.local_path_input.update(cx, |state, cx| {
                state.set_placeholder(
                    crate::i18n::t("tools.file_transfer.placeholder.enter_path"),
                    window,
                    cx,
                );
            });
            self.remote_path_input.update(cx, |state, cx| {
                state.set_placeholder(
                    crate::i18n::t("tools.file_transfer.placeholder.enter_path"),
                    window,
                    cx,
                );
            });
            self.local_new_folder_input.update(cx, |state, cx| {
                state.set_placeholder(
                    crate::i18n::t("tools.file_transfer.placeholder.local_new_folder"),
                    window,
                    cx,
                );
            });
            self.remote_new_folder_input.update(cx, |state, cx| {
                state.set_placeholder(
                    crate::i18n::t("tools.file_transfer.placeholder.remote_new_folder"),
                    window,
                    cx,
                );
            });
        }
        let theme = ThemeTokens::current(window, cx);
        let quick_jump_open = self.local_quick_jump_open || self.remote_quick_jump_open;

        div()
            .id("nndesk-file-transfer-window")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_click(cx.listener(|view, _, _, cx| {
                view.close_quick_jump(cx);
            }))
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.to_ascii_lowercase();
                if matches!(key.as_str(), "escape" | "esc") {
                    // IME 组字期间严禁由 Esc 取消路径编辑或新建文件夹输入。
                    let ime_active = (view.local_pane.editing_path
                        && crate::is_ime_composing(&view.local_path_input, window, cx))
                        || (view.remote_pane.editing_path
                            && crate::is_ime_composing(&view.remote_path_input, window, cx))
                        || (view.local_pane.creating_folder
                            && crate::is_ime_composing(&view.local_new_folder_input, window, cx))
                        || (view.remote_pane.creating_folder
                            && crate::is_ime_composing(&view.remote_new_folder_input, window, cx));
                    if ime_active {
                        return;
                    }
                    let mut handled = true;
                    if view.local_quick_jump_open || view.remote_quick_jump_open {
                        view.close_quick_jump(cx);
                    } else if view.confirming_cancel_transfer.take().is_some()
                        || std::mem::take(&mut view.confirming_cancel_all)
                    {
                        cx.notify();
                    } else if view.local_pane.editing_path {
                        view.cancel_path_edit(FilePaneSide::Local, true, window, cx);
                    } else if view.remote_pane.editing_path {
                        view.cancel_path_edit(FilePaneSide::Remote, true, window, cx);
                    } else if view.local_pane.creating_folder
                        && !view.local_pane.creating_folder_busy
                    {
                        view.local_pane.creating_folder = false;
                        cx.notify();
                    } else if view.remote_pane.creating_folder
                        && !view.remote_pane.creating_folder_busy
                    {
                        view.remote_pane.creating_folder = false;
                        cx.notify();
                    } else {
                        handled = false;
                    }
                    if handled {
                        window.focus(&view.focus_handle, cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }
            }))
            .child(render_titlebar(self, theme, window))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .child(pane::render_file_pane(self, FilePaneSide::Local, theme, cx))
                    .child(pane::render_file_pane(
                        self,
                        FilePaneSide::Remote,
                        theme,
                        cx,
                    )),
            )
            .child(queue::render_transfer_queue(self, theme, cx))
            .when(quick_jump_open, |root| {
                root.child(
                    div()
                        .id("ft-quick-jump-dismiss-backdrop")
                        .occlude()
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|view, _, window, cx| {
                                view.close_quick_jump(cx);
                                window.focus(&view.focus_handle, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.close_quick_jump(cx);
                            window.focus(&view.focus_handle, cx);
                            cx.stop_propagation();
                        })),
                )
            })
            .when_some(self.notice.clone(), |root, (_, kind, text)| {
                let tone = match kind {
                    NoticeKind::Info => crate::theme::ui_surface::ToastTone::Info,
                    NoticeKind::Success => crate::theme::ui_surface::ToastTone::Success,
                    NoticeKind::Error => crate::theme::ui_surface::ToastTone::Error,
                };
                let is_error = matches!(tone, crate::theme::ui_surface::ToastTone::Error);
                let close_cb = cx.listener(|view, _, _, cx| {
                    view.dismiss_notice(cx);
                });
                root.child(
                    crate::theme::ui_surface::render_toast_overlay_closable(
                        theme,
                        tone,
                        text.clone(),
                        16.0,
                        0.0,
                        0.0,
                        if is_error {
                            Some(("ft-notice-close", Box::new(close_cb)))
                        } else {
                            None
                        },
                    )
                    .id("ft-notice")
                    .test_support()
                    .role(if is_error { Role::Alert } else { Role::Status })
                    .aria_label(text),
                )
            })
    }
}
