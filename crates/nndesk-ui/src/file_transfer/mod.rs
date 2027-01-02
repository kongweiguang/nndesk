//! 独立双栏文件传输窗口视图：左栏本机浏览、右栏远端浏览、底部 `220px` 传输列表与自绘无框标题栏。
//!
//! 严禁在界面层直接访问 `std::fs` 或网络，全部本机/远端列目录、新建目录与上传下载任务均通过 `UiAppBridge` 解耦执行。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc, time::Duration};

use gpui_kit::{
    Context, Entity, FocusHandle, Subscription, Window,
    component::input::{InputEvent, InputState},
    prelude::*,
};
use nndesk_application::ports::storage::ThemePreference;
use nndesk_domain::{DeviceId, TransferDirection, TransferId, TransferState};

use crate::{
    bridge::{RemoteFsEntry, TransferProgressItem, UiAppBridge},
    console::NoticeKind,
    theme::{
        ActiveThemePreferences, apply_theme_preference,
    },
};

mod actions;
mod actions_queue;
pub mod pane;
mod pane_bars;
mod pane_table;
pub mod queue;
mod queue_row;
pub mod state;
mod view;

pub use state::{FilePaneSide, FilePaneState};

/// 独立双栏文件传输窗口根视图，面向 `UiAppBridge` 维护本机/远端目录状态与底部传输队列快照。
pub struct FileTransferView {
    pub(crate) device_id: DeviceId,
    pub(crate) device_name: String,
    pub(crate) local_hostname: String,
    pub(crate) bridge: Arc<dyn UiAppBridge>,
    pub(crate) theme_prefs: ActiveThemePreferences,
    pub(crate) local_pane: FilePaneState,
    pub(crate) remote_pane: FilePaneState,
    pub(crate) local_roots: Vec<RemoteFsEntry>,
    pub(crate) remote_roots: Vec<RemoteFsEntry>,
    pub(crate) local_quick_jump_open: bool,
    pub(crate) remote_quick_jump_open: bool,
    pub(crate) local_path_input: Entity<InputState>,
    pub(crate) remote_path_input: Entity<InputState>,
    pub(crate) local_new_folder_input: Entity<InputState>,
    pub(crate) remote_new_folder_input: Entity<InputState>,
    pub(crate) transfers: Vec<TransferProgressItem>,
    pub(crate) confirming_cancel_transfer: Option<TransferId>,
    pub(crate) confirming_cancel_all: bool,
    pub(crate) seen_completed_transfers: HashSet<TransferId>,
    pub(crate) notice: Option<(u64, NoticeKind, String)>,
    pub(crate) notice_generation: u64,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) pending_root_focus: bool,
    pub(crate) last_locale: crate::i18n::Locale,
    _appearance_sub: Subscription,
    _input_subs: Vec<Subscription>,
}

