//! 设置视图主框架：顶部紧凑 6 分页下划线 Tab（`常规` | `安全` | `键盘` | `网络` | `驱动` | `关于`），
//! 本文件负责分页导航、自动保存状态条与`常规`分页，`安全`拆离至 `settings_security_tab.rs`，
//! `键盘`/`网络`拆离至 `settings_tabs.rs`，`驱动`拆离至 `settings_drivers.rs`，`关于`拆离至 `settings_about.rs`。
//!
//! @author kongweiguang

mod general_tab;
pub mod security_tab;

use gpui_kit::{
    AnyElement, Context, FontWeight, KeyDownEvent, Role, SharedString, TestSupportExt as _,
    assets::IconName,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::HostServiceStatusSnapshot,
    console::{
        MainConsoleView, settings_about, settings_drivers, settings_drivers_actions,
        settings_tabs::{render_keyboard_tab, render_network_tab},
    },
    i18n::{t, tf},
    theme::ThemeTokens,
};

/// 设置页顶部分页枚举：6 个职责清晰且全部真实可用的分组（`常规`/`安全`/`键盘`/`网络`/`驱动`/`关于`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SettingsTab {
    #[default]
    General,
    Security,
    Keyboard,
    Network,
    Drivers,
    About,
}

impl SettingsTab {
    /// 按顺序返回当前平台可见的分页定义及其展示名称（非 Windows 平台隐藏仅支持 Windows 虚拟驱动的「驱动」分页）。
    pub fn visible_tabs() -> Vec<(Self, &'static str, &'static str)> {
        #[cfg(windows)]
        {
            vec![
                (
                    Self::General,
                    "settings-tab-general",
                    t("settings.tabs.general"),
                ),
                (
                    Self::Security,
                    "settings-tab-security",
                    t("settings.tabs.security"),
                ),
                (
                    Self::Keyboard,
                    "settings-tab-keyboard",
                    t("settings.tabs.keyboard"),
                ),
                (
                    Self::Network,
                    "settings-tab-network",
                    t("settings.tabs.network"),
                ),
                (
                    Self::Drivers,
                    "settings-tab-drivers",
                    t("settings.tabs.drivers"),
                ),
                (Self::About, "settings-tab-about", t("settings.tabs.about")),
            ]
        }
        #[cfg(not(windows))]
        {
            vec![
                (
                    Self::General,
                    "settings-tab-general",
                    t("settings.tabs.general"),
                ),
                (
                    Self::Security,
                    "settings-tab-security",
                    t("settings.tabs.security"),
                ),
                (
                    Self::Keyboard,
                    "settings-tab-keyboard",
                    t("settings.tabs.keyboard"),
                ),
                (
                    Self::Network,
                    "settings-tab-network",
                    t("settings.tabs.network"),
                ),
                (Self::About, "settings-tab-about", t("settings.tabs.about")),
            ]
        }
    }

    /// 按顺序返回全部分页定义及其展示名称（供跨平台单元测试枚举全部分页）。
    pub fn all() -> [(Self, &'static str, &'static str); 6] {
        [
            (
                Self::General,
                "settings-tab-general",
                t("settings.tabs.general"),
            ),
            (
                Self::Security,
                "settings-tab-security",
                t("settings.tabs.security"),
            ),
            (
                Self::Keyboard,
                "settings-tab-keyboard",
                t("settings.tabs.keyboard"),
            ),
            (
                Self::Network,
                "settings-tab-network",
                t("settings.tabs.network"),
            ),
            (
                Self::Drivers,
                "settings-tab-drivers",
                t("settings.tabs.drivers"),
            ),
            (Self::About, "settings-tab-about", t("settings.tabs.about")),
        ]
    }
}

