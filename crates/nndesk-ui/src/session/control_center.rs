//! 控制中心 11 项主悬浮菜单、8 大二级子菜单与三级级联飞出面板编排。
//!
//! 全链路采用 `deferred(anchored().snap_to_window_with_margin(px(8.0)))` 视口自适应防溢出定位，
//! 彻底解决窄窗与 `520×340` 小窗模式下二级/三级子菜单越界被裁切无法点击的问题。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Bounds, Context, MouseButton, Pixels, SharedString, Window, anchored,
    assets::IconName, deferred, div, point, prelude::*, px, size,
};

use crate::{
    session::{
        DEFERRED_PRIORITY_CC_FLYOUT, DEFERRED_PRIORITY_CC_MAIN, DEFERRED_PRIORITY_CC_SUBMENU,
        RemoteSessionView,
        control_center_submenus::{render_flyout, render_submenu, submenu_width_for},
        input_bridge::{LocalShortcutAction, current_local_os, format_local_shortcut},
        topbar::{effective_display_tabs, format_display_tab_title},
    },
    theme::{
        ThemeTokens,
        ui_popup::{menu_item_row, popup_divider, popup_surface},
        ui_surface::{control_center_right_offset_px, visible_window_control_count},
    },
};

/// 控制中心 11 项主菜单枚举（1:1 对齐 UU 远程与 `design.md` §2.2）。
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

    /// 返回主菜单项在列表中的行序，供二级级联子菜单计算垂直对齐偏移。
    pub fn row_index(self) -> usize {
        Self::ALL.iter().position(|item| *item == self).unwrap_or(0)
    }

    /// 判断当前主菜单项是否拥有二级级联子菜单。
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

/// 二级子菜单继续向左/内侧展开的三级飞出子面板类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlCenterFlyout {
    /// 显示屏 › 其他分辨率 ›
    OtherResolutions,
    /// 显示屏 › 其他缩放 ›
    OtherScales,
    /// 画质 › 自定义 ›（启用自定义码率 + 1~500 Mbps 连续滑块）
    CustomBitrate,
    /// 窗口 › 小窗不透明度 ›（100% / 80% / 60% / 40%）
    MiniOpacity,
    /// 安全 › 被控端防窥模式 ›
    PrivacyMode,
    /// 外设 › 鼠标模式 ›（智能鼠标 / 被控端鼠标 / 主控端鼠标）
    MouseMode,
}

/// 控制中心弹出菜单的瞬态交互状态（不持久化）。
#[derive(Clone, Debug, Default)]
pub struct ControlCenterState {
    pub open: bool,
    pub active_index: usize,
    pub open_submenu: Option<ControlCenterEntry>,
    pub open_flyout: Option<ControlCenterFlyout>,
}

impl ControlCenterState {
    /// 打开控制中心并重置默认焦点项。
    pub fn open_menu(&mut self) {
        self.open = true;
        self.active_index = 0;
        self.open_submenu = None;
        self.open_flyout = None;
    }

    /// 关闭控制中心及所有二/三级级联面板。
    pub fn close_menu(&mut self) {
        self.open = false;
        self.open_submenu = None;
        self.open_flyout = None;
    }

    /// 切换二级子菜单并自动清理不隶属该子菜单的三级飞出面板。
    pub fn set_open_submenu(&mut self, submenu: Option<ControlCenterEntry>) {
        if self.open_submenu != submenu {
            self.open_submenu = submenu;
            self.open_flyout = None;
        }
    }

    /// 幂等设置当前展开的三级飞出面板（供级联行悬停与点击共用，避免 hover 展开后再 click 误关回 `None`）。
    pub fn set_open_flyout(&mut self, flyout: Option<ControlCenterFlyout>) -> bool {
        if self.open_flyout != flyout {
            self.open_flyout = flyout;
            true
        } else {
            false
        }
    }

    /// 显式展开或收起指定三级飞出面板（供编程式切换使用；级联菜单行点击须走 `set_open_flyout` 幂等展开）。
    pub fn toggle_flyout(&mut self, flyout: ControlCenterFlyout) {
        self.open_flyout = if self.open_flyout == Some(flyout) {
            None
        } else {
            Some(flyout)
        };
    }

    /// 上下移动主菜单高亮索引，自动展开带子菜单项的二级级联面板。
    pub fn move_selection(&mut self, delta: isize) {
        let len = ControlCenterEntry::ALL.len() as isize;
        let next = (self.active_index as isize + delta).rem_euclid(len) as usize;
        self.active_index = next;
        let entry = ControlCenterEntry::ALL[next];
        self.set_open_submenu(entry.has_submenu().then_some(entry));
    }

    /// 返回当前高亮的主菜单条目。
    pub fn active_entry(&self) -> ControlCenterEntry {
        ControlCenterEntry::ALL[self.active_index % ControlCenterEntry::ALL.len()]
    }
}