impl FileTransferView {
    /// 创建独立双栏文件传输窗口，应用主控制台同步的主题偏好、聚焦根焦点句柄并立即加载本机与远端「此电脑」根视图。
    pub fn new(
        device_id: DeviceId,
        device_name: String,
        bridge: Arc<dyn UiAppBridge>,
        theme_prefs: ActiveThemePreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        window.focus(&focus_handle, cx);
        apply_theme_preference(
            theme_prefs.preference,
            theme_prefs.reduce_motion,
            window.appearance(),
            cx,
        );

        let local_hostname = bridge.local_hostname();
        let transfers = bridge.transfers();
        let seen_completed_transfers: HashSet<TransferId> = transfers
            .iter()
            .filter(|item| item.task.state == TransferState::Completed)
            .map(|item| item.task.id)
            .collect();

        let last_locale = crate::i18n::current_locale();
        let local_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("tools.file_transfer.placeholder.enter_path"))
        });
        let remote_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("tools.file_transfer.placeholder.enter_path"))
        });
        let local_new_folder_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t(
                "tools.file_transfer.placeholder.local_new_folder",
            ))
        });
        let remote_new_folder_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t(
                "tools.file_transfer.placeholder.remote_new_folder",
            ))
        });

        let local_path_sub = cx.subscribe_in(
            &local_path_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } if !crate::is_ime_composing(input, window, cx) => {
                    view.submit_path_input(FilePaneSide::Local, window, cx);
                }
                // 切到其他应用（如资源管理器复制路径）时窗口也会派发 Blur，仅窗口仍激活时退出编辑态。
                InputEvent::Blur if window.is_window_active() => {
                    view.cancel_path_edit(FilePaneSide::Local, false, window, cx);
                }
                _ => {}
            },
        );
        let remote_path_sub = cx.subscribe_in(
            &remote_path_input,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } if !crate::is_ime_composing(input, window, cx) => {
                    view.submit_path_input(FilePaneSide::Remote, window, cx);
                }
                InputEvent::Blur if window.is_window_active() => {
                    view.cancel_path_edit(FilePaneSide::Remote, false, window, cx);
                }
                _ => {}
            },
        );

        let local_mkdir_sub = cx.subscribe_in(
            &local_new_folder_input,
            window,
            |view, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && !crate::is_ime_composing(input, window, cx)
                {
                    view.submit_new_folder(FilePaneSide::Local, cx);
                }
            },
        );
        let remote_mkdir_sub = cx.subscribe_in(
            &remote_new_folder_input,
            window,
            |view, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && !crate::is_ime_composing(input, window, cx)
                {
                    view.submit_new_folder(FilePaneSide::Remote, cx);
                }
            },
        );

        let appearance_sub = cx.observe_window_appearance(window, |view, window, cx| {
            if view.theme_prefs.preference == ThemePreference::System {
                apply_theme_preference(
                    ThemePreference::System,
                    view.theme_prefs.reduce_motion,
                    window.appearance(),
                    cx,
                );
                cx.notify();
            }
        });

        let mut view = Self {
            device_id,
            device_name,
            local_hostname,
            bridge,
            theme_prefs,
            local_pane: FilePaneState::new(),
            remote_pane: FilePaneState::new(),
            local_roots: Vec::new(),
            remote_roots: Vec::new(),
            local_quick_jump_open: false,
            remote_quick_jump_open: false,
            local_path_input,
            remote_path_input,
            local_new_folder_input,
            remote_new_folder_input,
            transfers,
            confirming_cancel_transfer: None,
            confirming_cancel_all: false,
            seen_completed_transfers,
            notice: None,
            notice_generation: 0,
            focus_handle,
            pending_root_focus: false,
            last_locale,
            _appearance_sub: appearance_sub,
            _input_subs: vec![
                local_path_sub,
                remote_path_sub,
                local_mkdir_sub,
                remote_mkdir_sub,
            ],
        };

        view.navigate_to(FilePaneSide::Local, String::new(), false, cx);
        view.navigate_to(FilePaneSide::Remote, String::new(), false, cx);
        view.start_transfer_poll_loop(cx);
        view
    }

    /// 响应主控制台主题或减动效偏好变化，保持独立文件传输窗口明暗视觉一致。
    pub fn sync_theme(
        &mut self,
        prefs: ActiveThemePreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.theme_prefs = prefs;
        apply_theme_preference(
            prefs.preference,
            prefs.reduce_motion,
            window.appearance(),
            cx,
        );
        cx.notify();
    }

    /// 从 `UiAppBridge` 刷新底部传输任务队列快照；若检测到新完成的传输任务则自动刷新目标侧非根目录。
    pub fn refresh_transfers(&mut self, cx: &mut Context<Self>) {
        let next = self.bridge.transfers();
        self.apply_transfer_snapshot(next, cx);
    }

    /// 应用最新传输任务快照：记录新进入 `Completed` 态的任务并自动刷新对应目标侧（上传刷远端、下载刷本机）非根目录。
    pub(crate) fn apply_transfer_snapshot(
        &mut self,
        next: Vec<TransferProgressItem>,
        cx: &mut Context<Self>,
    ) {
        let mut refresh_local = false;
        let mut refresh_remote = false;
        for item in &next {
            if item.task.state == TransferState::Completed
                && self.seen_completed_transfers.insert(item.task.id)
            {
                match item.task.direction {
                    TransferDirection::Upload => refresh_remote = true,
                    TransferDirection::Download => refresh_local = true,
                }
            }
        }

        let changed = next != self.transfers;
        if changed {
            self.transfers = next;
        }

        let mut refreshed = false;
        if refresh_remote && !self.remote_pane.is_at_root() {
            self.refresh_pane(FilePaneSide::Remote, cx);
            refreshed = true;
        }
        if refresh_local && !self.local_pane.is_at_root() {
            self.refresh_pane(FilePaneSide::Local, cx);
            refreshed = true;
        }

        if changed && !refreshed {
            cx.notify();
        }
    }

    /// 启动轻量级定时轮询以实时刷新传输进度条与速率，窗口销毁后通过弱引用自动停止。
    fn start_transfer_poll_loop(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(450))
                    .await;
                let alive = this
                    .update(cx, |view, cx| {
                        view.refresh_transfers(cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }
}