/// 渲染 6 分页自动保存设置页，所有配置更改立即生效保存并在固定状态条反馈结果。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let effective_tab = if !cfg!(windows) && view.settings_tab == SettingsTab::Drivers {
        SettingsTab::General
    } else {
        view.settings_tab
    };
    let tab_body = match effective_tab {
        SettingsTab::General => general_tab::render_general_tab(view, theme, cx),
        SettingsTab::Security => security_tab::render_security_tab(view, theme, cx),
        SettingsTab::Keyboard => render_keyboard_tab(view, theme, cx),
        SettingsTab::Network => render_network_tab(view, theme, cx),
        SettingsTab::Drivers => settings_drivers::render_drivers_tab(view, theme, cx),
        SettingsTab::About => settings_about::render_about_tab(view, theme, cx),
    };
    let has_actionable_update = view.update_status.has_actionable_update();

    div()
        .id("console-pane-settings")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(16.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.text_title)
                                .font_weight(FontWeight::BOLD)
                                .child(t("settings.title")),
                        )
                        .child(render_save_status_banner(view, theme, cx)),
                )
                .child(render_tabs_bar(
                    effective_tab,
                    has_actionable_update,
                    theme,
                    cx,
                )),
        )
        .child(tab_body)
        .into_any_element()
}

/// 渲染顶部紧凑下划线分页栏（具备 `Role::TabList` / `Role::Tab`、键盘焦点环、方向键与回车/空格切换）。
fn render_tabs_bar(
    active: SettingsTab,
    has_actionable_update: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let tabs = SettingsTab::visible_tabs();
    let tab_count = tabs.len();
    let mut bar = div()
        .id("settings-tabs-bar")
        .role(Role::TabList)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(px(20.0))
        .gap_y(px(4.0))
        .border_b_1()
        .border_color(theme.border);

    for (idx, (tab, id, label)) in tabs.iter().copied().enumerate() {
        let is_active = tab == active;
        let show_dot = tab == SettingsTab::About && has_actionable_update;
        let prev_tab = tabs[(idx + tab_count - 1) % tab_count].0;
        let next_tab = tabs[(idx + 1) % tab_count].0;
        bar = bar.child(
            div()
                .id(id)
                .test_support()
                .role(Role::Tab)
                .aria_label(label)
                .aria_selected(is_active)
                .tab_stop(true)
                .relative()
                .pb(px(9.0))
                .pt(px(4.0))
                .px(px(2.0))
                .rounded(theme.radius_sm)
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(theme.text_sm)
                .font_weight(if is_active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if is_active { theme.accent } else { theme.muted })
                .hover(move |style| style.text_color(theme.foreground))
                .focus_visible(move |style| style.border_1().border_color(theme.accent))
                .on_key_down(cx.listener(move |view, ev: &KeyDownEvent, window, cx| {
                    let key = ev.keystroke.key.to_ascii_lowercase();
                    let target = match key.as_str() {
                        "right" | "arrowright" => Some(next_tab),
                        "left" | "arrowleft" => Some(prev_tab),
                        "enter" | "space" | " " => Some(tab),
                        _ => None,
                    };
                    if let Some(target) = target {
                        switch_settings_tab(view, target, window, cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }))
                .on_click(cx.listener(move |view, _, window, cx| {
                    switch_settings_tab(view, tab, window, cx);
                }))
                .child(label)
                .when(show_dot, |el| {
                    el.child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(theme.accent))
                })
                .when(is_active, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(2.0))
                            .rounded_full()
                            .bg(theme.accent),
                    )
                }),
        );
    }

    bar.into_any_element()
}

/// 统一设置页签切换动作：同步对应快照并在切到「关于」时收起重复浮层。
fn switch_settings_tab(
    view: &mut MainConsoleView,
    tab: SettingsTab,
    window: &mut gpui_kit::Window,
    cx: &mut Context<MainConsoleView>,
) {
    view.settings_tab = tab;
    if tab == SettingsTab::General {
        view.host_service_status = view.bridge.host_service_status();
        view.hardware_codec_status = view.bridge.hardware_codec_status();
    } else if tab == SettingsTab::Security {
        view.sync_security_tab_snapshot();
    } else if tab == SettingsTab::About {
        view.update_status = view.bridge.update_status();
        view.update_panel.dismiss(&view.update_status);
    } else if tab == SettingsTab::Drivers {
        settings_drivers_actions::trigger_silent_refresh_peripheral_drivers(view, window, cx);
    }
    cx.notify();
}

/// 设置页顶部状态条语义色调分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsBannerTone {
    Danger,
    Warning,
    Success,
    Subtle,
}

