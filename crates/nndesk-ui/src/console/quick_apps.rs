//! 设备详情页「快速启动」应用区与业务动作协调：一键拉起、远端应用刷新与增删管理。
//!
//! 弹窗渲染拆分至 `quick_apps_modal.rs`，保持单文件简洁高内聚；所有远端操作均经由 `UiAppBridge` 解耦执行。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, Window,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{Device, DeviceId, QuickLaunchApp};
use uuid::Uuid;

use crate::{
    bridge::InstalledAppDescriptor,
    console::{MainConsoleView, NoticeKind, modals::ConsoleModal},
    theme::ThemeTokens,
};

impl MainConsoleView {
    /// 打开指定设备的「快速启动应用管理」弹层，并异步刷新远端已安装应用列表。
    pub(crate) fn open_quick_app_manager_modal(
        &mut self,
        device_id: DeviceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.quick_app_error = None;
        self.quick_app_name_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        self.quick_app_path_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        if self.remote_installed_apps_device != Some(device_id) {
            self.remote_installed_apps.clear();
            self.remote_installed_apps_error = None;
            self.remote_installed_apps_device = Some(device_id);
        }
        self.active_modal = Some(ConsoleModal::QuickAppManager { device_id });
        window.focus(&self.focus_handle, cx);
        self.refresh_remote_installed_apps(device_id, window, cx);
        cx.notify();
    }

    /// 后台非阻塞拉取目标远端设备已安装应用列表，避免阻塞 UI 渲染线程。
    pub(crate) fn refresh_remote_installed_apps(
        &mut self,
        device_id: DeviceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.remote_installed_apps_loading
            && self.remote_installed_apps_device == Some(device_id)
        {
            return;
        }
        self.remote_installed_apps_device = Some(device_id);
        self.remote_installed_apps_loading = true;
        self.remote_installed_apps_error = None;
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.list_remote_installed_apps(device_id) })
                .await;
            let _ = this.update_in(cx, |view, _window, cx| {
                if view.remote_installed_apps_device != Some(device_id) {
                    return;
                }
                view.remote_installed_apps_loading = false;
                match result {
                    Ok(apps) => {
                        view.remote_installed_apps = apps;
                        view.remote_installed_apps_error = None;
                    }
                    Err(err) => {
                        view.remote_installed_apps.clear();
                        view.remote_installed_apps_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 一键调用 `bridge.launch_quick_app` 在远端设备启动指定快速启动应用并弹出轻提示反馈。
    pub(crate) fn launch_quick_app(
        &mut self,
        device_id: DeviceId,
        app: QuickLaunchApp,
        cx: &mut Context<Self>,
    ) {
        let app_name = app.name.clone();
        match self.bridge.launch_quick_app(device_id, app) {
            Ok(()) => {
                self.refresh_snapshots(cx);
                self.show_notice(
                    NoticeKind::Success,
                    format!("正在远端启动「{app_name}」"),
                    cx,
                );
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 将远端枚举发现的 `InstalledAppDescriptor` 立即保存为设备的快速启动应用。
    pub(crate) fn add_quick_app_from_descriptor(
        &mut self,
        device_id: DeviceId,
        descriptor: InstalledAppDescriptor,
        cx: &mut Context<Self>,
    ) {
        let app = QuickLaunchApp {
            id: Uuid::new_v4(),
            name: descriptor.name,
            executable_path: descriptor.executable_path,
            args: Vec::new(),
            icon_key: descriptor.icon_key,
        };
        let app_name = app.name.clone();
        match self.bridge.upsert_quick_app(device_id, app) {
            Ok(_) => {
                self.quick_app_error = None;
                self.refresh_snapshots(cx);
                self.show_notice(NoticeKind::Success, format!("已添加「{app_name}」"), cx);
            }
            Err(err) => {
                self.quick_app_error = Some(err);
                cx.notify();
            }
        }
    }

    /// 校验手动填写的名称与路径后保存快速启动应用，成功后清空输入框。
    pub(crate) fn submit_manual_quick_app(
        &mut self,
        device_id: DeviceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self.quick_app_name_input.read(cx).value().trim().to_owned();
        let path = self.quick_app_path_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.quick_app_error = Some("请输入应用显示名称".to_owned());
            cx.notify();
            return;
        }
        if path.is_empty() {
            self.quick_app_error = Some("请输入远端可执行文件路径或命令名".to_owned());
            cx.notify();
            return;
        }
        let app = QuickLaunchApp {
            id: Uuid::new_v4(),
            name: name.clone(),
            executable_path: path,
            args: Vec::new(),
            icon_key: None,
        };
        match self.bridge.upsert_quick_app(device_id, app) {
            Ok(_) => {
                self.quick_app_error = None;
                self.quick_app_name_input.update(cx, |state, cx| {
                    state.set_value(String::new(), window, cx);
                });
                self.quick_app_path_input.update(cx, |state, cx| {
                    state.set_value(String::new(), window, cx);
                });
                self.refresh_snapshots(cx);
                self.show_notice(NoticeKind::Success, format!("已添加「{name}」"), cx);
            }
            Err(err) => {
                self.quick_app_error = Some(err);
                cx.notify();
            }
        }
    }

    /// 从设备簿移除指定快速启动应用并刷新设备详情展示。
    pub(crate) fn remove_quick_app(
        &mut self,
        device_id: DeviceId,
        app_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.remove_quick_app(device_id, app_id) {
            Ok(_) => {
                self.quick_app_error = None;
                self.refresh_snapshots(cx);
                self.show_notice(NoticeKind::Info, "已移除快速启动应用", cx);
            }
            Err(err) => {
                self.quick_app_error = Some(err.clone());
                self.show_notice(NoticeKind::Error, err, cx);
            }
        }
    }
}

/// 渲染设备详情页 Hero 卡下方的「快速启动」应用区：标题行 + 自动换行应用磁贴 + 末尾圆形 `+ 添加` 按钮。
pub fn render_quick_apps_section(
    _view: &MainConsoleView,
    device: &Device,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let mut tiles = div()
        .id("quick-apps-tile-row")
        .flex()
        .flex_row()
        .flex_wrap()
        .items_start()
        .gap_4();

    for app in &device.quick_apps {
        let app_clone = app.clone();
        let tile_icon = icon_for_quick_app(app);
        tiles = tiles.child(
            div()
                .id(SharedString::from(format!("quick-app-tile-{}", app.id)))
                .w(px(76.0))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(7.0))
                .cursor_pointer()
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.launch_quick_app(device_id, app_clone.clone(), cx);
                }))
                .child(
                    div()
                        .w(px(48.0))
                        .h(px(48.0))
                        .rounded(theme.radius_panel)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.surface_subtle)
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(move |style| style.bg(theme.hover).border_color(theme.accent))
                        .child(Icon::new(tile_icon).size(px(22.0)).text_color(theme.accent)),
                )
                .child(
                    div()
                        .w_full()
                        .text_center()
                        .text_size(theme.text_xs)
                        .text_color(theme.foreground)
                        .line_clamp(2)
                        .child(app.name.clone()),
                ),
        );
    }

    tiles = tiles.child(
        div()
            .id("quick-app-add-tile")
            .w(px(76.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(7.0))
            .cursor_pointer()
            .on_click(cx.listener(move |view, _, window, cx| {
                view.open_quick_app_manager_modal(device_id, window, cx);
            }))
            .child(
                div()
                    .w(px(48.0))
                    .h(px(48.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.surface_subtle)
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(move |style| style.bg(theme.hover).border_color(theme.border_strong))
                    .child(
                        Icon::new(IconName::Plus)
                            .size(px(20.0))
                            .text_color(theme.muted),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .text_center()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child("添加"),
            ),
    );

    div()
        .id("device-quick-apps-section")
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("快速启动"),
                )
                .child(
                    Button::new("quick-apps-manage-btn")
                        .ghost()
                        .xsmall()
                        .label("应用管理")
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.open_quick_app_manager_modal(device_id, window, cx);
                        })),
                ),
        )
        .child(tiles)
        .into_any_element()
}

