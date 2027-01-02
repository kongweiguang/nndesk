//! 跨平台轻量系统托盘模块（基于 `tray-icon 0.27`：Windows Shell / macOS NSStatusItem / Linux KSNI）：
//! 提供主控制台入口、被控状态提示及一键断开，并在无桌面或无托盘服务环境下优雅降级。
//!
//! @author kongweiguang

use std::{cell::RefCell, collections::HashSet};

use image::{ImageFormat, imageops::FilterType};
use nndesk_ui::{
    IncomingControllerSession,
    i18n::{Locale, current_locale, t, tf},
};
use tracing::warn;
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem},
};
#[cfg(not(target_os = "macos"))]
use tray_icon::{MouseButton, MouseButtonState};

const TRAY_MENU_SHOW_ID: &str = "nndesk.tray.show";
const TRAY_MENU_BEING_CONTROLLED_ID: &str = "nndesk.tray.being-controlled";
const TRAY_MENU_DISCONNECT_ALL_ID: &str = "nndesk.tray.disconnect-all";
const TRAY_MENU_QUIT_ID: &str = "nndesk.tray.quit";
const MAX_TRAY_TOOLTIP_UTF16_UNITS: usize = 127;

/// 品牌 2B 陶瓷白·苹果蓝 256×256 高清图标编译期内嵌字节（与标题栏、任务栏图标 100% 统一）。
pub const BRAND_TRAY_ICON_PNG: &[u8] = include_bytes!("../../../resources/icons/nndesk-256.png");

/// 系统托盘标准 RGBA 图标尺寸（32×32，兼顾高 DPI 托盘清晰度与各平台内存开销）。
pub const TRAY_ICON_SIZE: u32 = 32;

/// 系统托盘投递给 GPUI 窗口编排层的用户意图动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayAction {
    ShowConsole,
    OpenBeingControlled,
    DisconnectAllControllers,
    Quit,
}

/// 菜单重建时保持稳定的原生菜单项 ID，避免轮询端依赖平台菜单对象地址。
struct TrayMenuIds {
    show_id: MenuId,
    being_controlled_id: MenuId,
    disconnect_all_id: MenuId,
    quit_id: MenuId,
}

/// 托盘各显示元素最近一次成功应用的值；失败项保留旧值，供后续同步重试。
/// `last_locale` 记录菜单与提示最近一次同步时的界面语言，语言切换后即使受控状态未变也会强制重建。
struct TrayAppliedState {
    icon_active: Option<bool>,
    menu_active: Option<bool>,
    tooltip: Option<String>,
    last_locale: Option<Locale>,
}

/// 进程级系统托盘句柄：持有两态图标、稳定菜单 ID 与最近同步状态，随主事件循环退出自动释放。
pub struct DesktopTray {
    tray: TrayIcon,
    normal_icon: Icon,
    controlled_icon: Icon,
    menu_ids: TrayMenuIds,
    sni_available: bool,
    state: RefCell<TrayAppliedState>,
}

/// 探测 Linux 当前会话 D-Bus 上是否真实存在 `org.kde.StatusNotifierWatcher` 宿主。
///
/// 设计原因：`tray-icon 0.27` 的 `ksni` 后端硬编码了 `assume_sni_available(true)`，
/// 必须由外层显式核验宿主在线，复用 `nndesk-platform` 内已有的 `zbus` 探针并在异常时 fail-closed。
#[cfg(target_os = "linux")]
fn is_sni_watcher_available() -> bool {
    nndesk_platform::platform::linux_service::probe_status_notifier_watcher_available()
}