/// 设置页顶部状态条纯展示模型（用于外置测试确定性验证保存失败与委派同步失败的分离）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingsStatusBanner {
    pub tone: SettingsBannerTone,
    pub text: String,
}

/// 统一按「本地保存错误 > 后台同步错误」优先级解析最近一次设置错误文本。
pub fn resolve_last_settings_error<'a>(
    save_error: Option<&'a str>,
    sync_error: Option<&'a str>,
) -> Option<&'a str> {
    save_error.or(sync_error)
}

/// 纯函数：区分本地自动保存失败（带「已保留草稿」）与委派服务同步警告/错误。
///
/// 优先级：本地保存失败 > 委派服务同步异常 > 最近操作成功提示 > 修订号默认占位。
pub fn describe_settings_status_banner(
    save_error: Option<&str>,
    sync_error: Option<&str>,
    status_note: Option<&str>,
    committed_revision: u64,
) -> SettingsStatusBanner {
    if let Some(err) = save_error {
        return SettingsStatusBanner {
            tone: SettingsBannerTone::Danger,
            text: tf("settings.status.auto_save_failed", &[("err", err)]),
        };
    }
    if let Some(err) = sync_error {
        return SettingsStatusBanner {
            tone: SettingsBannerTone::Warning,
            text: err.to_owned(),
        };
    }
    if let Some(note) = status_note {
        return SettingsStatusBanner {
            tone: SettingsBannerTone::Success,
            text: note.to_owned(),
        };
    }
    let rev = committed_revision.to_string();
    SettingsStatusBanner {
        tone: SettingsBannerTone::Subtle,
        text: tf("settings.status.revision_hint", &[("rev", rev.as_str())]),
    }
}

/// 固定高度自动保存/同步状态提示：失败告警时保留草稿并提供「重试」恢复动作；
/// 「关于」分页在无错误时保持同高静默占位防止切换抖动。
fn render_save_status_banner(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    if view.settings_tab == SettingsTab::About
        && view.settings_save_error.is_none()
        && view.settings_sync_error.is_none()
    {
        return div().h(px(20.0)).into_any_element();
    }
    let banner = describe_settings_status_banner(
        view.settings_save_error.as_deref(),
        view.settings_sync_error.as_deref(),
        view.settings_status_note.as_deref(),
        view.settings_committed_revision,
    );
    let show_retry = matches!(
        banner.tone,
        SettingsBannerTone::Danger | SettingsBannerTone::Warning
    );
    let color = match banner.tone {
        SettingsBannerTone::Danger => theme.danger,
        SettingsBannerTone::Warning => theme.warning_text,
        SettingsBannerTone::Success => theme.success_text,
        SettingsBannerTone::Subtle => theme.muted,
    };
    let tooltip_text = SharedString::from(banner.text.clone());

    div()
        .id("settings-save-status-banner")
        .test_support()
        .flex_1()
        .min_w_0()
        .h(px(24.0))
        .flex()
        .items_center()
        .justify_end()
        .gap(px(6.0))
        .text_size(theme.text_xs)
        .text_color(color)
        .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
        .child(div().min_w_0().truncate().child(banner.text))
        .when(show_retry, |row| {
            row.child(
                Button::new("settings-banner-retry-sync")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .label(t("console.quick_apps.retry"))
                    .on_click(cx.listener(|view, _, window, cx| {
                        if view.settings_save_error.is_some() {
                            let _ = view.commit_settings_change(|_| {}, window, cx);
                        } else if view.settings_sync_error.is_some() {
                            view.retry_host_service_connection_async(cx);
                        }
                    })),
            )
        })
        .into_any_element()
}

/// 根据后台系统服务运行态生成「开机自动启动」设置行描述，避免系统服务托管模式下误导用户。
pub fn auto_start_setting_description(host_service: &HostServiceStatusSnapshot) -> &'static str {
    if host_service.supported
        && host_service.installed
        && host_service.running
        && !host_service.starting
        && !host_service.stopping
        && host_service.delegated_active
    {
        t("settings.general.autostart_desc_delegated")
    } else {
        t("settings.general.autostart_desc_normal")
    }
}
