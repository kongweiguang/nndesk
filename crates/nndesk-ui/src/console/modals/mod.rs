//! 主控制台轻量模态弹层：类型定义、打开/提交/关闭动作与焦点策略重导出。
//!
//! 拆分为 `focus`（焦点与 IME 守卫策略矩阵）与 `render`（复用 `action_button` 与统一确认/重命名壳渲染）
//! 两个高内聚子模块，保持单文件 `<= 400` 行且零行为变化。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{Context, FocusHandle, Focusable as _, Window};
use nndesk_proto::{DeviceId, DeviceOs};
use nndesk_session_core::RemotePowerAction;

use crate::{
    DeviceActionContext,
    console::{MainConsoleView, NoticeKind},
};

mod confirm;
mod focus;
mod render;

pub(super) use confirm::render_modal_header;
pub use focus::ConsoleModalFocusPolicy;
pub(crate) use focus::{ModalInputScope, modal_focus_policy, modal_input_scope};
pub use render::render_console_modal;

/// 主控制台当前激活的轻量交互弹层类型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ConsoleModal {
    /// 设备重命名输入框（自动聚焦，回车保存、Esc 取消）。
    RenameDevice {
        device_id: DeviceId,
        context: DeviceActionContext,
    },
    /// 本机对外显示名称修改弹层（同步更新设置、被控编排器、云端注册与 mDNS）。
    RenameLocalDevice,
    /// 目标设备局域网唤醒（WoL）参数配置弹层：保存或清除 MAC/广播/端口。
    ConfigureWol {
        device_id: DeviceId,
        context: DeviceActionContext,
    },
    /// 删除设备二次确认弹层。
    ConfirmDeleteDevice {
        device_id: DeviceId,
        device_name: String,
        context: DeviceActionContext,
    },
    /// 重启/关机等危险电源指令二次确认弹层。
    ConfirmPowerAction {
        device_id: DeviceId,
        device_name: String,
        action: RemotePowerAction,
    },
    /// 远端目录多选独立于本地排序，离线也能进入管理页。
    QuickAppPicker {
        device_id: DeviceId,
    },
    QuickAppManager {
        device_id: DeviceId,
    },
    /// 居中端口映射管理弹层（支持自定义规则名称与内网跳板）。
    PortForward {
        device_id: Option<DeviceId>,
    },
    /// 局域网设备连接凭据确认弹层，目标票据仅保存在内存中且不在界面展示。
    ConnectLanPeer {
        peer_name: String,
        peer_address_label: String,
        peer_os: DeviceOs,
        target_ticket: String,
    },
    /// 已保存设备（或最近连接）缺少记忆密码时弹出的简洁密码输入模态，支持勾选「记住密码」。
    PromptPeerPassword {
        device_id: DeviceId,
        peer_name: String,
        peer_os: DeviceOs,
        target_input: String,
        access_mode: nndesk_proto::AccessMode,
        profile: nndesk_proto::StreamProfile,
        preferred_display_id: Option<u16>,
    },
    /// 停用并卸载 Windows 后台系统服务二次确认弹层。
    ConfirmDisableHostService,
    /// 清除固定无人值守密码二次确认弹层（处于仅无人值守密码模式时提示将自动回退临时验证码）。
    ConfirmClearUnattendedPassword {
        fallback_to_pin_only: bool,
    },
}

impl MainConsoleView {
    /// 统一模态焦点入口：清除待归还根焦点标记，记录触发前真实焦点供关闭归还，并立即聚焦弹层起始目标。
    pub(crate) fn begin_modal_focus(
        &mut self,
        focus_target: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_root_focus = false;
        self.app_return_focus = window.focused(cx);
        window.focus(focus_target, cx);
    }

    /// 为暂时拿不到 `Window` 的端口映射入口登记延迟焦点迁入，下一次 `render` 将捕获触发前焦点并聚焦规则名输入框。
    pub(crate) fn defer_port_forward_modal_focus(&mut self) {
        self.pending_root_focus = true;
    }

    /// 返回全部 `ConsoleModal` 变体的焦点生命周期策略矩阵，供集成测试与渲染决策共享同一真值源。
    pub fn console_modal_focus_policies() -> Vec<ConsoleModalFocusPolicy> {
        focus::all_modal_focus_policies()
    }

