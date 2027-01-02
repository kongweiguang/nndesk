//! 主控制台右下角轻量更新浮层的状态机适配器：
//! `kong_gpui_workbench::UpdatePanelController` 是唯一状态真值源，
//! 本模块不再持有任何重复影子字段，仅负责 NNDesk `UpdateStatusSnapshot` 的版本标签规范化与投影。
//!
//! @author kongweiguang

use kong_gpui_workbench::{UpdatePanelController, UpdatePanelState};

use crate::{
    bridge::{UpdatePhase, UpdateStatusSnapshot},
    console::settings_update::format_version_tag,
};

/// 主控制台轻量更新浮层的可见性与单阶段“稍后”收起记忆状态机（单一真值源：`UpdatePanelController`）。
#[derive(Clone, Debug, Default)]
pub struct UpdatePanelUiState {
    inner: UpdatePanelController,
}

impl UpdatePanelUiState {
    /// 按初始更新快照构造浮层状态。
    pub fn from_initial_snapshot(
        snapshot: &UpdateStatusSnapshot,
        suppress_auto_open: bool,
    ) -> Self {
        let mut state = Self::default();
        state.sync_with_snapshot(snapshot, suppress_auto_open);
        state
    }

    /// 返回更新浮层当前是否处于可见展开态。
    pub const fn is_open(&self) -> bool {
        self.inner.state().is_visible()
    }

    /// 返回当前是否正在浮层内执行用户主动发起的重试检查。
    pub const fn is_manual_check_in_progress(&self) -> bool {
        self.inner.active_manual_generation().is_some()
    }

    /// 返回当前已记录的“稍后”阶段抑制令牌。
    pub fn dismissed_token(&self) -> Option<&str> {
        self.inner.dismissed_token()
    }

    /// 一次性消费“浮层内主动重试检查后确认已是最新”提示标记。
    pub fn take_up_to_date_notice(&mut self) -> bool {
        self.inner.take_up_to_date_notice()
    }

    /// 标记用户在更新浮层内主动点击了「重试检查」。
    pub fn begin_manual_check_from_panel(&mut self) {
        let _ = self.inner.begin_manual_check();
    }

    /// 计算给定快照对应的阶段幂等令牌（与 `UpdatePanelController` 完全同源）。
    pub fn stage_token(snapshot: &UpdateStatusSnapshot) -> Option<String> {
        if !snapshot.has_titlebar_indicator() {
            return None;
        }
        UpdatePanelState::from_snapshot(&tagged_kong_snapshot(snapshot)).stage_token()
    }

    /// 与最新 `UpdateStatusSnapshot` 对齐浮层可见性，全部状态转移由 `UpdatePanelController` 驱动。
    pub fn sync_with_snapshot(
        &mut self,
        snapshot: &UpdateStatusSnapshot,
        suppress_auto_open: bool,
    ) {
        if !snapshot.configured {
            self.inner.dismiss();
            return;
        }
        if matches!(snapshot.phase, UpdatePhase::Checking) {
            if self.is_manual_check_in_progress() && suppress_auto_open {
                self.inner.dismiss();
            }
            return;
        }
        let kong_snap = tagged_kong_snapshot(snapshot);
        self.inner.sync_snapshot(&kong_snap, suppress_auto_open);
        // `UpdatePanelController::sync_snapshot` 会将 `UpToDate` 映射为非隐藏的横幅态，
        // 主控制台浮层在确认“已是最新”后立即收起并保留 `pending_up_to_date_notice` 供一次性 Toast 消费。
        if matches!(
            self.inner.state(),
            UpdatePanelState::UpToDate { .. } | UpdatePanelState::Restoring
        ) {
            self.inner.set_state(UpdatePanelState::Hidden);
        }
    }

    /// 用户点击「稍后」、右上角 `×` 或按 `Esc` 收起浮层。
    pub fn dismiss(&mut self, _snapshot: &UpdateStatusSnapshot) {
        self.inner.dismiss();
    }

    /// 响应顶栏「更新」快捷图标点击。
    pub fn toggle_from_titlebar(&mut self, snapshot: &UpdateStatusSnapshot) {
        if !snapshot.has_titlebar_indicator() {
            self.inner.dismiss();
            return;
        }
        if self.is_open() {
            self.inner.dismiss();
        } else {
            let next = UpdatePanelState::from_snapshot(&tagged_kong_snapshot(snapshot));
            self.inner.set_state(next);
        }
    }
}

/// 将 `UpdateStatusSnapshot` 投影为 `kong_updater` 快照，并统一规范化候选版本号前缀（单 `v`）。
fn tagged_kong_snapshot(
    snapshot: &UpdateStatusSnapshot,
) -> nndesk_core::ports::update::KongUpdateStatusSnapshot {
    let mut normalized = snapshot.clone();
    match &mut normalized.phase {
        UpdatePhase::Available { version, .. }
        | UpdatePhase::Downloading { version, .. }
        | UpdatePhase::ReadyToInstall { version, .. }
        | UpdatePhase::Installing { version } => {
            *version = format_version_tag(version);
        }
        UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate { .. } => {}
        UpdatePhase::Error { message } => {
            *message = message.trim().to_owned();
        }
    }
    normalized.to_kong_snapshot()
}
