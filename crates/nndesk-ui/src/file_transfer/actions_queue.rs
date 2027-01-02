//! 双栏文件传输多选与批量队列操作（自 `file_transfer/actions.rs` 拆离）。
//!
//! @author kongweiguang


use std::sync::Arc;

use gpui_kit::Context;
use nndesk_domain::TransferId;

use crate::{
    console::NoticeKind,
    file_transfer::{
        FileTransferView,
        state::FilePaneSide,
    },
};


impl FileTransferView {
    pub(crate) fn toggle_entry_selection(
        &mut self,
        side: FilePaneSide,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        self.pane_mut(side).toggle_select(path);
        cx.notify();
    }

    /// 单击行时将该条目设为当前选中项。
    pub(crate) fn select_single_entry(
        &mut self,
        side: FilePaneSide,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        self.pane_mut(side).select_only(path);
        cx.notify();
    }

    /// 切换指定侧全选/取消全选。
    pub(crate) fn toggle_select_all(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        self.pane_mut(side).toggle_select_all();
        cx.notify();
    }

    /// 在后台线程将来源侧已勾选条目发送至对端当前目录（本机→远端上传，远端→本机下载），避免远端拨号与 RPC 阻塞主线程。
    pub(crate) fn send_selected_from(&mut self, source: FilePaneSide, cx: &mut Context<Self>) {
        let (selected, target_dir) = match source {
            FilePaneSide::Local => (
                self.local_pane.selected_list(),
                self.remote_pane.current_path.clone(),
            ),
            FilePaneSide::Remote => (
                self.remote_pane.selected_list(),
                self.local_pane.current_path.clone(),
            ),
        };
        if selected.is_empty() {
            self.show_notice(
                NoticeKind::Info,
                crate::i18n::t("tools.file_transfer.notice.select_first"),
                cx,
            );
            return;
        }
        if target_dir.is_empty() {
            self.show_notice(
                NoticeKind::Info,
                crate::i18n::t("tools.file_transfer.notice.enter_target_dir"),
                cx,
            );
            return;
        }

        self.show_notice(
            NoticeKind::Info,
            crate::i18n::t("tools.file_transfer.notice.starting_transfer"),
            cx,
        );

        let bridge = Arc::clone(&self.bridge);
        let device_id = self.device_id;

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let started = match source {
                        FilePaneSide::Local => {
                            bridge.start_file_upload_to_dir(device_id, selected, target_dir)
                        }
                        FilePaneSide::Remote => {
                            bridge.start_file_download_to_dir(device_id, selected, target_dir)
                        }
                    };
                    started.map(|items| (items.len(), bridge.transfers()))
                })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok((count, transfers)) => {
                    view.pane_mut(source).selected_paths.clear();
                    view.apply_transfer_snapshot(transfers, cx);
                    let count_str = count.to_string();
                    let label = match source {
                        FilePaneSide::Local => crate::i18n::tf(
                            "tools.file_transfer.notice.upload_queued",
                            &[("count", &count_str)],
                        ),
                        FilePaneSide::Remote => crate::i18n::tf(
                            "tools.file_transfer.notice.download_queued",
                            &[("count", &count_str)],
                        ),
                    };
                    view.show_notice(NoticeKind::Success, label, cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程暂停单条传输任务并刷新队列。
    pub(crate) fn pause_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.pause_transfer(id).map(|()| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(items) => view.apply_transfer_snapshot(items, cx),
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程恢复单条已暂停传输任务并刷新队列。
    pub(crate) fn resume_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.resume_transfer(id).map(|()| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(items) => view.apply_transfer_snapshot(items, cx),
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程取消单条传输任务并刷新队列。
    pub(crate) fn cancel_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.confirming_cancel_transfer = None;
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.cancel_transfer(id).map(|()| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(items) => {
                    view.apply_transfer_snapshot(items, cx);
                    view.show_notice(
                        NoticeKind::Info,
                        crate::i18n::t("tools.file_transfer.notice.cancelled"),
                        cx,
                    );
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程重试单条失败或已取消的传输任务并刷新队列，避免远端拨号与 RPC 阻塞 GPUI 主线程。
    pub(crate) fn retry_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.show_notice(
            NoticeKind::Info,
            crate::i18n::t("tools.file_transfer.notice.retrying"),
            cx,
        );

        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.retry_transfer(id).map(|_| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok(transfers) => {
                    view.seen_completed_transfers.remove(&id);
                    view.apply_transfer_snapshot(transfers, cx);
                    view.show_notice(
                        NoticeKind::Success,
                        crate::i18n::t("tools.file_transfer.notice.requeued"),
                        cx,
                    );
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 批量暂停全部进行中传输任务。
    pub(crate) fn pause_all_transfers(&mut self, cx: &mut Context<Self>) {
        match self.bridge.pause_all_transfers() {
            Ok(()) => {
                self.transfers = self.bridge.transfers();
                self.show_notice(
                    NoticeKind::Info,
                    crate::i18n::t("tools.file_transfer.notice.all_paused"),
                    cx,
                );
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 批量恢复全部已暂停传输任务。
    pub(crate) fn resume_all_transfers(&mut self, cx: &mut Context<Self>) {
        match self.bridge.resume_all_transfers() {
            Ok(()) => {
                self.transfers = self.bridge.transfers();
                self.show_notice(
                    NoticeKind::Info,
                    crate::i18n::t("tools.file_transfer.notice.all_resumed"),
                    cx,
                );
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 在后台线程批量取消全部未完结传输任务。
    pub(crate) fn cancel_all_transfers(&mut self, cx: &mut Context<Self>) {
        self.confirming_cancel_all = false;
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.cancel_all_transfers().map(|()| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(items) => {
                    view.apply_transfer_snapshot(items, cx);
                    view.show_notice(
                        NoticeKind::Info,
                        crate::i18n::t("tools.file_transfer.notice.all_cancelled"),
                        cx,
                    );
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 清除全部已完成/已取消/已失败的历史传输记录，并同步修剪已见完成任务集合。
    pub(crate) fn clear_finished_transfers(&mut self, cx: &mut Context<Self>) {
        match self.bridge.clear_finished_transfers() {
            Ok(()) => {
                self.transfers = self.bridge.transfers();
                self.seen_completed_transfers
                    .retain(|id| self.transfers.iter().any(|item| item.task.id == *id));
                self.show_notice(
                    NoticeKind::Info,
                    crate::i18n::t("tools.file_transfer.notice.cleared_finished"),
                    cx,
                );
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 复制传输路径到系统剪贴板并弹出结果提示。
    pub(crate) fn copy_transfer_path(&mut self, path: &str, cx: &mut Context<Self>) {
        match self.bridge.copy_to_clipboard(path) {
            Ok(()) => self.show_notice(
                NoticeKind::Success,
                crate::i18n::tf("tools.file_transfer.notice.copy_path_ok", &[("path", path)]),
                cx,
            ),
            Err(err) => self.show_notice(
                NoticeKind::Error,
                crate::i18n::tf(
                    "tools.file_transfer.notice.copy_path_failed",
                    &[("err", &err)],
                ),
                cx,
            ),
        }
    }

}
