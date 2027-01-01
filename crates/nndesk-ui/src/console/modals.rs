//! 主控制台轻量模态弹层：设备重命名、删除设备二次确认、重启/关机危险电源确认与快速启动应用管理。
//!
//! 所有模态弹层严格遮挡底层点击（`.occlude()` + `stop_propagation`），点击遮罩背景不会关闭弹层，
//! 仅允许通过右上角 `X`、底部确认/取消按钮或 `Esc` 键关闭，彻底杜绝点击穿透到 Hero 卡片。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FocusHandle, Focusable as _, FontWeight, Hsla, Pixels, SharedString,
    TestSupportExt as _, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::RemotePowerAction;
use nndesk_domain::{DeviceId, DeviceOs};

use crate::{
    DeviceActionContext,
    console::{
        MainConsoleView, NoticeKind, port_forward_drawer, quick_apps_manage, quick_apps_picker,
        quick_assist_lan_connect, wol_modal,
    },
    theme::{ThemeTokens, ui_popup::popup_surface},
};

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
        access_mode: nndesk_domain::AccessMode,
        profile: nndesk_domain::StreamProfile,
        preferred_display_id: Option<u16>,
    },
    /// 停用并卸载 Windows 后台系统服务二次确认弹层。
    ConfirmDisableHostService,
    /// 清除固定无人值守密码二次确认弹层（处于仅无人值守密码模式时提示将自动回退临时验证码）。
    ConfirmClearUnattendedPassword {
        fallback_to_pin_only: bool,
    },
}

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
    dialog_focus_containment: bool,
    wrapper_mounts_end_sentinel: bool,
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
        if self.rename_busy || self.delete_busy || self.rename_local_busy || self.wol_busy {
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

/// 渲染模态弹层统一标题行（左侧语义图标 + 标题，右侧固定 `X` 关闭按钮）。
pub(super) fn render_modal_header(
    theme: ThemeTokens,
    icon: IconName,
    icon_color: Hsla,
    title: &'static str,
    close_id: &'static str,
    close_disabled: bool,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(Icon::new(icon).small().text_color(icon_color))
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title),
                ),
        )
        .child(
            Button::new(close_id)
                .ghost()
                .xsmall()
                .disabled(close_disabled)
                .icon(IconName::X)
                .on_click(cx.listener(|view, _, window, cx| {
                    view.close_modal_and_clear_lan_credential(window, cx);
                })),
        )
        .into_any_element()
}

/// 通用二次确认弹层渲染参数包，消除长位置参数列表并保持各危险操作弹层头部与动作栏一致。
struct ConfirmModalSpec<'a> {
    theme: ThemeTokens,
    width: Pixels,
    icon_color: Hsla,
    title: &'static str,
    body: SharedString,
    close_id: &'static str,
    cancel_id: &'static str,
    confirm_id: &'static str,
    confirm_label: &'a str,
    confirm_disabled: bool,
}

/// 渲染通用二次确认弹层（删除设备、危险电源动作、停用服务、清除密码共用统一头部与动作栏）。
fn render_confirm_modal(
    spec: ConfirmModalSpec<'_>,
    on_confirm: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let ConfirmModalSpec {
        theme,
        width,
        icon_color,
        title,
        body,
        close_id,
        cancel_id,
        confirm_id,
        confirm_label,
        confirm_disabled,
    } = spec;
    popup_surface(theme, width)
        .p(px(18.0))
        .gap(px(12.0))
        .child(render_modal_header(
            theme,
            IconName::TriangleAlert,
            icon_color,
            title,
            close_id,
            confirm_disabled,
            cx,
        ))
        .child(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.muted)
                .child(body),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .pt(px(4.0))
                .child(
                    Button::new(cancel_id)
                        .small()
                        .disabled(confirm_disabled)
                        .label(crate::i18n::t("console.modal.cancel"))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_modal(cx);
                        })),
                )
                .child(
                    Button::new(confirm_id)
                        .danger()
                        .small()
                        .disabled(confirm_disabled)
                        .label(confirm_label.to_owned())
                        .on_click(on_confirm),
                ),
        )
        .into_any_element()
}

