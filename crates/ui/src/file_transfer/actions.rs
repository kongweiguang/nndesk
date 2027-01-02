//! 双栏文件传输窗口业务动作与异步目录导航：列目录、后退/上级、行内建目录、多选发送与批量传输控制。
//!
//! 拆分自 `file_transfer/mod.rs`，保持视图定义与业务编排清晰高内聚。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::{Context, Focusable as _, Window};

use crate::{
    console::NoticeKind,
    file_transfer::{
        FileTransferView,
        state::{FilePaneSide, FilePaneState, normalize_manual_path_input},
    },
};

impl FileTransferView {
    /// 展示窗口底部轻提示条：普通/成功提示按代次自动过期；错误提示通过 `ToastItem` 策略强制粘滞直到手动关闭。
    pub(crate) fn show_notice(
        &mut self,
        kind: NoticeKind,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        let severity = match kind {
            NoticeKind::Info => kong_gpui_primitives::ToastSeverity::Info,
            NoticeKind::Success => kong_gpui_primitives::ToastSeverity::Success,
            NoticeKind::Error => kong_gpui_primitives::ToastSeverity::Error,
        };
        let item = kong_gpui_primitives::ToastItem::new(severity, text.clone())
            .timeout(crate::console::CONSOLE_NOTICE_DURATION);
        let should_autohide = item.effective_autohide();
        self.notice_generation = self.notice_generation.saturating_add(1);
        let generation = self.notice_generation;
        self.notice = Some((generation, kind, text));
        if should_autohide {
            let delay = item
                .effective_timeout(crate::console::CONSOLE_NOTICE_DURATION)
                .unwrap_or(Duration::from_millis(2800));
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                let _ = this.update(cx, |view, cx| {
                    if view.notice.as_ref().is_some_and(|n| n.0 == generation) {
                        view.notice = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// 手动关闭文件传输窗口底部轻提示（用于粘滞错误提示）。
    pub(crate) fn dismiss_notice(&mut self, cx: &mut Context<Self>) {
        if self.notice.take().is_some() {
            cx.notify();
        }
    }

    /// 异步加载指定侧的目录或「此电脑」根列表，递增窗格导航代次并丢弃晚到的过期回执，避免阻塞 GPUI 主渲染线程。
    pub(crate) fn navigate_to(
        &mut self,
        side: FilePaneSide,
        target_path: String,
        push_history: bool,
        cx: &mut Context<Self>,
    ) {
        let req_gen = self.pane_mut(side).begin_navigation();
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        let device_id = self.device_id;
        let path_for_bg = target_path.clone();
        let is_root = target_path.is_empty();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match side {
                        FilePaneSide::Local => {
                            if is_root {
                                bridge.list_local_roots()
                            } else {
                                bridge.list_local_dir(&path_for_bg)
                            }
                        }
                        FilePaneSide::Remote => {
                            if is_root {
                                bridge.list_remote_roots(device_id)
                            } else {
                                bridge.list_remote_dir(device_id, &path_for_bg)
                            }
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(listing) => {
                        if req_gen != view.pane(side).nav_generation {
                            return;
                        }
                        if is_root {
                            match side {
                                FilePaneSide::Local => view.local_roots = listing.entries.clone(),
                                FilePaneSide::Remote => view.remote_roots = listing.entries.clone(),
                            }
                        }
                        view.pane_mut(side).apply_listing_for_generation(
                            req_gen,
                            listing,
                            push_history,
                        );
                    }
                    Err(err) => {
                        if !view.pane_mut(side).apply_error_for_generation(req_gen, err) {
                            return;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 返回指定侧的上一条历史浏览路径。
    pub(crate) fn go_back(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        if let Some(target) = self.pane_mut(side).pop_back_target() {
            self.navigate_to(side, target, false, cx);
        }
    }

    /// 返回指定侧的父目录或「此电脑」根视图。
    pub(crate) fn go_up(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        if let Some(target) = self.pane(side).up_target() {
            self.navigate_to(side, target, true, cx);
        }
    }

    /// 刷新指定侧当前目录快照，并自动递增窗格导航代次使在途旧请求失效。
    pub(crate) fn refresh_pane(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        let current = self.pane(side).current_path.clone();
        self.navigate_to(side, current, false, cx);
    }

    /// 清除指定侧窗格最近一次目录加载错误，立即恢复显示当前已缓存目录列表。
    pub(crate) fn clear_pane_error(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        self.pane_mut(side).error = None;
        cx.notify();
    }

    /// 切换指定侧路径栏快捷跳转下拉显隐，关闭对侧下拉与两侧路径编辑态，并确保窗口根焦点就绪以支持 `Esc` 关闭。
    pub(crate) fn toggle_quick_jump(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.local_pane.editing_path = false;
        self.remote_pane.editing_path = false;
        match side {
            FilePaneSide::Local => {
                self.local_quick_jump_open = !self.local_quick_jump_open;
                self.remote_quick_jump_open = false;
            }
            FilePaneSide::Remote => {
                self.remote_quick_jump_open = !self.remote_quick_jump_open;
                self.local_quick_jump_open = false;
            }
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// 进入指定侧路径栏手动编辑态：收起下拉、退出对侧编辑、预填并全选当前路径以便覆盖输入。
    pub(crate) fn begin_path_edit(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.local_quick_jump_open = false;
        self.remote_quick_jump_open = false;
        let other = match side {
            FilePaneSide::Local => FilePaneSide::Remote,
            FilePaneSide::Remote => FilePaneSide::Local,
        };
        self.pane_mut(other).editing_path = false;
        self.pane_mut(side).editing_path = true;

        let current_path = self.pane(side).current_path.clone();
        let input = match side {
            FilePaneSide::Local => &self.local_path_input,
            FilePaneSide::Remote => &self.remote_path_input,
        };
        input.update(cx, |state, cx| {
            state.set_value(current_path, window, cx);
            state.select_all(window, cx);
        });
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// 退出指定侧路径栏手动编辑态；失焦触发时传 `restore_focus = false`，避免抢走用户刚点击控件的焦点。
    pub(crate) fn cancel_path_edit(
        &mut self,
        side: FilePaneSide,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.pane(side).editing_path {
            return;
        }
        self.pane_mut(side).editing_path = false;
        if restore_focus {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    /// 归一化并提交指定侧路径栏输入，先退出编辑态并将焦点交还根视图以保证后续 `Blur` 幂等。
    pub(crate) fn submit_path_input(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = match side {
            FilePaneSide::Local => &self.local_path_input,
            FilePaneSide::Remote => &self.remote_path_input,
        };
        let raw = input.read(cx).value().to_string();
        let normalized = normalize_manual_path_input(&raw);
        self.pane_mut(side).editing_path = false;
        window.focus(&self.focus_handle, cx);
        self.navigate_to(side, normalized, true, cx);
    }

    /// 关闭两侧全部快捷跳转浮层菜单。
    pub(crate) fn close_quick_jump(&mut self, cx: &mut Context<Self>) {
        if self.local_quick_jump_open || self.remote_quick_jump_open {
            self.local_quick_jump_open = false;
            self.remote_quick_jump_open = false;
            cx.notify();
        }
    }

    /// 展开或收起指定侧的行内新建文件夹输入条，展开时立即聚焦输入框、收起时将焦点交还根视图。
    pub(crate) fn toggle_new_folder_bar(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane(side).is_at_root() || self.pane(side).creating_folder_busy {
            return;
        }
        let next = !self.pane(side).creating_folder;
        self.pane_mut(side).creating_folder = next;
        if next {
            let input = match side {
                FilePaneSide::Local => &self.local_new_folder_input,
                FilePaneSide::Remote => &self.remote_new_folder_input,
            };
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
            let focus = input.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    /// 取消行内新建文件夹输入状态并将焦点安全交还窗口根节点。
    pub(crate) fn cancel_new_folder(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane(side).creating_folder_busy {
            return;
        }
        self.pane_mut(side).creating_folder = false;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// 在后台线程创建指定侧当前目录下的新文件夹，避免远端 RPC 阻塞 GPUI 主线程；
    /// 通过 `creating_folder_busy` 防止在途重复提交，成功后自动刷新目录并收起输入条。
    pub(crate) fn submit_new_folder(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        if self.pane(side).creating_folder_busy {
            return;
        }
        let parent_path = self.pane(side).current_path.clone();
        if parent_path.is_empty() {
            self.show_notice(
                NoticeKind::Error,
                crate::i18n::t("tools.file_transfer.notice.enter_dir_first"),
                cx,
            );
            return;
        }
        let input = match side {
            FilePaneSide::Local => &self.local_new_folder_input,
            FilePaneSide::Remote => &self.remote_new_folder_input,
        };
        let folder_name = input.read(cx).value().trim().to_owned();
        if folder_name.is_empty() {
            self.show_notice(
                NoticeKind::Error,
                crate::i18n::t("tools.file_transfer.notice.folder_name_empty"),
                cx,
            );
            return;
        }

        self.pane_mut(side).creating_folder_busy = true;
        let pending_notice = match side {
            FilePaneSide::Local => crate::i18n::t("tools.file_transfer.notice.creating_local_dir"),
            FilePaneSide::Remote => {
                crate::i18n::t("tools.file_transfer.notice.creating_remote_dir")
            }
        };
        self.show_notice(NoticeKind::Info, pending_notice, cx);

        let bridge = Arc::clone(&self.bridge);
        let device_id = self.device_id;
        let parent_for_bg = parent_path.clone();
        let name_for_bg = folder_name.clone();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match side {
                        FilePaneSide::Local => {
                            bridge.create_local_dir(&parent_for_bg, &name_for_bg)
                        }
                        FilePaneSide::Remote => {
                            bridge.create_remote_dir(device_id, &parent_for_bg, &name_for_bg)
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.pane_mut(side).creating_folder_busy = false;
                match result {
                    Ok(_) => {
                        if view.pane(side).current_path == parent_path {
                            view.pane_mut(side).creating_folder = false;
                            view.pending_root_focus = true;
                            view.refresh_pane(side, cx);
                        }
                        view.show_notice(
                            NoticeKind::Success,
                            crate::i18n::tf(
                                "tools.file_transfer.notice.folder_created",
                                &[("name", &folder_name)],
                            ),
                            cx,
                        );
                    }
                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                }
            });
        })
        .detach();
    }

    /// 切换指定侧单条目录项勾选态。
    pub(super) fn pane(&self, side: FilePaneSide) -> &FilePaneState {
        match side {
            FilePaneSide::Local => &self.local_pane,
            FilePaneSide::Remote => &self.remote_pane,
        }
    }

    /// 返回指定侧文件窗格可变引用。
    pub(super) fn pane_mut(&mut self, side: FilePaneSide) -> &mut FilePaneState {
        match side {
            FilePaneSide::Local => &mut self.local_pane,
            FilePaneSide::Remote => &mut self.remote_pane,
        }
    }
}
