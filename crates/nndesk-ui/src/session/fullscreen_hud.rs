//! 独占全屏顶部悬浮栏状态机与视图：进入后展示 `2500ms` 自动淡出，悬停/固定/菜单展开常驻。
//!
//! 每次进入或退出全屏均递增 `generation`，确保迟到的旧定时器回调绝不收起新一轮全屏悬浮栏。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, Context, FontWeight, MouseButton,
    assets::IconName,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use crate::{
    session::RemoteSessionView,
    theme::{ThemeTokens, UI_TRANSITION_DURATION, is_motion_allowed, ui_surface::status_dot},
};

/// 进入独占全屏后顶部悬浮栏自动保持展开的初始时长（`2500ms`）。
pub const FULLSCREEN_INITIAL_REVEAL_DURATION: Duration = Duration::from_millis(2500);

/// 独占全屏顶部悬浮栏纯状态机，独立于 GPUI 渲染循环以便在 `tests/fullscreen_hud.rs` 全面验证。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FullscreenHudState {
    active: bool,
    initial_reveal: bool,
    generation: u64,
    hovered: bool,
    pinned: bool,
    menu_open: bool,
    hide_trigger_strip: bool,
}

impl FullscreenHudState {
    /// 切换独占全屏激活态，强制递增 `generation` 并返回最新代次供调用方绑定延时回调。
    pub fn set_active(&mut self, active: bool) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.active = active;
        self.initial_reveal = active;
        self.hovered = false;
        self.pinned = false;
        self.menu_open = false;
        self.generation
    }

    /// 按系统窗口真实全屏状态对齐 HUD：一致时返回 `None`，不一致时切换状态并返回新代次。
    pub fn sync_with_window_fullscreen(&mut self, window_fullscreen: bool) -> Option<u64> {
        if self.active == window_fullscreen {
            return None;
        }
        Some(self.set_active(window_fullscreen))
    }

    /// 响应 `2500ms` 初始展开到期回调；仅当 `generation` 完全匹配且仍处于全屏时才允许收起。
    pub fn on_initial_reveal_timeout(&mut self, generation: u64) -> bool {
        if self.active && self.generation == generation && self.initial_reveal {
            self.initial_reveal = false;
            return true;
        }
        false
    }

    /// 更新鼠标悬停状态，返回展开可见性是否发生变化。
    pub fn set_hovered(&mut self, hovered: bool) -> bool {
        if self.hovered == hovered {
            return false;
        }
        let before = self.is_revealed();
        self.hovered = hovered;
        self.is_revealed() != before
    }

    /// 切换固定常驻标志，固定期间悬浮栏不因离开顶部边缘而自动淡出。
    pub fn toggle_pinned(&mut self) -> bool {
        self.pinned = !self.pinned;
        self.pinned
    }

    /// 同步控制中心菜单展开态，菜单打开期间悬浮栏保持可见防止触发器被卸载。
    pub fn set_menu_open(&mut self, open: bool) {
        self.menu_open = open;
    }

    /// 设置全屏收起时是否隐藏顶部 4px 细触发条（仍支持顶部悬停与 `Ctrl+Alt+M` / `Ctrl+Alt+F` 唤醒）。
    pub fn set_hide_trigger_strip(&mut self, hide: bool) {
        self.hide_trigger_strip = hide;
    }

    /// 切换「全屏状态隐藏悬浮条」偏好并返回最新状态。
    pub fn toggle_hide_trigger_strip(&mut self) -> bool {
        self.hide_trigger_strip = !self.hide_trigger_strip;
        self.hide_trigger_strip
    }

    /// 返回是否启用了「全屏状态隐藏悬浮条」偏好。
    pub const fn is_trigger_strip_hidden(&self) -> bool {
        self.hide_trigger_strip
    }

    /// 返回当前是否应绘制可见的 4px 顶部细触发条。
    pub const fn should_render_trigger_strip(&self) -> bool {
        self.active && !self.is_revealed() && !self.hide_trigger_strip
    }

    /// 返回当前是否处于独占全屏模式。
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// 返回当前单调递增的状态代次。
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// 返回是否处于固定常驻态。
    pub const fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// 返回当前悬浮栏是否应处于展开态；四类保活条件全部释放后才收起为顶部细条。
    pub const fn is_revealed(&self) -> bool {
        self.active && (self.initial_reveal || self.hovered || self.pinned || self.menu_open)
    }
}

