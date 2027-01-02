//! 文件窗格辅助栏：服务权限提示、快捷跳转菜单与新建文件夹栏（自 `file_transfer/pane.rs` 拆离）。
//!
//! @author kongweiguang

//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, MouseButton, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::RemoteFsEntry,
    file_transfer::{FileTransferView, pane_table::icon_for_fs_entry, state::FilePaneSide},
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
    },
};

/// 渲染远端系统服务隔离模式下的克制只读说明条，解释根视图仅列出用户/公共目录而非缺失磁盘。
pub(super) fn render_remote_service_scope_hint(theme: ThemeTokens) -> AnyElement {
    div()
        .id("ft-remote-service-scope-hint")
        .flex_shrink_0()
        .px(px(10.0))
        .py(px(5.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .items_center()
        .gap(px(6.0))
        .tooltip(|window, cx| {
            Tooltip::new(crate::i18n::t(
                "tools.file_transfer.hint.remote_service_scope",
            ))
            .build(window, cx)
        })
        .child(
            Icon::new(IconName::Info)
                .size(px(12.5))
                .text_color(theme.muted)
                .flex_shrink_0(),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(11.0))
                .text_color(theme.muted)
                .truncate()
                .child(crate::i18n::t(
                    "tools.file_transfer.hint.remote_service_scope",
                )),
        )
        .into_any_element()
}

/// 渲染路径栏下方的快捷跳转浮层菜单（「此电脑」+ 已缓存的盘符与常用目录）。
pub(super) fn render_quick_jump_menu(
    side: FilePaneSide,
    roots: &[RemoteFsEntry],
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let prefix = side.id_prefix();
    let mut surface = div()
        .id(SharedString::from(format!("ft-{prefix}-quick-jump-list")))
        .flex()
        .flex_col()
        .max_h(px(280.0))
        .overflow_y_scroll()
        .child(
            menu_item_row(
                SharedString::from(format!("ft-{prefix}-jump-root")),
                theme,
                IconName::Monitor,
                crate::i18n::t("tools.file_transfer.path.this_pc"),
                None,
                false,
                false,
            )
            .on_click(cx.listener(move |view, _, _, cx| {
                view.close_quick_jump(cx);
                view.navigate_to(side, String::new(), true, cx);
            })),
        );

    if !roots.is_empty() {
        surface = surface.child(popup_divider(theme));
        for (idx, root) in roots.iter().enumerate() {
            let target_path = root.path.clone();
            let icon = icon_for_fs_entry(root);
            surface = surface.child(
                menu_item_row(
                    SharedString::from(format!("ft-{prefix}-jump-{idx}")),
                    theme,
                    icon,
                    root.name.clone(),
                    None,
                    false,
                    false,
                )
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.close_quick_jump(cx);
                    view.navigate_to(side, target_path.clone(), true, cx);
                })),
            );
        }
    }

    div()
        .id(SharedString::from(format!(
            "ft-{prefix}-quick-jump-popover"
        )))
        .occlude()
        .pt(px(4.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(popup_surface(theme, px(248.0)).child(surface))
        .into_any_element()
}

/// 渲染行内紧凑新建文件夹输入条（名称输入框 + 确认/取消按钮，创建在途时自动禁用防重提交）。
pub(super) fn render_new_folder_bar(
    view: &FileTransferView,
    side: FilePaneSide,
    theme: ThemeTokens,
    cx: &mut Context<FileTransferView>,
) -> AnyElement {
    let prefix = side.id_prefix();
    let (input_entity, busy) = match side {
        FilePaneSide::Local => (
            &view.local_new_folder_input,
            view.local_pane.creating_folder_busy,
        ),
        FilePaneSide::Remote => (
            &view.remote_new_folder_input,
            view.remote_pane.creating_folder_busy,
        ),
    };

    div()
        .id(SharedString::from(format!("ft-{prefix}-new-folder-bar")))
        .flex_shrink_0()
        .px(px(10.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(
            Icon::new(IconName::FolderPlus)
                .size(px(14.0))
                .text_color(theme.accent),
        )
        .child(div().flex_1().min_w_0().child(Input::new(input_entity)))
        .child(
            Button::new(SharedString::from(format!("ft-{prefix}-mkdir-confirm")))
                .primary()
                .xsmall()
                .disabled(busy)
                .label(if busy {
                    crate::i18n::t("tools.file_transfer.action.creating")
                } else {
                    crate::i18n::t("tools.file_transfer.action.create")
                })
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.submit_new_folder(side, cx);
                })),
        )
        .child(
            Button::new(SharedString::from(format!("ft-{prefix}-mkdir-cancel")))
                .ghost()
                .xsmall()
                .disabled(busy)
                .label(crate::i18n::t("tools.file_transfer.action.cancel"))
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.cancel_new_folder(side, window, cx);
                })),
        )
        .into_any_element()
}
