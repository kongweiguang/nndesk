//! 设置视图主框架：顶部紧凑 4 分页下划线 Tab（`常规` | `安全` | `键盘` | `网络`），
//! 本文件负责分页导航、自动保存状态条与`常规`/`安全`两个分页，`键盘`/`网络`拆离至 `settings_tabs.rs`。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, PathPromptOptions, SharedString,
    assets::IconName,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::storage::ThemePreference;

use crate::{
    bridge::AssistAuthMode,
    console::{
        MainConsoleView, NoticeKind,
        settings_tabs::{choice_button, render_keyboard_tab, render_network_tab, setting_row},
        settings_update,
    },
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, section_header},
    },
};

/// 设置页顶部分页枚举：严格收拢为 4 个真实可用分组，零商业假开关。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SettingsTab {
    #[default]
    General,
    Security,
    Keyboard,
    Network,
}

impl SettingsTab {
    /// 按顺序返回全部分页定义及其展示名称。
    pub const fn all() -> [(Self, &'static str, &'static str); 4] {
        [
            (Self::General, "settings-tab-general", "常规"),
            (Self::Security, "settings-tab-security", "安全"),
            (Self::Keyboard, "settings-tab-keyboard", "键盘"),
            (Self::Network, "settings-tab-network", "网络"),
        ]
    }
}

/// 渲染 4 分页自动保存设置页，所有更改立即生效保存并在固定状态条反馈结果。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let tab_body = match view.settings_tab {
        SettingsTab::General => render_general_tab(view, theme, cx),
        SettingsTab::Security => render_security_tab(view, theme, cx),
        SettingsTab::Keyboard => render_keyboard_tab(view, theme, cx),
        SettingsTab::Network => render_network_tab(view, theme, cx),
    };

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
                                .text_size(theme.text_title)
                                .font_weight(FontWeight::BOLD)
                                .child("设置"),
                        )
                        .child(render_save_status_banner(view, theme)),
                )
                .child(render_tabs_bar(view.settings_tab, theme, cx)),
        )
        .child(tab_body)
        .into_any_element()
}

/// 渲染顶部紧凑下划线分页栏：`常规` | `安全` | `键盘` | `网络`。
fn render_tabs_bar(
    active: SettingsTab,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut bar = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(20.0))
        .border_b_1()
        .border_color(theme.border);

    for (tab, id, label) in SettingsTab::all() {
        let is_active = tab == active;
        bar = bar.child(
            div()
                .id(id)
                .relative()
                .pb(px(9.0))
                .pt(px(4.0))
                .cursor_pointer()
                .text_size(theme.text_sm)
                .font_weight(if is_active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if is_active { theme.accent } else { theme.muted })
                .hover(move |style| style.text_color(theme.foreground))
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.settings_tab = tab;
                    cx.notify();
                }))
                .child(label)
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

/// 固定高度自动保存状态提示：失败告警并保留草稿，正常显示修订号，绝不引起抖动。
fn render_save_status_banner(view: &MainConsoleView, theme: ThemeTokens) -> AnyElement {
    let (color, text) = if let Some(err) = &view.settings_save_error {
        (theme.danger, format!("自动保存失败（已保留草稿）：{err}"))
    } else if let Some(note) = &view.settings_status_note {
        (theme.success, note.clone())
    } else {
        (
            theme.subtle,
            format!(
                "修订号 #{} · 修改自动保存",
                view.settings_committed_revision
            ),
        )
    };

    div()
        .h(px(20.0))
        .flex()
        .items_center()
        .text_size(theme.text_xs)
        .text_color(color)
        .child(text)
        .into_any_element()
}