    /// 打开高危二次确认弹层：保存触发前焦点供取消/确认/Esc 归还，并将键盘焦点迁入弹层焦点作用域。
    pub(crate) fn open_confirm_modal(
        &mut self,
        modal: ConsoleModal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_modal = Some(modal);
        let focus_target = self.app_modal_focus.clone();
        self.begin_modal_focus(&focus_target, window, cx);
        cx.notify();
    }

    /// 打开设备重命名弹层，预填当前设备名称并全选文本以便直接键入替换，同时立即将焦点切入重命名输入框。
    pub(crate) fn open_rename_modal(
        &mut self,
        device_id: DeviceId,
        current_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = current_name.to_owned();
        self.rename_device_input.update(cx, |state, cx| {
            state.set_value(initial, window, cx);
            state.select_all(window, cx);
        });
        self.rename_error = None;
        let context = self.account_snapshot.device_action_context();
        self.active_modal = Some(ConsoleModal::RenameDevice { device_id, context });
        let input_focus = self.rename_device_input.read(cx).focus_handle(cx);
        self.begin_modal_focus(&input_focus, window, cx);
        cx.notify();
    }

    /// 校验并在后台提交设备重命名请求；仅服务端确认成功后才关闭弹层并提示，失败保留输入与内联错误。
    pub(crate) fn submit_rename_device(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        if self.rename_busy {
            return;
        }
        let context = match self.active_modal.as_ref() {
            Some(ConsoleModal::RenameDevice {
                device_id: id,
                context,
            }) if *id == device_id => context.clone(),
            _ => return,
        };
        let next_name = self.rename_device_input.read(cx).value().trim().to_owned();
        if next_name.is_empty() {
            self.rename_error = Some(crate::i18n::t("console.modal.rename_empty_error").to_owned());
            cx.notify();
            return;
        }
        self.rename_busy = true;
        self.rename_error = None;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        let submit_context = context.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.rename_device(device_id, next_name, submit_context) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.rename_busy = false;
                let same_modal = matches!(
                    view.active_modal.as_ref(),
                    Some(ConsoleModal::RenameDevice { device_id: id, context: current })
                        if *id == device_id && current == &context
                );
                match result {
                    Ok(updated) => {
                        view.refresh_snapshots(cx);
                        if same_modal {
                            view.close_modal(cx);
                        }
                        view.show_notice(
                            NoticeKind::Success,
                            crate::i18n::tf(
                                "console.modal.renamed_notice",
                                &[("name", &updated.name)],
                            ),
                            cx,
                        );
                    }
                    Err(err) => {
                        if same_modal {
                            view.rename_error = Some(err);
                            cx.notify();
                        } else {
                            view.show_notice(NoticeKind::Error, err, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// 会话变化时强制关闭旧设备操作弹窗；即使提交在途也必须失效，迟到回执再按上下文隔离。
    pub(crate) fn invalidate_device_action_modal_for_session_change(
        &mut self,
        next_context: &DeviceActionContext,
        cx: &mut Context<Self>,
    ) -> bool {
        let should_close = matches!(
            self.active_modal.as_ref(),
            Some(
                ConsoleModal::RenameDevice { context, .. }
                    | ConsoleModal::ConfigureWol { context, .. }
                    | ConsoleModal::ConfirmDeleteDevice { context, .. }
            ) if context != next_context
        );
        if !should_close {
            return false;
        }
        self.active_modal = None;
        self.rename_error = None;
        self.wol_error = None;
        self.pending_root_focus = true;
        cx.notify();
        true
    }

    /// 关闭当前模态确认或输入弹层、清理临时错误文案并将键盘焦点交还控制台根节点。
    /// 后台重命名/删除提交在途时保持模态开放，避免丢弃用户输入或丢失错误提示位置。
    pub(crate) fn close_modal(&mut self, cx: &mut Context<Self>) {
        if self.rename_busy
            || self.delete_busy
            || self.power_busy
            || self.rename_local_busy
            || self.wol_busy
        {
            return;
        }
        self.active_modal = None;
        self.rename_error = None;
        self.wol_error = None;
        self.lan_connect_error = None;
        self.picker = Default::default();
        self.port_forward_error = None;
        self.pending_root_focus = true;
        cx.notify();
    }
}