/// 按快速启动应用的 `icon_key`、显示名或可执行文件名挑选语义匹配的内置图标。
pub(crate) fn icon_for_quick_app(app: &QuickLaunchApp) -> IconName {
    icon_for_name_or_path(app.icon_key.as_deref(), &app.name, &app.executable_path)
}

/// 根据图标键、应用名称与可执行路径匹配清晰的 Lucide 语义图标，避免空洞统一占位。
pub(crate) fn icon_for_name_or_path(icon_key: Option<&str>, name: &str, path: &str) -> IconName {
    let probe = format!("{} {} {}", icon_key.unwrap_or_default(), name, path).to_ascii_lowercase();
    if probe.contains("edge")
        || probe.contains("chrome")
        || probe.contains("firefox")
        || probe.contains("safari")
        || probe.contains("browser")
    {
        IconName::Globe
    } else if probe.contains("code")
        || probe.contains("studio")
        || probe.contains("idea")
        || probe.contains("rustrover")
        || probe.contains("cursor")
    {
        IconName::Code
    } else if probe.contains("terminal")
        || probe.contains("powershell")
        || probe.contains("pwsh")
        || probe.contains("cmd")
        || probe.contains("bash")
        || probe.contains("iterm")
    {
        IconName::SquareTerminal
    } else if probe.contains("steam") || probe.contains("game") || probe.contains("epic") {
        IconName::Gamepad2
    } else if probe.contains("wechat")
        || probe.contains("weixin")
        || probe.contains("qq")
        || probe.contains("slack")
        || probe.contains("discord")
        || probe.contains("teams")
        || probe.contains("feishu")
    {
        IconName::MessageSquare
    } else if probe.contains("music") || probe.contains("spotify") {
        IconName::Music
    } else if probe.contains("obs") || probe.contains("vlc") || probe.contains("video") {
        IconName::Film
    } else if probe.contains("explorer") || probe.contains("finder") || probe.contains("folder") {
        IconName::Folder
    } else {
        IconName::AppWindow
    }
}
