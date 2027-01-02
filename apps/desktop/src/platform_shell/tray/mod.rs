//! 跨平台轻量系统托盘薄封装（委托 `kong_desktop_platform::DesktopTray`）。
//!
//! 根治说明（Bug #15）：
//! - UTF-16 代理项安全 127 单元截断与 Linux SNI fail-closed 探测已统一收口至 `kong-desktop-platform`；
//! - 本模块仅保留 NNDesk 品牌两态图标、业务菜单文案与 `TrayAction` 映射。
//!
//! @author kongweiguang

mod icon;

use std::{cell::RefCell, collections::HashSet, sync::Arc};

use kong_desktop_platform::{
    DesktopTray as KongTray, DesktopTrayConfig, MAX_TRAY_TOOLTIP_UTF16_UNITS, TrayEvent,
    TrayMenuEntry, truncate_utf16_with_ellipsis,
};
use nndesk_ui::{
    IncomingControllerSession,
    i18n::{Locale, current_locale, t, tf},
};
use tracing::warn;
#[cfg(not(target_os = "macos"))]
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

pub use icon::{
    BRAND_TRAY_ICON_PNG, TRAY_ICON_SIZE, apply_controlled_badge_rgba, build_brand_tray_icon,
    build_controlled_tray_icon, decode_tray_icon_rgba,
};

const TRAY_MENU_SHOW_ID: &str = "nndesk.tray.show";
const TRAY_MENU_BEING_CONTROLLED_ID: &str = "nndesk.tray.being-controlled";
const TRAY_MENU_DISCONNECT_ALL_ID: &str = "nndesk.tray.disconnect-all";
const TRAY_MENU_QUIT_ID: &str = "nndesk.tray.quit";

/// 系统托盘投递给 GPUI 窗口编排层的用户意图动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayAction {
    ShowConsole,
    OpenBeingControlled,
    DisconnectAllControllers,
    Quit,
}

struct TrayAppliedState {
    icon_active: Option<bool>,
    menu_active: Option<bool>,
    tooltip: Option<String>,
    last_locale: Option<Locale>,
}

/// 进程级系统托盘句柄：持有 `kong_desktop_platform::DesktopTray` 与缓存的两态 RGBA 图标。
pub struct DesktopTray {
    tray: RefCell<KongTray>,
    normal_rgba: Vec<u8>,
    controlled_rgba: Vec<u8>,
    state: RefCell<TrayAppliedState>,
}

impl DesktopTray {
    /// 创建带空闲菜单的托盘并缓存两态图标；无可用托盘宿主时优雅返回 `None`。
    pub fn try_create() -> Option<Self> {
        let normal_rgba = match decode_tray_icon_rgba(BRAND_TRAY_ICON_PNG, TRAY_ICON_SIZE) {
            Ok(rgba) => rgba,
            Err(err) => {
                warn!("解码品牌托盘图标失败，已降级为无托盘模式：{err}");
                return None;
            }
        };
        let controlled_rgba = match apply_controlled_badge_rgba(&normal_rgba, TRAY_ICON_SIZE) {
            Ok(rgba) => rgba,
            Err(err) => {
                warn!("合成被控状态托盘图标失败，复用普通图标：{err}");
                normal_rgba.clone()
            }
        };

        let initial_tooltip = t("desktop.tray.tooltip_idle");
        let initial_locale = current_locale();
        let builder =
            DesktopTrayConfig::builder(normal_rgba.clone(), TRAY_ICON_SIZE, TRAY_ICON_SIZE)
                .tooltip(initial_tooltip)
                .menu_entries(build_menu_entries(false))
                .menu_on_left_click(cfg!(target_os = "macos"));
        #[cfg(target_os = "linux")]
        let builder = builder.linux_sni_probe(Arc::new(
            nndesk_platform::linux_service::probe_status_notifier_watcher_available,
        ));
        #[cfg(not(target_os = "linux"))]
        {
            let _ = Arc::<()>::new;
        }
        let config = builder.build();

        match KongTray::try_create(&config) {
            Ok(Some(tray)) => Some(Self {
                tray: RefCell::new(tray),
                normal_rgba,
                controlled_rgba,
                state: RefCell::new(TrayAppliedState {
                    icon_active: Some(false),
                    menu_active: Some(false),
                    tooltip: Some(initial_tooltip.to_owned()),
                    last_locale: Some(initial_locale),
                }),
            }),
            Ok(None) => {
                warn!("当前会话未检测到可用系统托盘宿主，已降级为无托盘模式");
                None
            }
            Err(err) => {
                warn!("初始化系统托盘失败，已降级继续运行：{err}");
                None
            }
        }
    }

    /// 返回当前托盘后端是否支持无主窗口静默启动到托盘。
    pub fn supports_silent_startup(&self) -> bool {
        self.tray.borrow().supports_silent_startup()
    }

    /// 将入站控制器快照同步到图标、菜单和提示。
    pub fn sync_incoming_controllers(&self, controllers: &[IncomingControllerSession]) {
        let next_active = !controllers.is_empty();
        let next_tooltip = format_tray_tooltip(controllers);
        let locale = current_locale();
        let (icon_changed, menu_changed, tooltip_changed) = {
            let state = self.state.borrow();
            let locale_changed = state.last_locale != Some(locale);
            (
                state.icon_active != Some(next_active),
                state.menu_active != Some(next_active) || locale_changed,
                state.tooltip.as_deref() != Some(next_tooltip.as_str()) || locale_changed,
            )
        };
        self.apply_tray_updates(
            next_active,
            next_tooltip,
            locale,
            icon_changed,
            menu_changed,
            tooltip_changed,
        );
    }

