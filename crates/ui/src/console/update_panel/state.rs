//! 主控制台右下角轻量更新浮层的状态机适配器：
//! 核心状态、抑制令牌与重试检查逻辑已统一委托 `kong_gpui_workbench::UpdatePanelController`，
//! 本模块保留 NNDesk `UpdatePhase` / `UpdateStatusSnapshot` 快照契约与既有方法签名。
//!
//! @author kongweiguang

use kong_gpui_workbench::UpdatePanelController;

use crate::{
    bridge::{UpdatePhase, UpdateStatusSnapshot},
    console::settings_update::format_version_tag,
};

/// 主控制台轻量更新浮层的可见性与单阶段“稍后”收起记忆状态机。
#[derive(Clone, Debug, Default)]
pub struct UpdatePanelUiState {
    inner: UpdatePanelController,
    open: bool,
    dismissed_token: Option<String>,
    keep_open_during_check: bool,
    pending_up_to_date_notice: bool,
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
        self.open
    }

    /// 返回当前是否正在浮层内执行用户主动发起的重试检查。
    pub const fn is_manual_check_in_progress(&self) -> bool {
        self.keep_open_during_check
    }

    /// 返回当前已记录的“稍后”阶段抑制令牌。
    pub fn dismissed_token(&self) -> Option<&str> {
        self.dismissed_token.as_deref()
    }

    /// 一次性消费“浮层内主动重试检查后确认已是最新”提示标记。
    pub fn take_up_to_date_notice(&mut self) -> bool {
        let _ = self.inner.take_up_to_date_notice();
        std::mem::take(&mut self.pending_up_to_date_notice)
    }

    /// 标记用户在更新浮层内主动点击了「重试检查」。
    pub fn begin_manual_check_from_panel(&mut self) {
        let _ = self.inner.begin_manual_check();
        self.keep_open_during_check = true;
        self.pending_up_to_date_notice = false;
        self.dismissed_token = None;
        self.open = true;
    }

    /// 计算给定快照对应的阶段幂等令牌。
    pub fn stage_token(snapshot: &UpdateStatusSnapshot) -> Option<String> {
        if !snapshot.has_titlebar_indicator() {
            return None;
        }
        match &snapshot.phase {
            UpdatePhase::Available { version, .. } => {
                Some(format!("available:{}", format_version_tag(version)))
            }
            UpdatePhase::Downloading { version, .. } => {
                Some(format!("downloading:{}", format_version_tag(version)))
            }
            UpdatePhase::ReadyToInstall { version, .. } => {
                Some(format!("ready:{}", format_version_tag(version)))
            }
            UpdatePhase::Installing { version } => {
                Some(format!("installing:{}", format_version_tag(version)))
            }
            UpdatePhase::Error { message } => Some(format!("error:{}", message.trim())),
            UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate { .. } => None,
        }
    }

    /// 与最新 `UpdateStatusSnapshot` 对齐浮层可见性（同步投影至 `UpdatePanelController`）。
    pub fn sync_with_snapshot(
        &mut self,
        snapshot: &UpdateStatusSnapshot,
        suppress_auto_open: bool,
    ) {
        self.inner
            .sync_snapshot(&snapshot.to_kong_snapshot(), suppress_auto_open);
        if matches!(snapshot.phase, UpdatePhase::Checking) && self.keep_open_during_check {
            self.open = !suppress_auto_open;
            return;
        }
        if matches!(snapshot.phase, UpdatePhase::UpToDate { .. }) && self.keep_open_during_check {
            self.keep_open_during_check = false;
            self.open = false;
            self.dismissed_token = None;
            self.pending_up_to_date_notice = true;
            return;
        }
        self.keep_open_during_check = false;

        let Some(token) = Self::stage_token(snapshot) else {
            self.open = false;
            self.dismissed_token = None;
            return;
        };
        if self.dismissed_token.as_deref() == Some(token.as_str()) {
            self.open = false;
            return;
        }
        self.dismissed_token = None;
        let should_auto_open = matches!(
            snapshot.phase,
            UpdatePhase::Available { .. }
                | UpdatePhase::ReadyToInstall { .. }
                | UpdatePhase::Error { .. }
        );
        if suppress_auto_open && should_auto_open {
            self.dismissed_token = Some(token);
            return;
        }
        if !self.open && should_auto_open {
            self.open = true;
        }
    }

    /// 用户点击「稍后」、右上角 `×` 或按 `Esc` 收起浮层。
    pub fn dismiss(&mut self, snapshot: &UpdateStatusSnapshot) {
        self.inner.dismiss();
        self.keep_open_during_check = false;
        self.dismissed_token = Self::stage_token(snapshot);
        self.open = false;
    }

    /// 响应顶栏「更新」快捷图标点击。
    pub fn toggle_from_titlebar(&mut self, snapshot: &UpdateStatusSnapshot) {
        if !snapshot.has_titlebar_indicator() {
            self.inner.dismiss();
            self.open = false;
            self.keep_open_during_check = false;
            return;
        }
        if self.open {
            self.dismiss(snapshot);
        } else {
            self.dismissed_token = None;
            self.open = true;
        }
    }
}
