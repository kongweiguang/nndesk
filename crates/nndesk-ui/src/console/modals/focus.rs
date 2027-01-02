//! 控制台模态弹层焦点围栏、尾哨兵归属与 IME 组字守卫策略矩阵。
//!
//! 渲染包裹器、按键路由与集成测试共享同一真值源，避免新增弹层遗漏 Tab 循环或 Esc 归还。
//!
//! @author kongweiguang

use nndesk_application::RemotePowerAction;
use nndesk_domain::{DeviceId, DeviceOs};

use super::ConsoleModal;
use crate::DeviceActionContext;

/// 判断模态框是否为高危动作二次确认弹窗，复用统一对话框焦点围栏与 Escape 焦点归还路径。
pub(crate) fn is_confirm_modal(modal: &ConsoleModal) -> bool {
    matches!(
        modal,
        ConsoleModal::ConfirmDeleteDevice { .. }
            | ConsoleModal::ConfirmPowerAction { .. }
            | ConsoleModal::ConfirmDisableHostService
            | ConsoleModal::ConfirmClearUnattendedPassword { .. }
    )
}

/// 当前模态弹层可能需要 IME 组字守卫的文本输入集合归属。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ModalInputScope {
    None,
    QuickApps,
    Rename,
    PortForward,
    LanConnect,
    Wol,
}

impl ModalInputScope {
    /// 返回作用域内输入框的稳定标识，供策略矩阵与集成测试核对 IME 守卫覆盖面。
    pub(crate) const fn ime_input_labels(self) -> &'static [&'static str] {
        match self {
            Self::None => &[],
            Self::QuickApps => &[
                "quick_app_search",
                "quick_app_name_input",
                "quick_app_path_input",
            ],
            Self::Rename => &["rename_device_input"],
            Self::PortForward => &[
                "pf_rule_name_input",
                "pf_local_port_input",
                "pf_remote_host_input",
                "pf_remote_port_input",
            ],
            Self::LanConnect => &["lan_connect_credential_input"],
            Self::Wol => &["wol-mac-input", "wol-broadcast-input", "wol-port-input"],
        }
    }
}

/// 按弹层类型确定需要检查 IME 组字状态的输入控件集合。
pub(crate) fn modal_input_scope(modal: &ConsoleModal) -> ModalInputScope {
    match modal {
        ConsoleModal::QuickAppPicker { .. } | ConsoleModal::QuickAppManager { .. } => {
            ModalInputScope::QuickApps
        }
        ConsoleModal::RenameDevice { .. } | ConsoleModal::RenameLocalDevice => {
            ModalInputScope::Rename
        }
        ConsoleModal::PortForward { .. } => ModalInputScope::PortForward,
        ConsoleModal::ConnectLanPeer { .. } | ConsoleModal::PromptPeerPassword { .. } => {
            ModalInputScope::LanConnect
        }
        ConsoleModal::ConfigureWol { .. } => ModalInputScope::Wol,
        ConsoleModal::ConfirmDeleteDevice { .. }
        | ConsoleModal::ConfirmPowerAction { .. }
        | ConsoleModal::ConfirmDisableHostService
        | ConsoleModal::ConfirmClearUnattendedPassword { .. } => ModalInputScope::None,
    }
}

/// 统一模态弹层焦点与按键生命周期策略；渲染封装、按键路由和集成测试共享同一真值源。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConsoleModalFocusPolicy {
    kind: &'static str,
    confirm: bool,
    pub(super) dialog_focus_containment: bool,
    pub(super) wrapper_mounts_end_sentinel: bool,
    child_embeds_end_sentinel: bool,
    unified_tab_containment: bool,
    unified_escape_close: bool,
    ime_guarded_escape: bool,
    picker_shortcuts: bool,
    ime_guard_inputs: &'static [&'static str],
}

impl ConsoleModalFocusPolicy {
    /// 返回弹层变体的稳定名称，便于集成测试逐一核对覆盖矩阵。
    pub fn kind(&self) -> &'static str {
        self.kind
    }

    /// 标识该弹层是否为高危动作二次确认弹窗。
    pub fn is_confirm(&self) -> bool {
        self.confirm
    }

    /// 指示渲染层是否为其包裹对话框焦点作用域与 `Role::Dialog`。
    pub fn wraps_dialog_focus(&self) -> bool {
        self.dialog_focus_containment
    }

    /// 指示渲染层是否在弹层卡片外层挂载统一的 `app_modal_end` 焦点尾哨兵。
    pub fn wrapper_mounts_end_sentinel(&self) -> bool {
        self.wrapper_mounts_end_sentinel
    }

    /// 指示弹层子视图是否已自带 `app_modal_end` 焦点尾哨兵（快速启动选择器/管理器）。
    pub fn child_embeds_end_sentinel(&self) -> bool {
        self.child_embeds_end_sentinel
    }

    /// 指示该弹层是否挂载了唯一的焦点尾哨兵。
    pub fn mounts_end_sentinel(&self) -> bool {
        self.wrapper_mounts_end_sentinel || self.child_embeds_end_sentinel
    }

    /// 指示 `app_keys` 是否统一对该弹层执行 Tab/Shift+Tab 焦点围栏。
    pub fn contains_tab_focus(&self) -> bool {
        self.unified_tab_containment
    }

    /// 指示 `app_keys` 是否统一接管该弹层的 Escape 关闭与焦点归还。
    pub fn closes_on_escape(&self) -> bool {
        self.unified_escape_close
    }

    /// 指示 Escape 路由是否受活动输入框 IME 组字状态保护。
    pub fn guards_escape_ime(&self) -> bool {
        self.ime_guarded_escape
    }

    /// 指示该弹层是否为唯一允许 Up/Down/Space/Enter 选择器快捷键的类型。
    pub fn uses_picker_shortcuts(&self) -> bool {
        self.picker_shortcuts
    }

    /// 返回 IME 组字守卫需要检查的输入框标识集合。
    pub fn ime_guard_inputs(&self) -> &'static [&'static str] {
        self.ime_guard_inputs
    }
}