    /// 界面语言切换后立即强制重建托盘菜单并刷新提示文本。
    pub fn refresh_locale(&self, controllers: &[IncomingControllerSession]) {
        let next_active = !controllers.is_empty();
        let next_tooltip = format_tray_tooltip(controllers);
        let locale = current_locale();
        let icon_changed = {
            let mut state = self.state.borrow_mut();
            state.menu_active = None;
            state.tooltip = None;
            state.last_locale = None;
            state.icon_active != Some(next_active)
        };
        self.apply_tray_updates(next_active, next_tooltip, locale, icon_changed, true, true);
    }

    fn apply_tray_updates(
        &self,
        next_active: bool,
        next_tooltip: String,
        locale: Locale,
        icon_changed: bool,
        menu_changed: bool,
        tooltip_changed: bool,
    ) {
        if icon_changed {
            let rgba = if next_active {
                self.controlled_rgba.clone()
            } else {
                self.normal_rgba.clone()
            };
            match self
                .tray
                .borrow()
                .set_icon_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
            {
                Ok(()) => self.state.borrow_mut().icon_active = Some(next_active),
                Err(err) => warn!("更新系统托盘图标失败：{err}"),
            }
        }
        let mut menu_ok = !menu_changed;
        if menu_changed {
            match self
                .tray
                .borrow_mut()
                .set_menu(&build_menu_entries(next_active))
            {
                Ok(()) => {
                    self.state.borrow_mut().menu_active = Some(next_active);
                    menu_ok = true;
                }
                Err(err) => warn!("重建系统托盘菜单失败：{err}"),
            }
        }
        let mut tooltip_ok = !tooltip_changed;
        if tooltip_changed {
            match self.tray.borrow().set_tooltip(&next_tooltip) {
                Ok(()) => {
                    self.state.borrow_mut().tooltip = Some(next_tooltip);
                    tooltip_ok = true;
                }
                Err(err) => warn!("更新系统托盘提示失败：{err}"),
            }
        }
        if (menu_changed || tooltip_changed) && menu_ok && tooltip_ok {
            self.state.borrow_mut().last_locale = Some(locale);
        }
    }

    /// 非阻塞轮询一次菜单或图标点击，并按固定菜单 ID 映射桌面动作。
    pub fn poll_action(&self) -> Option<TrayAction> {
        while let Some(event) = self.tray.borrow().poll_event() {
            match event {
                TrayEvent::MenuClicked(id) => {
                    if id == TRAY_MENU_BEING_CONTROLLED_ID {
                        return Some(TrayAction::OpenBeingControlled);
                    }
                    if id == TRAY_MENU_DISCONNECT_ALL_ID {
                        return Some(TrayAction::DisconnectAllControllers);
                    }
                    if id == TRAY_MENU_SHOW_ID {
                        return Some(TrayAction::ShowConsole);
                    }
                    if id == TRAY_MENU_QUIT_ID {
                        return Some(TrayAction::Quit);
                    }
                }
                #[cfg(not(target_os = "macos"))]
                TrayEvent::IconEvent(
                    TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                    | TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    },
                ) => return Some(TrayAction::ShowConsole),
                TrayEvent::IconEvent(_) => {}
            }
        }
        None
    }
}

/// 按唯一对端设备数生成人类可读提示，并委托 `kong_desktop_platform::truncate_utf16_with_ellipsis`。
pub fn format_tray_tooltip(controllers: &[IncomingControllerSession]) -> String {
    let Some(first) = controllers.first() else {
        return t("desktop.tray.tooltip_idle").to_owned();
    };
    let mut peers = HashSet::with_capacity(controllers.len());
    for item in controllers {
        peers.insert(&item.peer_endpoint);
    }
    let count_str = peers.len().to_string();
    let overhead = match peers.len() {
        1 => tf("desktop.tray.tooltip_controlled_one", &[("name", "")]),
        _ => tf(
            "desktop.tray.tooltip_controlled_many",
            &[("name", ""), ("count", &count_str)],
        ),
    }
    .encode_utf16()
    .count();
    let name_budget = MAX_TRAY_TOOLTIP_UTF16_UNITS.saturating_sub(overhead);
    let client_name = truncate_utf16_with_ellipsis(&first.client_name, name_budget);
    match peers.len() {
        1 => tf(
            "desktop.tray.tooltip_controlled_one",
            &[("name", &client_name)],
        ),
        _ => tf(
            "desktop.tray.tooltip_controlled_many",
            &[("name", &client_name), ("count", &count_str)],
        ),
    }
}

fn build_menu_entries(controlled: bool) -> Vec<TrayMenuEntry> {
    let show = TrayMenuEntry::item(TRAY_MENU_SHOW_ID, t("desktop.tray.menu_show"));
    let quit = TrayMenuEntry::item(TRAY_MENU_QUIT_ID, t("desktop.tray.menu_quit"));
    if controlled {
        vec![
            TrayMenuEntry::item(
                TRAY_MENU_BEING_CONTROLLED_ID,
                t("desktop.tray.menu_being_controlled"),
            ),
            TrayMenuEntry::item(
                TRAY_MENU_DISCONNECT_ALL_ID,
                t("desktop.tray.menu_disconnect_all"),
            ),
            TrayMenuEntry::Separator,
            show,
            quit,
        ]
    } else {
        vec![show, TrayMenuEntry::Separator, quit]
    }
}
