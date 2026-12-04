//! 主控制台 `40px` 自定义无框极简标题栏：2B 陶瓷白·苹果蓝品牌图标 + `nnDesk`、拖动区、`[账号][设置]` 与原生窗口控制。
//!
//! 左侧彻底去除冗余技术状态胶囊，右侧人物图标直接切换「账号与同步」视图，齿轮图标切换 4 分页设置视图。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, SharedString, Window, WindowControlArea,
    assets::IconName,
    component::{Icon, Sizable as _, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};

use crate::{
    console::{ConsoleNav, MainConsoleView},
    session::input_bridge::current_local_os,
    theme::{
        ThemeTokens,
        ui_surface::{
            brand_mark, console_titlebar_budget, native_window_controls, titlebar_separator,
            visible_window_control_count,
        },
    },
};

/// 渲染主控制台顶部 `40px` 自定义无框极简标题栏，保证拖动区与可交互按钮互不遮挡，
/// 并在 macOS 上左侧预留 `76px` 红绿灯安全区、右侧隐藏 Windows 三键。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let height = theme.metrics.titlebar_height;
    let account_active = view.active_nav == ConsoleNav::Account;
    let settings_active = view.active_nav == ConsoleNav::Settings;
    let has_actionable_update = view.update_status.has_actionable_update();
    let settings_tooltip = if has_actionable_update {
        "应用设置（发现新版本）"
    } else {
        "应用设置"
    };
    let budget = console_titlebar_budget(
        current_local_os(),
        f32::from(theme.metrics.window_control_width),
        visible_window_control_count(window),
    );

    div()
        .id("console-titlebar")
        .h(height)
        .w_full()
        .flex_shrink_0()
        .pl(px(budget.left_inset_px))
        .pr(px(budget.right_edge_padding_px))
        .bg(theme.background)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(9.0))
                .flex_shrink_0()
                .child(brand_mark(22.0))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("nnDesk"),
                ),
        )
        .child(
            div()
                .id("console-titlebar-drag-space")
                .flex_1()
                .min_w(px(48.0))
                .h_full()
                .window_control_area(WindowControlArea::Drag),
        )
        .child(
            div()
                .flex()
                .items_center()
                .h_full()
                .flex_shrink_0()
                .gap(px(2.0))
                .child(titlebar_icon_button(
                    "titlebar-account",
                    IconName::User,
                    "账号与设备同步",
                    account_active,
                    false,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.toggle_account_nav(cx);
                    }),
                ))
                .child(titlebar_icon_button(
                    "titlebar-settings",
                    IconName::Settings,
                    settings_tooltip,
                    settings_active,
                    has_actionable_update,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.toggle_settings_nav(cx);
                    }),
                ))
                .when(budget.show_right_window_controls, |right| {
                    right
                        .child(titlebar_separator(theme))
                        .child(native_window_controls(
                            "console-win-ctrl",
                            height,
                            window,
                            theme,
                        ))
                }),
        )
        .into_any_element()
}

/// 渲染标题栏右侧 `32×30` 图标功能按钮，激活态采用选中底色与强调色，悬停保持中性叠层；
/// 当 `show_badge` 为真时在右上角叠加 `6px` 强调色提示圆点。
fn titlebar_icon_button(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    active: bool,
    show_badge: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let tip = SharedString::from(tooltip);
    div()
        .id(id)
        .relative()
        .w(px(32.0))
        .h(px(30.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(if active { theme.accent } else { theme.muted })
        .when(active, |btn| btn.bg(theme.selected))
        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(Icon::new(icon).small())
        .when(show_badge, |btn| {
            btn.child(
                div()
                    .absolute()
                    .top(px(4.0))
                    .right(px(4.0))
                    .w(px(6.0))
                    .h(px(6.0))
                    .rounded_full()
                    .bg(theme.accent),
            )
        })
        .into_any_element()
}
