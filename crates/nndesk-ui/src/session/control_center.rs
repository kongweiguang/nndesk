//! 控制中心 11 项主悬浮菜单状态与入口渲染，严格对齐 `design.md` §2.2 与 UU 级交互分层。
//!
//! 左侧二级级联子菜单拆分在 `control_center_display.rs`、`control_center_quality.rs` 与
//! `control_center_submenus.rs`；全屏模式下自动居中锚定于顶部全屏悬浮栏正下方。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, MouseButton, SharedString, Window, assets::IconName, div, prelude::*, px,
};

use crate::{
    session::{
        RemoteSessionView,
        control_center_submenus::render_submenu,
        input_bridge::{LocalShortcutAction, current_local_os, format_local_shortcut},
        topbar::display_tab_label,
    },
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
        ui_surface::{control_center_right_offset_px, visible_window_control_count},
    },
};

/// 控制中心 11 项主菜单枚举（与原型和 `design.md` §2.2 逐项对应）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlCenterEntry {
    VirtualDisplay,
    NextDisplay,
    Quality,
    Window,
    Audio,
    Security,
    Peripherals,
    Tools,
    More,
    Fullscreen,
    Disconnect,
}

impl ControlCenterEntry {
    /// 返回主菜单固定有序列表，用于键盘上下循环导航。
    pub const ALL: [Self; 11] = [
        Self::VirtualDisplay,
        Self::NextDisplay,
        Self::Quality,
        Self::Window,
        Self::Audio,
        Self::Security,
        Self::Peripherals,
        Self::Tools,
        Self::More,
        Self::Fullscreen,
        Self::Disconnect,
    ];

    /// 返回主菜单项在列表中的行序，供左侧二级级联子菜单计算垂直对齐偏移。
    pub fn row_index(self) -> usize {
        Self::ALL.iter().position(|item| *item == self).unwrap_or(0)
    }

    /// 判断当前主菜单项是否拥有左侧二级级联子菜单。
    pub const fn has_submenu(self) -> bool {
        matches!(
            self,
            Self::VirtualDisplay
                | Self::Quality
                | Self::Window
                | Self::Audio
                | Self::Security
                | Self::Peripherals
                | Self::Tools
                | Self::More
        )
    }
}

/// 控制中心弹出菜单的瞬态交互状态（不持久化）。
#[derive(Clone, Debug, Default)]
pub struct ControlCenterState {
    pub open: bool,
    pub active_index: usize,
    pub open_submenu: Option<ControlCenterEntry>,
}

impl ControlCenterState {
    /// 打开控制中心并重置默认焦点项。
    pub fn open_menu(&mut self) {
        self.open = true;
        self.active_index = 0;
        self.open_submenu = None;
    }

    /// 关闭控制中心及所有二级子菜单。
    pub fn close_menu(&mut self) {
        self.open = false;
        self.open_submenu = None;
    }

    /// 上下移动主菜单高亮索引，自动展开带子菜单项的左侧级联面板。
    pub fn move_selection(&mut self, delta: isize) {
        let len = ControlCenterEntry::ALL.len() as isize;
        let next = (self.active_index as isize + delta).rem_euclid(len) as usize;
        self.active_index = next;
        let entry = ControlCenterEntry::ALL[next];
        self.open_submenu = entry.has_submenu().then_some(entry);
    }

    /// 返回当前高亮的主菜单条目。
    pub fn active_entry(&self) -> ControlCenterEntry {
        ControlCenterEntry::ALL[self.active_index % ControlCenterEntry::ALL.len()]
    }
}

/// 计算左侧二级级联子菜单相对主菜单顶部的垂直偏移，锚定当前悬停行并做底部防溢出钳制。
pub fn submenu_top_offset(entry: ControlCenterEntry, theme: ThemeTokens) -> gpui_kit::Pixels {
    let row_h = f32::from(theme.metrics.cc_item_height);
    let raw = entry.row_index() as f32 * row_h;
    // 主菜单总高约 11 * 34 + 分隔与内边距 ≈ 396px，按各子菜单高度做防溢出钳制
    let max_offset = match entry {
        ControlCenterEntry::VirtualDisplay => 0.0,
        ControlCenterEntry::Quality | ControlCenterEntry::Security => row_h * 2.0,
        ControlCenterEntry::Peripherals => row_h * 3.0,
        ControlCenterEntry::Window | ControlCenterEntry::Tools => row_h * 4.5,
        _ => row_h * 6.0,
    };
    px(raw.min(max_offset))
}