/// 计算二级级联子菜单相对主菜单顶部的理想垂直偏移。
pub fn submenu_top_offset(entry: ControlCenterEntry, theme: ThemeTokens) -> Pixels {
    let row_h = f32::from(theme.metrics.cc_item_height);
    let raw = entry.row_index() as f32 * row_h;
    let max_offset = match entry {
        ControlCenterEntry::VirtualDisplay => 0.0,
        ControlCenterEntry::Quality | ControlCenterEntry::Security => row_h * 1.5,
        ControlCenterEntry::Peripherals => row_h * 2.5,
        ControlCenterEntry::Window | ControlCenterEntry::Tools => row_h * 3.5,
        _ => row_h * 5.0,
    };
    px(raw.min(max_offset))
}

/// 渲染控制中心主菜单、二级子菜单与可选三级飞出面板（全部经 `deferred(anchored().snap_to_window_with_margin(px(8.0)))` 防裁切）。
pub fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let fullscreen = window.is_fullscreen() || view.fullscreen_hud.is_active();
    let top_offset_px = if fullscreen { 44.0 } else { 40.0 };
    let viewport = window.viewport_size();
    let vw = f32::from(viewport.width).max(320.0);
    let vh = f32::from(viewport.height).max(220.0);
    let max_panel_h = (vh - 16.0).max(180.0);
    let menu_w = f32::from(theme.metrics.cc_menu_width);

    let main_x = if fullscreen {
        ((vw - menu_w) * 0.5).clamp(8.0, (vw - menu_w - 8.0).max(8.0))
    } else {
        let right_offset = control_center_right_offset_px(
            current_local_os(),
            false,
            f32::from(theme.metrics.window_control_width),
            visible_window_control_count(window),
        );
        (vw - right_offset - menu_w).clamp(8.0, (vw - menu_w - 8.0).max(8.0))
    };

    let active_entry = view.control_center.active_entry();
    let submenu_entry = view.control_center.open_submenu;
    let flyout_kind = view.control_center.open_flyout;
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
    let main_menu_el = div()
        .id("session-control-center-popover")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            menu.id("session-control-center-main-menu")
                .max_h(px((vh - top_offset_px - 10.0).max(180.0)))
                .overflow_y_scroll(),
        );

    div()
        .id("session-control-center-layer")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|view, _, window, cx| {
                view.close_control_center_with_focus(window, cx);
                cx.stop_propagation();
            }),
        )
        .child(
            deferred(
                anchored()
                    .position(point(px(main_x), px(top_offset_px)))
                    .anchor(Anchor::TopLeft)
                    .snap_to_window_with_margin(px(8.0))
                    .child(main_menu_el),
            )
            .with_priority(DEFERRED_PRIORITY_CC_MAIN),
        )
        .when_some(submenu_entry, |layer, entry| {
            let sub_top = (top_offset_px + f32::from(submenu_top_offset(entry, theme)))
                .clamp(8.0, (vh - 180.0).max(8.0));
            let main_target = Bounds::new(
                point(px(main_x), px(sub_top)),
                size(px(menu_w), theme.metrics.cc_item_height),
            );
            let sub_w = f32::from(submenu_width_for(entry, theme));
            let predicted_sub_x = if main_x - 6.0 - sub_w >= 8.0 {
                main_x - 6.0 - sub_w
            } else if main_x + menu_w + 6.0 + sub_w <= vw - 8.0 {
                main_x + menu_w + 6.0
            } else {
                8.0
            };

            let layer = layer.child(
                deferred(
                    anchored()
                        .attach(main_target, Anchor::TopLeft)
                        .anchor(Anchor::TopRight)
                        .offset(point(px(-6.0), px(0.0)))
                        .snap_to_window_with_margin(px(8.0))
                        .child(render_submenu(view, entry, px(max_panel_h), theme, cx)),
                )
                .with_priority(DEFERRED_PRIORITY_CC_SUBMENU),
            );

            if let Some(flyout) = flyout_kind {
                let flyout_top = (sub_top + 28.0).clamp(8.0, (vh - 160.0).max(8.0));
                let sub_target = Bounds::new(
                    point(px(predicted_sub_x), px(flyout_top)),
                    size(px(sub_w), theme.metrics.cc_sub_item_height),
                );
                layer.child(
                    deferred(
                        anchored()
                            .attach(sub_target, Anchor::TopLeft)
                            .anchor(Anchor::TopRight)
                            .offset(point(px(-6.0), px(0.0)))
                            .snap_to_window_with_margin(px(8.0))
                            .child(render_flyout(view, flyout, px(max_panel_h), theme, cx)),
                    )
                    .with_priority(DEFERRED_PRIORITY_CC_FLYOUT),
                )
            } else {
                layer
            }
        })
        .into_any_element()
}