impl DesktopTray {
    /// 创建带空闲菜单的托盘并缓存两态图标；被控图标失败时复用正常图标，托盘仍可用。
    ///
    /// Linux 上若会话总线未检测到 `org.kde.StatusNotifierWatcher`，直接返回 `None`，
    /// 避免 `tray_active` 误判为 `true` 导致既无托盘也无主窗口且无法常规退出。
    pub fn try_create() -> Option<Self> {
        #[cfg(target_os = "linux")]
        let sni_available = is_sni_watcher_available();
        #[cfg(not(target_os = "linux"))]
        let sni_available = true;
        #[cfg(target_os = "linux")]
        if !sni_available {
            warn!(
                "当前 Linux 会话未检测到 org.kde.StatusNotifierWatcher，已降级为无托盘模式并禁用静默启动"
            );
            return None;
        }

        let normal_icon = match build_brand_tray_icon() {
            Ok(icon) => icon,
            Err(err) => {
                warn!("构造系统托盘图标失败，已降级为无托盘模式：{err}");
                return None;
            }
        };
        let controlled_icon = match build_controlled_tray_icon() {
            Ok(icon) => icon,
            Err(err) => {
                warn!("构造被控状态托盘图标失败，继续使用普通图标：{err}");
                normal_icon.clone()
            }
        };
        let (menu, menu_ids) = match build_tray_menu(false) {
            Ok(result) => result,
            Err(err) => {
                warn!("装配系统托盘菜单失败，已降级为无托盘模式：{err}");
                return None;
            }
        };

        let initial_tooltip = t("desktop.tray.tooltip_idle");
        let initial_locale = current_locale();
        match TrayIconBuilder::new()
            .with_tooltip(initial_tooltip)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(cfg!(target_os = "macos"))
            .with_icon(normal_icon.clone())
            .build()
        {
            Ok(tray) => Some(Self {
                tray,
                normal_icon,
                controlled_icon,
                menu_ids,
                sni_available,
                state: RefCell::new(TrayAppliedState {
                    icon_active: Some(false),
                    menu_active: Some(false),
                    tooltip: Some(initial_tooltip.to_owned()),
                    last_locale: Some(initial_locale),
                }),
            }),
            Err(err) => {
                warn!(
                    "初始化系统托盘失败（可能处于无桌面或无 StatusNotifier 环境），已降级继续运行：{err}"
                );
                None
            }
        }
    }

    /// 返回当前托盘后端是否支持无主窗口静默启动到托盘。
    ///
    /// Windows/macOS 原生托盘恒为 `true`；Linux 仅在 `StatusNotifierWatcher` 真实在线时返回 `true`。
    pub fn supports_silent_startup(&self) -> bool {
        self.sni_available
    }

    /// 将入站控制器快照同步到图标、菜单和提示；状态与界面语言均未变时不触发系统托盘更新。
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

    /// 界面语言切换后立即强制重建托盘菜单并刷新提示文本，不依赖受控状态缓存变化。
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

    /// 应用变更的图标、菜单与提示；仅当菜单与提示均成功更新后才记录当前 `last_locale`，保证失败项下轮重试。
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
            let icon = if next_active {
                self.controlled_icon.clone()
            } else {
                self.normal_icon.clone()
            };
            match self.tray.set_icon(Some(icon)) {
                Ok(()) => self.state.borrow_mut().icon_active = Some(next_active),
                Err(err) => warn!("更新系统托盘被控状态图标失败：{err}"),
            }
        }
        let mut menu_ok = !menu_changed;
        if menu_changed {
            match build_tray_menu(next_active) {
                Ok((menu, _)) => {
                    self.tray.set_menu(Some(Box::new(menu)));
                    self.state.borrow_mut().menu_active = Some(next_active);
                    menu_ok = true;
                }
                Err(err) => warn!("重建系统托盘被控状态菜单失败：{err}"),
            }
        }
        let mut tooltip_ok = !tooltip_changed;
        if tooltip_changed {
            match self.tray.set_tooltip(Some(&next_tooltip)) {
                Ok(()) => {
                    self.state.borrow_mut().tooltip = Some(next_tooltip);
                    tooltip_ok = true;
                }
                Err(err) => warn!("更新系统托盘被控状态提示失败：{err}"),
            }
        }
        if (menu_changed || tooltip_changed) && menu_ok && tooltip_ok {
            self.state.borrow_mut().last_locale = Some(locale);
        }
    }

    /// 非阻塞轮询一次菜单或图标点击，并按固定菜单 ID 映射桌面动作。
    pub fn poll_action(&self) -> Option<TrayAction> {
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.menu_ids.being_controlled_id {
                return Some(TrayAction::OpenBeingControlled);
            }
            if event.id == self.menu_ids.disconnect_all_id {
                return Some(TrayAction::DisconnectAllControllers);
            }
            if event.id == self.menu_ids.show_id {
                return Some(TrayAction::ShowConsole);
            }
            if event.id == self.menu_ids.quit_id {
                return Some(TrayAction::Quit);
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            match event {
                #[cfg(not(target_os = "macos"))]
                TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => return Some(TrayAction::ShowConsole),
                // macOS 状态栏图标左键由系统原生弹出下拉菜单，避免同时抢焦点与弹菜单冲突；Windows/Linux 保留单击直达主控台。
                #[cfg(not(target_os = "macos"))]
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } => return Some(TrayAction::ShowConsole),
                _ => {}
            }
        }
        None
    }
}