/// 返回弹层变体的稳定名称，作为策略矩阵与测试断言键。
fn modal_kind(modal: &ConsoleModal) -> &'static str {
    match modal {
        ConsoleModal::RenameDevice { .. } => "RenameDevice",
        ConsoleModal::RenameLocalDevice => "RenameLocalDevice",
        ConsoleModal::ConfigureWol { .. } => "ConfigureWol",
        ConsoleModal::ConfirmDeleteDevice { .. } => "ConfirmDeleteDevice",
        ConsoleModal::ConfirmPowerAction { .. } => "ConfirmPowerAction",
        ConsoleModal::QuickAppPicker { .. } => "QuickAppPicker",
        ConsoleModal::QuickAppManager { .. } => "QuickAppManager",
        ConsoleModal::PortForward { .. } => "PortForward",
        ConsoleModal::ConnectLanPeer { .. } => "ConnectLanPeer",
        ConsoleModal::PromptPeerPassword { .. } => "PromptPeerPassword",
        ConsoleModal::ConfirmDisableHostService => "ConfirmDisableHostService",
        ConsoleModal::ConfirmClearUnattendedPassword { .. } => "ConfirmClearUnattendedPassword",
    }
}

/// 从弹层变体推导焦点与键盘策略：所有变体均纳入统一对话框围栏和 Escape 路由，
/// 仅快速启动选择器保留列表快捷键，且仅已内嵌尾哨兵的快速应用子视图不再由外层重复挂载。
pub(crate) fn modal_focus_policy(modal: &ConsoleModal) -> ConsoleModalFocusPolicy {
    let is_quick_app = matches!(
        modal,
        ConsoleModal::QuickAppPicker { .. } | ConsoleModal::QuickAppManager { .. }
    );
    ConsoleModalFocusPolicy {
        kind: modal_kind(modal),
        confirm: is_confirm_modal(modal),
        dialog_focus_containment: true,
        wrapper_mounts_end_sentinel: !is_quick_app,
        child_embeds_end_sentinel: is_quick_app,
        unified_tab_containment: true,
        unified_escape_close: true,
        ime_guarded_escape: true,
        picker_shortcuts: matches!(modal, ConsoleModal::QuickAppPicker { .. }),
        ime_guard_inputs: modal_input_scope(modal).ime_input_labels(),
    }
}

/// 枚举全部 `ConsoleModal` 变体的焦点策略，供集成测试完整校验无遗漏。
pub(super) fn all_modal_focus_policies() -> Vec<ConsoleModalFocusPolicy> {
    let device_id = DeviceId::new();
    [
        ConsoleModal::RenameDevice {
            device_id,
            context: DeviceActionContext::default(),
        },
        ConsoleModal::RenameLocalDevice,
        ConsoleModal::ConfigureWol {
            device_id,
            context: DeviceActionContext::default(),
        },
        ConsoleModal::ConfirmDeleteDevice {
            device_id,
            device_name: "测试设备".to_owned(),
            context: DeviceActionContext::default(),
        },
        ConsoleModal::ConfirmPowerAction {
            device_id,
            device_name: "测试设备".to_owned(),
            action: RemotePowerAction::Restart,
        },
        ConsoleModal::QuickAppPicker { device_id },
        ConsoleModal::QuickAppManager { device_id },
        ConsoleModal::PortForward {
            device_id: Some(device_id),
        },
        ConsoleModal::ConnectLanPeer {
            peer_name: "测试设备".to_owned(),
            peer_address_label: "192.168.1.20".to_owned(),
            peer_os: DeviceOs::Windows,
            target_ticket: "nnd1:test-peer".to_owned(),
        },
        ConsoleModal::PromptPeerPassword {
            device_id,
            peer_name: "测试设备".to_owned(),
            peer_os: DeviceOs::Windows,
            target_input: "a".repeat(64),
            access_mode: nndesk_domain::AccessMode::FullControl,
            profile: nndesk_domain::StreamProfile::balanced(),
            preferred_display_id: None,
        },
        ConsoleModal::ConfirmDisableHostService,
        ConsoleModal::ConfirmClearUnattendedPassword {
            fallback_to_pin_only: false,
        },
    ]
    .iter()
    .map(modal_focus_policy)
    .collect()
}