/// 渲染主控制台居中模态弹层；遮罩层严格拦截鼠标按下与点击，防止误关或穿透至底层 Hero 预览卡。
pub fn render_console_modal(
    view: &MainConsoleView,
    modal: &ConsoleModal,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let card: AnyElement = match modal {
        ConsoleModal::RenameDevice { device_id, .. } => {
            let target_id = *device_id;
            let error_note = view.rename_error.clone();
            let busy = view.rename_busy;
            popup_surface(theme, px(384.0))
                .p(px(18.0))
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::Pencil,
                    theme.accent,
                    crate::i18n::t("console.modal.rename_title"),
                    "modal-rename-close",
                    busy,
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::i18n::t("console.modal.rename_hint")),
                )
                .child(
                    Input::new(&view.rename_device_input)
                        .id("rename_device_input")
                        .disabled(busy),
                )
                .when_some(error_note, |box_el, err| {
                    box_el.child(
                        div()
                            .id("modal-rename-error")
                            .test_support()
                            .role(gpui_kit::Role::Alert)
                            .aria_label(err.clone())
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("modal-rename-cancel")
                                .small()
                                .disabled(busy)
                                .label(crate::i18n::t("console.modal.cancel"))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.close_modal(cx);
                                })),
                        )
                        .child(
                            Button::new("modal-rename-save")
                                .primary()
                                .small()
                                .disabled(busy)
                                .label(if busy {
                                    crate::i18n::t("console.modal.saving")
                                } else {
                                    crate::i18n::t("console.modal.save")
                                })
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.submit_rename_device(target_id, cx);
                                })),
                        ),
                )
                .into_any_element()
        }
        ConsoleModal::RenameLocalDevice => {
            let error_note = view.rename_error.clone();
            let busy = view.rename_local_busy;
            popup_surface(theme, px(384.0))
                .p(px(18.0))
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::Pencil,
                    theme.accent,
                    crate::i18n::t("console.modal.rename_local_title"),
                    "modal-rename-local-close",
                    busy,
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::i18n::t("console.modal.rename_local_hint")),
                )
                .child(
                    Input::new(&view.rename_device_input)
                        .id("rename_device_input")
                        .disabled(busy),
                )
                .when_some(error_note, |box_el, err| {
                    box_el.child(
                        div()
                            .id("modal-rename-local-error")
                            .test_support()
                            .role(gpui_kit::Role::Alert)
                            .aria_label(err.clone())
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("modal-rename-local-cancel")
                                .small()
                                .disabled(busy)
                                .label(crate::i18n::t("console.modal.cancel"))
                                .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                        )
                        .child(
                            Button::new("modal-rename-local-save")
                                .primary()
                                .small()
                                .disabled(busy)
                                .label(if busy {
                                    crate::i18n::t("console.modal.saving")
                                } else {
                                    crate::i18n::t("console.modal.save")
                                })
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.submit_rename_local_device(cx);
                                })),
                        ),
                )
                .into_any_element()
        }
        ConsoleModal::ConfirmDeleteDevice {
            device_id,
            device_name,
            context,
        } => {
            let target_id = *device_id;
            let display_name = device_name.clone();
            let delete_busy = view.delete_busy;
            let confirmation_copy = if context.signed_in && context.account_scope.is_some() {
                crate::i18n::t("console.modal.delete_cloud_body")
            } else {
                crate::i18n::t("console.modal.delete_local_body")
            };
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(384.0),
                    icon_color: theme.danger,
                    title: crate::i18n::t("console.modal.delete_title"),
                    body: confirmation_copy.into(),
                    close_id: "modal-del-close",
                    cancel_id: "modal-del-cancel",
                    confirm_id: "modal-del-confirm",
                    confirm_label: if delete_busy {
                        crate::i18n::t("console.modal.deleting")
                    } else {
                        crate::i18n::t("console.modal.delete_confirm")
                    },
                    confirm_disabled: delete_busy,
                },
                cx.listener(move |view, _, _, cx| {
                    if view.delete_busy {
                        return;
                    }
                    if view.bridge.active_session_count(&target_id) > 0 {
                        view.close_modal(cx);
                        view.show_notice(
                            NoticeKind::Info,
                            crate::i18n::t("console.device_detail.delete_in_session_notice"),
                            cx,
                        );
                        return;
                    }
                    let context = match view.active_modal.as_ref() {
                        Some(ConsoleModal::ConfirmDeleteDevice {
                            device_id: id,
                            context,
                            ..
                        }) if *id == target_id => context.clone(),
                        _ => return,
                    };
                    view.delete_busy = true;
                    cx.notify();
                    let bridge = Arc::clone(&view.bridge);
                    let notice_name = display_name.clone();
                    let submit_context = context.clone();
                    cx.spawn(async move |this, cx| {
                        let result = cx
                            .background_executor()
                            .spawn(async move { bridge.remove_device(target_id, submit_context) })
                            .await;
                        let _ = this.update(cx, |view, cx| {
                            view.delete_busy = false;
                            let same_modal = matches!(
                                view.active_modal.as_ref(),
                                Some(ConsoleModal::ConfirmDeleteDevice {
                                    device_id,
                                    context: current,
                                    ..
                                }) if *device_id == target_id && current == &context
                            );
                            match result {
                                Ok(()) => {
                                    if same_modal {
                                        view.close_modal(cx);
                                    }
                                    view.refresh_snapshots(cx);
                                    view.show_notice(
                                        NoticeKind::Info,
                                        crate::i18n::tf(
                                            "console.modal.deleted_notice",
                                            &[("name", &notice_name)],
                                        ),
                                        cx,
                                    );
                                }
                                Err(err) => {
                                    if same_modal {
                                        cx.notify();
                                    }
                                    view.show_notice(NoticeKind::Error, err, cx);
                                }
                            }
                        });
                    })
                    .detach();
                }),
                cx,
            )
        }
        ConsoleModal::ConfirmPowerAction {
            device_id,
            device_name,
            action,
        } => {
            let target_id = *device_id;
            let power_action = *action;
            let (title, body, confirm_label, done_msg) = match power_action {
                RemotePowerAction::Restart => (
                    crate::i18n::t("console.modal.power_restart_title"),
                    crate::i18n::tf("console.modal.power_restart_body", &[("name", device_name)]),
                    crate::i18n::t("console.modal.power_restart_confirm"),
                    crate::i18n::t("console.modal.power_restart_done"),
                ),
                RemotePowerAction::Shutdown => (
                    crate::i18n::t("console.modal.power_shutdown_title"),
                    crate::i18n::tf(
                        "console.modal.power_shutdown_body",
                        &[("name", device_name)],
                    ),
                    crate::i18n::t("console.modal.power_shutdown_confirm"),
                    crate::i18n::t("console.modal.power_shutdown_done"),
                ),
                RemotePowerAction::LockScreen => (
                    crate::i18n::t("console.modal.power_lock_title"),
                    crate::i18n::tf("console.modal.power_lock_body", &[("name", device_name)]),
                    crate::i18n::t("console.modal.power_lock_confirm"),
                    crate::i18n::t("console.modal.power_lock_done"),
                ),
                RemotePowerAction::SignOut => (
                    crate::i18n::t("console.modal.power_signout_title"),
                    crate::i18n::tf("console.modal.power_signout_body", &[("name", device_name)]),
                    crate::i18n::t("console.modal.power_signout_confirm"),
                    crate::i18n::t("console.modal.power_signout_done"),
                ),
                RemotePowerAction::SendCtrlAltDel => (
                    crate::i18n::t("console.modal.power_cad_title"),
                    crate::i18n::tf("console.modal.power_cad_body", &[("name", device_name)]),
                    crate::i18n::t("console.modal.power_cad_confirm"),
                    crate::i18n::t("console.modal.power_cad_done"),
                ),
            };
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(392.0),
                    icon_color: theme.danger,
                    title,
                    body: body.into(),
                    close_id: "modal-power-close",
                    cancel_id: "modal-power-cancel",
                    confirm_id: "modal-power-confirm",
                    confirm_label,
                    confirm_disabled: false,
                },
                cx.listener(move |view, _, _, cx| {
                    view.close_modal(cx);
                    match view.bridge.send_power_action(target_id, power_action) {
                        Ok(()) => {
                            view.show_notice(NoticeKind::Info, done_msg, cx);
                        }
                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                    }
                }),
                cx,
            )
        }
        ConsoleModal::ConnectLanPeer {
            peer_name,
            peer_address_label,
            peer_os,
            ..
        } => quick_assist_lan_connect::render_lan_connect_modal(
            view,
            peer_name,
            peer_address_label,
            *peer_os,
            theme,
            cx,
        ),
        ConsoleModal::PromptPeerPassword {
            peer_name, peer_os, ..
        } => crate::console::peer_password_modal::render_peer_password_modal(
            view, peer_name, *peer_os, theme, cx,
        ),
        ConsoleModal::ConfigureWol { device_id, .. } => {
            wol_modal::render_wol_modal_card(view, *device_id, theme, window, cx)
        }
        ConsoleModal::QuickAppManager { device_id } => {
            quick_apps_manage::render(view, *device_id, theme, window, cx)
        }
        ConsoleModal::QuickAppPicker { device_id } => {
            quick_apps_picker::render(view, *device_id, theme, window, cx)
        }
        ConsoleModal::PortForward { device_id } => {
            port_forward_drawer::render_port_forward_modal_card(view, *device_id, theme, window, cx)
        }
        ConsoleModal::ConfirmDisableHostService => {
            let body = if view.host_service_status.delegated_active {
                crate::i18n::t("console.modal.disable_service_body_delegated")
            } else {
                crate::i18n::t("console.modal.disable_service_body")
            };
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(384.0),
                    icon_color: theme.warning,
                    title: crate::i18n::t("console.modal.disable_service_title"),
                    body: body.into(),
                    close_id: "modal-disable-service-close",
                    cancel_id: "modal-disable-service-cancel",
                    confirm_id: "modal-disable-service-confirm",
                    confirm_label: crate::i18n::t("console.modal.disable_service_confirm"),
                    confirm_disabled: view.host_service_busy.is_some(),
                },
                cx.listener(|view, _, window, cx| {
                    view.close_modal(cx);
                    view.disable_host_service_async(window, cx);
                }),
                cx,
            )
        }
        ConsoleModal::ConfirmClearUnattendedPassword {
            fallback_to_pin_only,
        } => {
            let fallback = *fallback_to_pin_only;
            let body = if fallback {
                crate::i18n::t("console.modal.clear_unattended_body_fallback")
            } else {
                crate::i18n::t("console.modal.clear_unattended_body")
            };
            render_confirm_modal(
                ConfirmModalSpec {
                    theme,
                    width: px(384.0),
                    icon_color: theme.warning,
                    title: crate::i18n::t("console.modal.clear_unattended_title"),
                    body: body.into(),
                    close_id: "modal-clear-unattended-close",
                    cancel_id: "modal-clear-unattended-cancel",
                    confirm_id: "modal-clear-unattended-confirm",
                    confirm_label: crate::i18n::t("console.modal.clear_unattended_confirm"),
                    confirm_disabled: view.unattended_password_pending.is_some(),
                },
                cx.listener(move |view, _, window, cx| {
                    view.close_modal(cx);
                    view.clear_unattended_password_operation(fallback, window, cx);
                }),
                cx,
            )
        }
    };

    let focus_policy = modal_focus_policy(modal);
    div()
        .id("console-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("console-modal-card-wrapper")
                .occlude()
                .when(focus_policy.dialog_focus_containment, |wrapper| {
                    wrapper
                        .track_focus(&view.app_modal_focus)
                        .tab_group()
                        .role(gpui_kit::Role::Dialog)
                })
                .child(card)
                .when(focus_policy.wrapper_mounts_end_sentinel, |wrapper| {
                    wrapper.child(div().absolute().track_focus(&view.app_modal_end))
                }),
        )
        .into_any_element()
}