/// 按唯一对端设备数生成人类可读提示，重复会话不会把一台设备显示成多台。
///
/// 通过空 `{name}` 渲染模板先测得当前语言固定文案的 UTF-16 开销，再精准截断设备名，
/// 避免拼接翻译片段同时确保任意语言均不超出系统托盘 127 UTF-16 单元限制。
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

/// 在字符边界截断 UTF-16 文本并按预算追加省略号，避免拆分代理项或超出系统提示长度。
fn truncate_utf16_with_ellipsis(text: &str, max_utf16_units: usize) -> String {
    if text.encode_utf16().count() <= max_utf16_units {
        return text.to_owned();
    }
    if max_utf16_units == 0 {
        return String::new();
    }

    let content_budget = max_utf16_units - 1;
    let mut output = String::new();
    let mut used_units = 0;
    for character in text.chars() {
        let character_units = character.len_utf16();
        if character_units > content_budget - used_units {
            break;
        }
        output.push(character);
        used_units += character_units;
    }
    output.push('…');
    output
}

/// 在品牌 RGBA 图标右下角叠加白色描边、深色轮廓和琥珀色状态核心，保留透明边缘的标准源覆盖结果。
pub fn apply_controlled_badge_rgba(base_rgba: &[u8], size: u32) -> Result<Vec<u8>, String> {
    if size < 16 {
        return Err("托盘图标尺寸必须至少为 16 像素，才能容纳被控状态标记".to_owned());
    }
    let expected_len = (size as usize)
        .checked_mul(size as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "托盘图标 RGBA 缓冲区尺寸超出可处理范围".to_owned())?;
    if base_rgba.len() != expected_len {
        return Err(format!(
            "托盘图标 RGBA 缓冲区长度无效：尺寸 {size}×{size} 需要 {expected_len} 字节，实际 {} 字节",
            base_rgba.len()
        ));
    }

    let mut rgba = base_rgba.to_vec();
    let center = (size - 7) as f32;
    for (color, radius) in [
        ([255, 255, 255], 6.0),
        ([15, 23, 42], 5.0),
        ([245, 158, 11], 3.8),
    ] {
        for y in 0..size {
            for x in 0..size {
                let dx = x as f32 - center;
                let dy = y as f32 - center;
                let distance = (dx * dx + dy * dy).sqrt();
                let coverage = (radius + 0.5 - distance).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    composite_rgba8(
                        &mut rgba,
                        (y as usize * size as usize + x as usize) * 4,
                        color,
                        coverage,
                    );
                }
            }
        }
    }
    Ok(rgba)
}