/// 渲染控制中心主弹出菜单（窗口态右缘贴齐`控制中心`，全屏态水平居中于全屏悬浮栏正下方）及其左侧二级级联子菜单。
///
/// 按当前窗口视口高度动态计算主菜单与子菜单最大高度并启用纵向滚动，确保在 `500px` 最小窗、`340px` 小窗或高 DPI 缩放下绝不裁切。
pub fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let fullscreen = window.is_fullscreen() || view.fullscreen_hud.is_active();
    let top_offset_px = if fullscreen { 44.0 } else { 40.0 };
    let top_offset = px(top_offset_px);
    let viewport_h = f32::from(window.viewport_size().height);
    let max_menu_h = (viewport_h - top_offset_px - 12.0).max(200.0);
    let active_entry = view.control_center.active_entry();
    let submenu_entry = view.control_center.open_submenu;
    let display_entry_label = active_display_menu_label(view);

    let mut menu = popup_surface(theme, theme.metrics.cc_menu_width);
    for (idx, entry) in ControlCenterEntry::ALL.iter().copied().enumerate() {
        if entry == ControlCenterEntry::Fullscreen {
            menu = menu.child(popup_divider(theme));
        }
        let highlighted =
            entry == active_entry && (submenu_entry == Some(entry) || !entry.has_submenu());
        menu = menu.child(render_main_entry(
            idx,
            entry,
            &display_entry_label,
            highlighted,
            theme,
            cx,
        ));
    }
    let menu = menu
        .id("session-control-center-main-menu")
        .max_h(px(max_menu_h))
        .overflow_y_scroll();

    let menu_cluster = div()
        .id("session-control-center-popover")
        .relative()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(menu)
        .when_some(submenu_entry, |host, entry| {
            let raw_sub_top = f32::from(submenu_top_offset(entry, theme));
            let max_sub_top = (max_menu_h - 200.0).max(0.0);
            let clamped_sub_top = raw_sub_top.min(max_sub_top);
            let max_submenu_h = (max_menu_h - clamped_sub_top).max(200.0);
            host.child(
                div()
                    .absolute()
                    .top(px(clamped_sub_top))
                    .right_full()
                    .pr(px(6.0))
                    .child(render_submenu(view, entry, px(max_submenu_h), theme, cx)),
            )
        });

    if fullscreen {
        div()
            .id("session-control-center-fullscreen-host")
            .absolute()
            .top(top_offset)
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(menu_cluster)
            .into_any_element()
    } else {
        let right_offset = px(control_center_right_offset_px(
            current_local_os(),
            false,
            f32::from(theme.metrics.window_control_width),
            visible_window_control_count(window),
        ));
        div()
            .id("session-control-center-windowed-host")
            .absolute()
            .top(top_offset)
            .right(right_offset)
            .child(menu_cluster)
            .into_any_element()
    }
}

/// 解析控制中心首行「显示屏 N」的友好标题，优先显示当前活跃显示器标签（如 `显示屏 1` / `超级屏`）。
fn active_display_menu_label(view: &RemoteSessionView) -> String {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    view.snapshot
        .displays
        .iter()
        .find(|d| d.id == active_id)
        .or_else(|| view.snapshot.displays.first())
        .map(display_tab_label)
        .unwrap_or_else(|| "显示屏 1".to_owned())
}