/// 解析控制中心首行「显示屏 N (型号)」的真实标题，与顶栏页签命名保持 1:1 一致。
fn active_display_menu_label(view: &RemoteSessionView) -> String {
    let tabs = effective_display_tabs(&view.snapshot.displays);
    let physical_count = tabs.iter().filter(|d| !d.is_virtual).count();
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let mut virtual_ord = 0usize;
    for (idx, disp) in tabs.iter().enumerate() {
        if disp.is_virtual {
            virtual_ord += 1;
        }
        if disp.id == active_id {
            let is_super = disp.is_virtual && (physical_count == 0 || disp.name.contains("超级屏"));
            return format_display_tab_title(disp, idx, virtual_ord, is_super);
        }
    }
    tabs.first()
        .map(|d| {
            format_display_tab_title(
                d,
                0,
                usize::from(d.is_virtual),
                d.is_virtual && physical_count == 0,
            )
        })
        .unwrap_or_else(|| "显示屏 1".to_owned())
}

/// 返回主菜单条目的组件 ID、图标、展示文案、尾部提示与危险态标记。
fn main_entry_meta(
    entry: ControlCenterEntry,
    display_label: &str,
) -> (&'static str, IconName, &str, Option<&'static str>, bool) {
    let next_sc = format_local_shortcut(LocalShortcutAction::NextDisplay);
    let fs_sc = format_local_shortcut(LocalShortcutAction::ToggleFullscreen);
    match entry {
        ControlCenterEntry::VirtualDisplay => (
            "cc-item-vdisplay",
            IconName::MonitorPlay,
            display_label,
            Some("›"),
            false,
        ),
        ControlCenterEntry::NextDisplay => (
            "cc-item-next-display",
            IconName::Monitor,
            "切换下一个屏幕",
            Some(next_sc),
            false,
        ),
        ControlCenterEntry::Quality => (
            "cc-item-quality",
            IconName::SlidersHorizontal,
            "画质",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Window => (
            "cc-item-window",
            IconName::AppWindow,
            "窗口",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Audio => ("cc-item-audio", IconName::Volume2, "声音", Some("›"), false),
        ControlCenterEntry::Security => (
            "cc-item-security",
            IconName::Shield,
            "安全",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Peripherals => (
            "cc-item-peripherals",
            IconName::Gamepad2,
            "外设",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Tools => ("cc-item-tools", IconName::Wrench, "工具", Some("›"), false),
        ControlCenterEntry::More => (
            "cc-item-more",
            IconName::LayoutGrid,
            "更多",
            Some("›"),
            false,
        ),
        ControlCenterEntry::Fullscreen => (
            "cc-item-fullscreen",
            IconName::Maximize2,
            "全屏",
            Some(fs_sc),
            false,
        ),
        ControlCenterEntry::Disconnect => (
            "cc-item-disconnect",
            IconName::LogOut,
            "退出远控",
            None,
            true,
        ),
    }
}

/// 激活主菜单指定行并幂等同步其二级子菜单（若聚焦到显示屏菜单则按需拉取远端模式清单）。
fn activate_main_entry_submenu(
    view: &mut RemoteSessionView,
    idx: usize,
    entry: ControlCenterEntry,
    cx: &mut Context<RemoteSessionView>,
) {
    view.control_center.active_index = idx;
    view.control_center
        .set_open_submenu(entry.has_submenu().then_some(entry));
    if entry == ControlCenterEntry::VirtualDisplay {
        view.request_display_modes_if_needed();
    }
    cx.notify();
}

/// 渲染控制中心主菜单单行条目，绑定悬停展开子菜单与直接点击动作。
fn render_main_entry(
    idx: usize,
    entry: ControlCenterEntry,
    display_label: &str,
    highlighted: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let (id, icon, label, trailing, danger) = main_entry_meta(entry, display_label);

    menu_item_row(
        id,
        theme,
        icon,
        SharedString::from(label.to_owned()),
        trailing.map(SharedString::from),
        highlighted,
        danger,
    )
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .on_hover(cx.listener(move |view, hovered: &bool, _, cx| {
        if !*hovered {
            return;
        }
        view.cc_hover_generation = view.cc_hover_generation.wrapping_add(1);
        let hover_gen = view.cc_hover_generation;
        let already_open_other = view
            .control_center
            .open_submenu
            .is_some_and(|open| open != entry);
        if !already_open_other {
            activate_main_entry_submenu(view, idx, entry, cx);
        } else {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(90))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if view.control_center.open && view.cc_hover_generation == hover_gen {
                        activate_main_entry_submenu(view, idx, entry, cx);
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
            activate_main_entry_submenu(view, idx, other, cx);
        }
        _ => {}
    }))
    .into_any_element()
}