/// 渲染绝对定位的全屏顶部悬浮栏：展开时显示设备/计时/固定/控制中心/退出全屏，收起时仅保留细触发条。
pub fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let revealed = view.fullscreen_hud.is_revealed();
    let pinned = view.fullscreen_hud.is_pinned();
    let online = view.is_streaming();
    let timer_text = view.formatted_elapsed();
    let allow_motion = is_motion_allowed(cx);

    let mut hud = div()
        .id("nndesk-fullscreen-hud")
        .flex()
        .items_center()
        .justify_center()
        .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
            view.fullscreen_hud.set_hovered(*hovered);
            cx.notify();
        }))
        .on_mouse_move(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .on_scroll(cx.listener(|_, _, _, cx| cx.stop_propagation()));

    for button in MouseButton::all() {
        hud = hud
            .on_mouse_down(button, cx.listener(|_, _, _, cx| cx.stop_propagation()))
            .on_mouse_up(button, cx.listener(|_, _, _, cx| cx.stop_propagation()));
    }

    if revealed {
        let bar = div()
            .id("nndesk-fullscreen-bar")
            .occlude()
            .h(px(36.0))
            .px(px(12.0))
            .gap(px(10.0))
            .rounded_b(theme.radius_panel)
            .border_1()
            .border_t_0()
            .border_color(theme.popup_border)
            .bg(theme.popup_surface)
            .text_color(theme.foreground)
            .shadow_lg()
            .flex()
            .items_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(status_dot(theme, online))
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(view.device_name.clone()),
                    )
                    .child(
                        div()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(timer_text),
                    ),
            )
            .child(
                Button::new("fs-hud-control-center")
                    .ghost()
                    .xsmall()
                    .icon(IconName::SlidersHorizontal)
                    .label("控制中心")
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.toggle_control_center(Some(window), cx);
                    })),
            )
            .child(
                Button::new("fs-hud-pin")
                    .ghost()
                    .xsmall()
                    .icon(if pinned {
                        IconName::PinOff
                    } else {
                        IconName::Pin
                    })
                    .tooltip(if pinned {
                        "取消固定"
                    } else {
                        "固定悬浮栏"
                    })
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.fullscreen_hud.toggle_pinned();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("fs-hud-exit-fullscreen")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Minimize2)
                    .label("退出全屏")
                    .tooltip(format!(
                        "退出全屏 ({})",
                        crate::session::input_bridge::format_local_shortcut(
                            crate::session::input_bridge::LocalShortcutAction::ToggleFullscreen,
                        )
                    ))
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.toggle_fullscreen(window, cx);
                    })),
            );

        if allow_motion {
            hud = hud.child(bar.with_animation(
                "nndesk-fullscreen-reveal",
                Animation::new(UI_TRANSITION_DURATION),
                |bar, progress| bar.opacity(progress),
            ));
        } else {
            hud = hud.child(bar);
        }
    } else {
        let show_strip = view.fullscreen_hud.should_render_trigger_strip();
        hud = hud.w(px(300.0)).h(px(12.0)).when(show_strip, |strip_host| {
            strip_host.child(
                div()
                    .w(px(88.0))
                    .h(px(4.0))
                    .rounded_full()
                    .bg(theme.subtle.opacity(0.55)),
            )
        });
    }

    div()
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .flex()
        .justify_center()
        .child(hud)
        .into_any_element()
}