/// 渲染控制中心主菜单单行条目，绑定悬停展开子菜单（进入显示屏菜单自动请求可选分辨率）与直接点击动作。
fn render_main_entry(
    idx: usize,
    entry: ControlCenterEntry,
    display_label: &str,
    highlighted: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let (id, icon, label, trailing, danger): (
        &'static str,
        IconName,
        SharedString,
        Option<&'static str>,
        bool,
    ) = match entry {
        ControlCenterEntry::VirtualDisplay => (
            "cc-item-vdisplay",
            IconName::MonitorPlay,
            SharedString::from(display_label.to_owned()),
            Some("›"),
            false,
        ),
        ControlCenterEntry::NextDisplay => (
            "cc-item-next-display",
            IconName::Monitor,
            SharedString::from("切换下一个屏幕"),
            Some(format_local_shortcut(LocalShortcutAction::NextDisplay)),
            false,
        ),
        ControlCenterEntry::Quality => (
            "cc-item-quality",
            IconName::SlidersHorizontal,
            SharedString::from("画质"),
            Some("›"),
            false,
        ),
        ControlCenterEntry::Window => (
            "cc-item-window",
            IconName::AppWindow,
            SharedString::from("窗口"),
            Some("›"),
            false,
        ),
        ControlCenterEntry::Audio => (
            "cc-item-audio",
            IconName::Volume2,
            SharedString::from("声音"),
            Some("›"),
            false,
        ),
        ControlCenterEntry::Security => (
            "cc-item-security",
            IconName::Shield,
            SharedString::from("安全"),
            Some("›"),
            false,
        ),
        ControlCenterEntry::Peripherals => (
            "cc-item-peripherals",
            IconName::Gamepad2,
            SharedString::from("外设"),
            Some("›"),
            false,
        ),
        ControlCenterEntry::Tools => (
            "cc-item-tools",
            IconName::Wrench,
            SharedString::from("工具"),
            Some("›"),
            false,
        ),
        ControlCenterEntry::More => (
            "cc-item-more",
            IconName::LayoutGrid,
            SharedString::from("更多"),
            Some("›"),
            false,
        ),
        ControlCenterEntry::Fullscreen => (
            "cc-item-fullscreen",
            IconName::Maximize2,
            SharedString::from("全屏"),
            Some(format_local_shortcut(LocalShortcutAction::ToggleFullscreen)),
            false,
        ),
        ControlCenterEntry::Disconnect => (
            "cc-item-disconnect",
            IconName::LogOut,
            SharedString::from("退出远控"),
            None,
            true,
        ),
    };

    menu_item_row(
        id,
        theme,
        icon,
        label,
        trailing.map(SharedString::from),
        highlighted,
        danger,
    )
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .on_hover(cx.listener(move |view, hovered: &bool, _, cx| {
        if !*hovered {
            return;
        }
        // 首次打开子菜单时 0ms 即时响应；已在展开某二级菜单时施加 90ms 悬停意图缓冲，
        // 消除斜向移动鼠标进入左侧二级菜单途中擦过相邻主项引发的子菜单闪烁误切。
        view.cc_hover_generation = view.cc_hover_generation.wrapping_add(1);
        let hover_gen = view.cc_hover_generation;
        let already_open_other = view
            .control_center
            .open_submenu
            .is_some_and(|open| open != entry);
        if !already_open_other {
            view.control_center.active_index = idx;
            view.control_center.open_submenu = entry.has_submenu().then_some(entry);
            if entry == ControlCenterEntry::VirtualDisplay {
                view.request_display_modes_if_needed();
            }
            cx.notify();
        } else {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(90))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if view.control_center.open && view.cc_hover_generation == hover_gen {
                        view.control_center.active_index = idx;
                        view.control_center.open_submenu = entry.has_submenu().then_some(entry);
                        if entry == ControlCenterEntry::VirtualDisplay {
                            view.request_display_modes_if_needed();
                        }
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }))
    .on_click(cx.listener(move |view, _, window, cx| match entry {
        ControlCenterEntry::NextDisplay => {
            view.switch_next_display(cx);
            view.close_control_center_with_focus(window, cx);
        }
        ControlCenterEntry::Fullscreen => {
            view.close_control_center_with_focus(window, cx);
            view.toggle_fullscreen(window, cx);
        }
        ControlCenterEntry::Disconnect => {
            view.close_control_center(cx);
            view.disconnect_session("用户主动退出远控", cx);
        }
        other if other.has_submenu() => {
            view.control_center.active_index = idx;
            view.control_center.open_submenu = Some(other);
            if other == ControlCenterEntry::VirtualDisplay {
                view.request_display_modes_if_needed();
            }
            cx.notify();
        }
        _ => {}
    }))
    .into_any_element()
}