/// 渲染「常规」分页：上方展示外观主题、减动效、开机自启、防休眠、剪贴板口令自动识别与文件接收目录，下方挂入应用内更新卡片。
fn render_general_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let prefs = &view.ui_prefs;
    let current_theme = settings.theme;
    let receive_dir = prefs.file_receive_dir.clone();

    let general_card = panel_card(theme)
        .child(section_header(theme, "常规与系统集成", None))
        .child(setting_row(
            "外观主题",
            "即时切换浅色、深色或跟随操作系统明暗外观",
            true,
            theme,
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-theme-light",
                    "浅色",
                    current_theme == ThemePreference::Light,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::Light,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-theme-dark",
                    "深色",
                    current_theme == ThemePreference::Dark,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::Dark,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-theme-system",
                    "跟随系统",
                    current_theme == ThemePreference::System,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_settings_change(
                            |draft| draft.theme = ThemePreference::System,
                            window,
                            cx,
                        );
                    }),
                ))
                .into_any_element(),
        ))
        .child(setting_row(
            "减少动态效果",
            "禁用界面短过渡动效，提升静态视觉稳定性",
            true,
            theme,
            Switch::new("settings-reduce-motion")
                .checked(settings.reduce_motion)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    view.commit_settings_change(|draft| draft.reduce_motion = enabled, window, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "开机自动启动",
            "随系统登录自动启动 nnDesk 后台守护，保持设备随时在线可连",
            true,
            theme,
            Switch::new("settings-launch-startup")
                .checked(settings.launch_on_startup)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    view.commit_settings_change(
                        |draft| draft.launch_on_startup = enabled,
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "防止电脑休眠",
            "处于活跃远控或等待接入期间阻止系统自动休眠息屏",
            true,
            theme,
            Switch::new("settings-prevent-sleep")
                .checked(prefs.prevent_sleep)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    view.commit_ui_prefs_change(|p| p.prevent_sleep = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "远程协助剪贴板口令自动识别",
            "粘贴包含票据与验证码的完整分享口令时自动拆填目标与 PIN",
            true,
            theme,
            Switch::new("settings-clipboard-assist")
                .checked(prefs.clipboard_assist_auto_detect)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    view.commit_ui_prefs_change(|p| p.clipboard_assist_auto_detect = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "文件接收保存路径",
            "远端发送至本机的文件默认保存到该目录",
            false,
            theme,
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .max_w(px(220.0))
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(theme.radius_ctrl)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .truncate()
                        .child(receive_dir),
                )
                .child(
                    Button::new("settings-pick-receive-dir")
                        .small()
                        .icon(IconName::FolderOpen)
                        .label("更改目录")
                        .on_click(cx.listener(|_view, _, _, cx| {
                            let prompt = cx.prompt_for_paths(PathPromptOptions {
                                files: false,
                                directories: true,
                                multiple: false,
                                prompt: Some(SharedString::from("选择文件接收保存目录")),
                            });
                            cx.spawn(async move |this, cx| {
                                let Ok(Ok(Some(paths))) = prompt.await else {
                                    return;
                                };
                                let Some(dir) = paths.into_iter().next() else {
                                    return;
                                };
                                let dir_str = dir.to_string_lossy().into_owned();
                                let _ = this.update(cx, |view, cx| {
                                    view.commit_ui_prefs_change(
                                        |p| p.file_receive_dir = dir_str,
                                        cx,
                                    );
                                });
                            })
                            .detach();
                        })),
                )
                .into_any_element(),
        ));

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(general_card)
        .child(settings_update::render_update_card(view, theme, cx))
        .into_any_element()
}

/// 渲染「安全」分页：同账号控制权限、允许远程协助、验证方式与无人值守密码、协助文件互传权限。
fn render_security_tab(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let settings = &view.settings_draft;
    let prefs = &view.ui_prefs;
    let auth_mode = prefs.assist_auth_mode;
    let show_unattended_input = matches!(
        auth_mode,
        AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
    );

    panel_card(theme)
        .child(section_header(
            theme,
            "访问权限与安全校验",
            Some(SharedString::from("敏感密码仅通过系统加密 Vault 保存")),
        ))
        .child(setting_row(
            "允许同账号控制本设备",
            "同一自建账号下的已信任设备可直接连接本机而无需每次输入临时验证码",
            true,
            theme,
            Switch::new("settings-allow-same-account")
                .checked(prefs.allow_same_account_control)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    view.commit_ui_prefs_change(|p| p.allow_same_account_control = enabled, cx);
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "允许他人远程协助",
            "关闭后将拒绝来自外部临时票据与验证码的所有入站协助请求",
            true,
            theme,
            Switch::new("settings-allow-incoming-assist")
                .checked(settings.access_policy.allow_incoming)
                .on_click(cx.listener(|view, checked: &bool, window, cx| {
                    let enabled = *checked;
                    view.commit_settings_change(
                        |draft| draft.access_policy.allow_incoming = enabled,
                        window,
                        cx,
                    );
                    if view.settings_save_error.is_none() {
                        view.allow_remote_assist = enabled;
                    } else {
                        let persisted = view.bridge.settings().access_policy.allow_incoming;
                        view.allow_remote_assist = persisted;
                        view.settings_draft.access_policy.allow_incoming = persisted;
                    }
                }))
                .into_any_element(),
        ))
        .child(setting_row(
            "远程协助验证方式",
            "选择仅临时验证码、固定无人值守密码或两者均可验证接入",
            true,
            theme,
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(choice_button(
                    "settings-auth-pin",
                    "仅临时验证码",
                    auth_mode == AssistAuthMode::PinOnly,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_ui_prefs_change(
                            |p| p.assist_auth_mode = AssistAuthMode::PinOnly,
                            cx,
                        );
                        view.commit_settings_change(
                            |draft| draft.access_policy.allow_unattended = false,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-auth-unattended",
                    "固定无人值守密码",
                    auth_mode == AssistAuthMode::UnattendedOnly,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_ui_prefs_change(
                            |p| p.assist_auth_mode = AssistAuthMode::UnattendedOnly,
                            cx,
                        );
                        view.commit_settings_change(
                            |draft| draft.access_policy.allow_unattended = true,
                            window,
                            cx,
                        );
                    }),
                ))
                .child(choice_button(
                    "settings-auth-both",
                    "两者均可",
                    auth_mode == AssistAuthMode::Both,
                    theme,
                    cx.listener(|view, _, window, cx| {
                        view.commit_ui_prefs_change(
                            |p| p.assist_auth_mode = AssistAuthMode::Both,
                            cx,
                        );
                        view.commit_settings_change(
                            |draft| draft.access_policy.allow_unattended = true,
                            window,
                            cx,
                        );
                    }),
                ))
                .into_any_element(),
        ))
        .when(show_unattended_input, |card| {
            card.child(
                div()
                    .pb(px(12.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&view.unattended_password_input)),
                    )
                    .child(
                        Button::new("settings-save-unattended-pwd")
                            .primary()
                            .small()
                            .label("设置无人值守密码")
                            .on_click(cx.listener(|view, _, window, cx| {
                                let pwd =
                                    view.unattended_password_input.read(cx).value().to_string();
                                match view.bridge.set_unattended_password(&pwd) {
                                    Ok(()) => {
                                        view.unattended_password_input.update(cx, |s, cx| {
                                            s.set_value(String::new(), window, cx);
                                        });
                                        view.show_notice(
                                            NoticeKind::Success,
                                            "无人值守密码已加密写入系统 Vault",
                                            cx,
                                        );
                                    }
                                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                }
                            })),
                    ),
            )
        })
        .child(setting_row(
            "被远程协助时允许文件互传",
            "开启后远控协助方可通过低优先级安全通道与本机互传文件",
            false,
            theme,
            Switch::new("settings-allow-assist-files")
                .checked(prefs.allow_assist_file_transfer)
                .on_click(cx.listener(|view, checked: &bool, _, cx| {
                    let enabled = *checked;
                    view.commit_ui_prefs_change(|p| p.allow_assist_file_transfer = enabled, cx);
                }))
                .into_any_element(),
        ))
        .into_any_element()
}
