//! 主控制台右下角轻量更新浮层的纯状态机（与渲染解耦，便于单元测试与跨视图共享）。
//!
//! 设计原因与闭环约束：
//! - 支持“发现新版 / 下载就绪 / 异常”自动浮出，“稍后 / Esc”记录单阶段幂等抑制令牌且保留顶栏「更新」图标；
//! - 若用户已在「设置 → 关于」页看到当前阶段（`suppress_auto_open == true`），自动登记 `dismissed_token`，
//!   避免切回「我的设备」后右下角再次重复弹出打扰；
//! - 用户在浮层内主动点击「重试检查」时通过 `keep_open_during_check` 在 `Checking` 阶段维持浮层展开，
//!   避免浮层瞬间蒸发；若检查落入 `UpToDate`，自动收起浮层并抛出一次性 `UpToDate` 成功反馈标记供视图展示 Toast。
//!
//! @author kongweiguang

use crate::{
    bridge::{UpdatePhase, UpdateStatusSnapshot},
    console::settings_update::format_version_tag,
};

/// 主控制台轻量更新浮层的可见性与单阶段“稍后”收起记忆状态机。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpdatePanelUiState {
    open: bool,
    dismissed_token: Option<String>,
    keep_open_during_check: bool,
    pending_up_to_date_notice: bool,
}

impl UpdatePanelUiState {
    /// 按初始更新快照构造浮层状态（启动即命中待提示更新且未停留在「设置 → 关于」时自动展开）。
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

    /// 返回当前已记录的“稍后”阶段抑制令牌（仅用于状态诊断与测试断言）。
    pub fn dismissed_token(&self) -> Option<&str> {
        self.dismissed_token.as_deref()
    }

    /// 一次性消费“浮层内主动重试检查后确认已是最新”提示标记，供主控台展示成功 Toast 闭环。
    pub fn take_up_to_date_notice(&mut self) -> bool {
        std::mem::take(&mut self.pending_up_to_date_notice)
    }

    /// 标记用户在更新浮层内主动点击了「重试检查」，确保 `Checking` 阶段浮层保持展开不蒸发。
    pub fn begin_manual_check_from_panel(&mut self) {
        self.keep_open_during_check = true;
        self.pending_up_to_date_notice = false;
        self.dismissed_token = None;
        self.open = true;
    }

    /// 计算给定快照对应的阶段幂等令牌（下载阶段故意不包含实时字节数，保证点“后台下载”收起后不被进度刷新重新弹开）。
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

    /// 与最新 `UpdateStatusSnapshot` 对齐浮层可见性：
    /// - 浮层内主动重试检查处于 `Checking` 期间保持展开；检查落地为 `UpToDate` 时自动收起并标记成功提示；
    /// - 在「设置 → 关于」完整页面已看过可自动弹窗阶段时，登记 `dismissed_token` 避免切回设备页后再次弹窗；
    /// - 阶段推进（例如后台下载完成进入 `ReadyToInstall` 或发现更高版本）时自动解除旧令牌并重新浮出提醒。
    pub fn sync_with_snapshot(
        &mut self,
        snapshot: &UpdateStatusSnapshot,
        suppress_auto_open: bool,
    ) {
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

    /// 用户点击「稍后」、右上角 `×` 或按 `Esc` 收起浮层：记录当前阶段令牌，保留顶栏更新图标常亮可再次点开。
    pub fn dismiss(&mut self, snapshot: &UpdateStatusSnapshot) {
        self.keep_open_during_check = false;
        self.dismissed_token = Self::stage_token(snapshot);
        self.open = false;
    }

    /// 响应顶栏「更新」快捷图标点击：未展开时清除抑制令牌并唤出浮层，已展开时收起浮层。
    pub fn toggle_from_titlebar(&mut self, snapshot: &UpdateStatusSnapshot) {
        if !snapshot.has_titlebar_indicator() {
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