/// 以直通道 RGBA8 表示执行 Porter-Duff source-over，避免透明像素边缘出现黑色晕圈。
fn composite_rgba8(rgba: &mut [u8], offset: usize, source_rgb: [u8; 3], source_alpha: f32) {
    let source_alpha = source_alpha.clamp(0.0, 1.0);
    let destination_alpha = f32::from(rgba[offset + 3]) / 255.0;
    let output_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    if output_alpha <= 0.0 {
        return;
    }
    for (channel, source) in source_rgb.into_iter().enumerate() {
        let destination = f32::from(rgba[offset + channel]);
        let output = (f32::from(source) * source_alpha
            + destination * destination_alpha * (1.0 - source_alpha))
            / output_alpha;
        rgba[offset + channel] = output.round().clamp(0.0, 255.0) as u8;
    }
    rgba[offset + 3] = (output_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// 按当前受控状态创建系统菜单，同时为后续菜单重建保留完全相同的标识。
fn build_tray_menu(controlled: bool) -> Result<(Menu, TrayMenuIds), String> {
    let menu = Menu::new();
    let show_item = MenuItem::with_id(TRAY_MENU_SHOW_ID, t("desktop.tray.menu_show"), true, None);
    let being_controlled_item = MenuItem::with_id(
        TRAY_MENU_BEING_CONTROLLED_ID,
        t("desktop.tray.menu_being_controlled"),
        true,
        None,
    );
    let disconnect_all_item = MenuItem::with_id(
        TRAY_MENU_DISCONNECT_ALL_ID,
        t("desktop.tray.menu_disconnect_all"),
        true,
        None,
    );
    let separator = PredefinedMenuItem::separator();
    let quit_item = MenuItem::with_id(TRAY_MENU_QUIT_ID, t("desktop.tray.menu_quit"), true, None);
    let menu_ids = TrayMenuIds {
        show_id: show_item.id().clone(),
        being_controlled_id: being_controlled_item.id().clone(),
        disconnect_all_id: disconnect_all_item.id().clone(),
        quit_id: quit_item.id().clone(),
    };
    let items: Vec<&dyn tray_icon::menu::IsMenuItem> = if controlled {
        vec![
            &being_controlled_item,
            &disconnect_all_item,
            &separator,
            &show_item,
            &quit_item,
        ]
    } else {
        vec![&show_item, &separator, &quit_item]
    };
    menu.append_items(&items)
        .map_err(|err| format!("追加托盘菜单项失败：{err}"))?;
    Ok((menu, menu_ids))
}

/// 解码品牌 PNG 图标并以 `Lanczos3` 高质量滤波缩放到目标边长 RGBA8 字节缓冲。
pub fn decode_tray_icon_rgba(png_bytes: &[u8], target_size: u32) -> Result<Vec<u8>, String> {
    if target_size == 0 {
        return Err("托盘图标目标尺寸必须大于 0".to_owned());
    }
    let decoded = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)
        .map_err(|err| format!("解码品牌 PNG 托盘图标失败：{err}"))?;
    let resized = decoded.resize_exact(target_size, target_size, FilterType::Lanczos3);
    Ok(resized.into_rgba8().into_raw())
}

/// 从共享品牌像素缓冲构造普通托盘图标，PNG 异常时由共享 RGBA 回退图保证仍有可用图标。
pub fn build_brand_tray_icon() -> Result<Icon, String> {
    Icon::from_rgba(build_base_tray_icon_rgba(), TRAY_ICON_SIZE, TRAY_ICON_SIZE)
        .map_err(|err| err.to_string())
}

/// 从同一品牌像素缓冲构造叠加被控徽标的托盘图标，保证两态图标尺寸与底图一致。
pub fn build_controlled_tray_icon() -> Result<Icon, String> {
    let rgba = apply_controlled_badge_rgba(&build_base_tray_icon_rgba(), TRAY_ICON_SIZE)?;
    Icon::from_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE).map_err(|err| err.to_string())
}

/// 解码内嵌品牌 PNG；解码异常时回退到无外部资源的程序化 32×32 RGBA 图。
fn build_base_tray_icon_rgba() -> Vec<u8> {
    match decode_tray_icon_rgba(BRAND_TRAY_ICON_PNG, TRAY_ICON_SIZE) {
        Ok(rgba) => rgba,
        Err(err) => {
            warn!("加载品牌 2B 高清 PNG 托盘图标失败，已回退程序化图标：{err}");
            build_procedural_tray_icon()
        }
    }
}

/// 程序化生成 32×32 RGBA 品牌图标（深靛蓝圆角底与白色几何 N 字形），供两态图标共享异常回退。
fn build_procedural_tray_icon() -> Vec<u8> {
    const SIZE: u32 = TRAY_ICON_SIZE;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = ((y * SIZE + x) * 4) as usize;
            let in_corner_cut = !(4..SIZE - 4).contains(&x) && !(4..SIZE - 4).contains(&y) && {
                let cx = if x < 4 {
                    4.0 - x as f32
                } else {
                    (x - (SIZE - 5)) as f32
                };
                let cy = if y < 4 {
                    4.0 - y as f32
                } else {
                    (y - (SIZE - 5)) as f32
                };
                cx * cx + cy * cy > 18.0
            };
            if in_corner_cut {
                continue;
            }

            // 靛蓝渐变背景（#3B5BDB -> #4C6EF5）
            let bg_r = 59u8.saturating_add(((y * 17) / SIZE) as u8);
            let bg_g = 91u8.saturating_add(((y * 19) / SIZE) as u8);
            let bg_b = 219u8.saturating_add(((y * 26) / SIZE) as u8);

            // 居中绘制清晰白色 "N" 笔画（x ∈ [8..23], y ∈ [8..23]）
            let in_n_box = (8..=23).contains(&x) && (8..=23).contains(&y);
            let on_left_bar = in_n_box && (8..=11).contains(&x);
            let on_right_bar = in_n_box && (20..=23).contains(&x);
            let on_diag = in_n_box && {
                let expected_x = 10 + ((y - 8) * 11) / 15;
                x.abs_diff(expected_x) <= 1
            };

            if on_left_bar || on_right_bar || on_diag {
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 255;
            } else {
                rgba[idx] = bg_r;
                rgba[idx + 1] = bg_g;
                rgba[idx + 2] = bg_b;
                rgba[idx + 3] = 255;
            }
        }
    }
    rgba
}
