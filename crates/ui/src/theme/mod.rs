//! NNDesk 语义主题令牌单一定义源：统一管理浅/深/跟随系统三态解析、圆角、字号与派生表面。
//!
//! @author kongweiguang

use std::borrow::BorrowMut;

use gpui_kit::{
    App, Context, FontFallbacks, FontWeight, Global, Hsla, Pixels, SharedString, Window,
    WindowAppearance,
    component::{Theme as KitTheme, ThemeMode as KitThemeMode},
    px,
};
use nndesk_core::ports::storage::ThemePreference;
use nndesk_proto::DeviceOs;

pub mod components;
pub mod kit;
pub mod metrics;
pub mod palette;
pub mod ui_popup;
pub mod ui_surface;
pub mod window_controls;

pub use components::{
    ActionButtonVariant, StatusTone, action_button, setting_row_shell, status_badge,
};

pub use kong_gpui_theme::{UI_TRANSITION_DURATION, motion_allowed};
pub use metrics::UiMetrics;
pub use palette::{
    ThemePalette, contrast_ratio, contrasting_foreground, resolve_palette,
    resolve_terminal_indexed_color, resolve_terminal_rgb,
};

/// 记录用户当前选择的主题偏好与减动效开关，作为窗口渲染时的只读全局投影源。
#[derive(Clone, Copy, Debug, Default)]
pub struct ActiveThemePreferences {
    pub preference: ThemePreference,
    pub reduce_motion: bool,
}

impl Global for ActiveThemePreferences {}

/// 缓存当前 `(dark, rem_size)` 对应的 `ThemeTokens` 与 `kong_gpui_theme::ThemeTokens`，
/// 避免每次 `render()` 与每个浮层行重复重建百余字段色板。
#[derive(Clone, Debug)]
struct CachedThemeBundle {
    dark: bool,
    rem_bits: u32,
    tokens: ThemeTokens,
    kong_tokens: kong_gpui_theme::ThemeTokens,
}

impl Global for CachedThemeBundle {}

impl CachedThemeBundle {
    fn from_dark(dark: bool, rem_size: Pixels) -> Self {
        let tokens = ThemeTokens::from_dark(dark, rem_size);
        let kong_tokens = tokens.build_kong_tokens();
        Self {
            dark,
            rem_bits: rem_size.as_f32().to_bits(),
            tokens,
            kong_tokens,
        }
    }

    fn matches(&self, dark: bool, rem_size: Pixels) -> bool {
        self.dark == dark && self.rem_bits == rem_size.as_f32().to_bits()
    }
}

/// 跨主控制台与远程桌面会话窗口共享的语义令牌集合。
#[derive(Clone, Copy, Debug)]
pub struct ThemeTokens {
    pub background: Hsla,
    pub sidebar: Hsla,
    pub surface: Hsla,
    pub surface_subtle: Hsla,
    pub hover: Hsla,
    pub selected: Hsla,
    pub foreground: Hsla,
    pub muted: Hsla,
    pub subtle: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_soft: Hsla,
    pub primary_foreground: Hsla,
    pub dark_foreground: Hsla,
    pub success: Hsla,
    pub success_text: Hsla,
    pub success_dot: Hsla,
    pub success_pill_bg: Hsla,
    pub success_pill_border: Hsla,
    pub warning: Hsla,
    pub warning_text: Hsla,
    pub danger: Hsla,
    pub danger_hover: Hsla,
    pub popup_surface: Hsla,
    pub popup_border: Hsla,
    pub scrim: Hsla,
    pub window_close_hover: Hsla,
    pub hero_canvas_bg: Hsla,
    pub hero_canvas_offline_bg: Hsla,
    pub stage_bg: Hsla,
    pub hero_cta_bg: Hsla,
    pub hero_cta_border: Hsla,
    pub hero_spec_bg: Hsla,
    pub hero_spec_border: Hsla,
    pub hud_surface: Hsla,
    pub hud_border: Hsla,
    pub hud_foreground: Hsla,
    pub hud_accent: Hsla,
    pub hud_warning: Hsla,
    pub hud_danger: Hsla,
    /// 与终端滚动胶囊分离，供遥测卡片独立控制透明度和文字层级。
    pub telemetry_hud_surface: Hsla,
    pub telemetry_hud_border: Hsla,
    pub telemetry_hud_divider: Hsla,
    pub telemetry_hud_foreground: Hsla,
    pub telemetry_hud_secondary: Hsla,
    pub telemetry_hud_accent: Hsla,
    pub telemetry_hud_warning: Hsla,
    pub telemetry_hud_danger: Hsla,
    pub os_windows: Hsla,
    pub os_macos: Hsla,
    pub os_linux: Hsla,
    pub os_offline: Hsla,
    pub term_bg: Hsla,
    pub term_fg: Hsla,
    pub term_cursor: Hsla,
    pub term_selection: Hsla,
    pub term_ansi: [Hsla; 16],
    pub radius_sm: Pixels,
    pub radius_ctrl: Pixels,
    pub radius_panel: Pixels,
    pub radius_window: Pixels,
    pub text_xs: Pixels,
    pub text_sm: Pixels,
    pub text_body: Pixels,
    pub text_heading: Pixels,
    pub text_title: Pixels,
    pub metrics: UiMetrics,
    dark: bool,
}

impl ThemeTokens {
    /// 依据系统窗口外观与三态主题偏好解析令牌，确保浅/深/跟随系统遵循同一真值路径。
    pub fn resolve(preference: ThemePreference, appearance: WindowAppearance) -> Self {
        let dark = resolve_is_dark(preference, appearance);
        Self::from_dark(dark, px(16.0))
    }

    /// 按明暗模式与基准 `rem` 构造共享语义令牌，供预览、渲染和对比度测试使用，并隔离两类 HUD 色值。
    pub fn from_dark(dark: bool, rem_size: Pixels) -> Self {
        let colors = resolve_palette(dark);
        let scale = (rem_size.as_f32() / 16.0).clamp(0.75, 2.0);
        Self {
            background: colors.background,
            sidebar: colors.sidebar,
            surface: colors.surface,
            surface_subtle: colors.surface_subtle,
            hover: colors.hover,
            selected: colors.selected,
            foreground: colors.foreground,
            muted: colors.muted,
            subtle: colors.subtle,
            border: colors.border,
            border_strong: colors.border_strong,
            accent: colors.accent,
            accent_hover: colors.accent_hover,
            accent_soft: colors.accent_soft,
            primary_foreground: colors.primary_foreground,
            dark_foreground: colors.dark_foreground,
            success: colors.success,
            success_text: colors.success_text,
            success_dot: colors.success_dot,
            success_pill_bg: colors.success_pill_bg,
            success_pill_border: colors.success_pill_border,
            warning: colors.warning,
            warning_text: colors.warning_text,
            danger: colors.danger,
            danger_hover: colors.danger_hover,
            popup_surface: colors.popup_surface,
            popup_border: colors.popup_border,
            scrim: colors.scrim,
            window_close_hover: colors.window_close_hover,
            hero_canvas_bg: colors.hero_canvas_bg,
            hero_canvas_offline_bg: colors.hero_canvas_offline_bg,
            stage_bg: colors.stage_bg,
            hero_cta_bg: colors.hero_cta_bg,
            hero_cta_border: colors.hero_cta_border,
            hero_spec_bg: colors.hero_spec_bg,
            hero_spec_border: colors.hero_spec_border,
            hud_surface: colors.hud_surface,
            hud_border: colors.hud_border,
            hud_foreground: colors.hud_foreground,
            hud_accent: colors.hud_accent,
            hud_warning: colors.hud_warning,
            hud_danger: colors.hud_danger,
            telemetry_hud_surface: colors.telemetry_hud_surface,
            telemetry_hud_border: colors.telemetry_hud_border,
            telemetry_hud_divider: colors.telemetry_hud_divider,
            telemetry_hud_foreground: colors.telemetry_hud_foreground,
            telemetry_hud_secondary: colors.telemetry_hud_secondary,
            telemetry_hud_accent: colors.telemetry_hud_accent,
            telemetry_hud_warning: colors.telemetry_hud_warning,
            telemetry_hud_danger: colors.telemetry_hud_danger,
            os_windows: colors.os_windows,
            os_macos: colors.os_macos,
            os_linux: colors.os_linux,
            os_offline: colors.os_offline,
            term_bg: colors.term_bg,
            term_fg: colors.term_fg,
            term_cursor: colors.term_cursor,
            term_selection: colors.term_selection,
            term_ansi: colors.term_ansi,
            radius_sm: px(4.0 * scale),
            radius_ctrl: px(6.0 * scale),
            radius_panel: px(10.0 * scale),
            radius_window: px(12.0 * scale),
            text_xs: px(12.0 * scale),
            text_sm: px(13.0 * scale),
            text_body: px(14.0 * scale),
            text_heading: px(16.0 * scale),
            text_title: px(20.0 * scale),
            metrics: UiMetrics::resolve(rem_size),
            dark,
        }
    }

    /// 从当前窗口 `rem` 与 `gpui-kit` 活跃主题读取缓存语义令牌（键不变时零色板重建）。
    pub fn current(window: &Window, cx: &App) -> Self {
        let dark = cx
            .try_global::<KitTheme>()
            .map(|theme| theme.mode == KitThemeMode::Dark)
            .unwrap_or_else(|| is_dark_appearance(window.appearance()));
        let rem_size = window.rem_size();
        if let Some(cached) = cx.try_global::<CachedThemeBundle>()
            && cached.matches(dark, rem_size)
        {
            return cached.tokens;
        }
        Self::from_dark(dark, rem_size)
    }

    /// 获取与当前 `ThemeTokens` 同源的共享 `kong_gpui_theme::ThemeTokens` 缓存副本。
    pub fn kong_tokens_cached(window: &Window, cx: &App) -> kong_gpui_theme::ThemeTokens {
        let dark = cx
            .try_global::<KitTheme>()
            .map(|theme| theme.mode == KitThemeMode::Dark)
            .unwrap_or_else(|| is_dark_appearance(window.appearance()));
        let rem_size = window.rem_size();
        if let Some(cached) = cx.try_global::<CachedThemeBundle>()
            && cached.matches(dark, rem_size)
        {
            return cached.kong_tokens;
        }
        Self::from_dark(dark, rem_size).build_kong_tokens()
    }

    /// 投影为共享 `kong_gpui_theme::ThemeTokens`，供 `kong-gpui-primitives` 通用浮层与窗控组件消费。
    pub fn to_kong_tokens(self) -> kong_gpui_theme::ThemeTokens {
        self.build_kong_tokens()
    }

    fn build_kong_tokens(self) -> kong_gpui_theme::ThemeTokens {
        let palette = kong_gpui_theme::SemanticPalette::builder(self.dark)
            .background(self.background)
            .surface(self.surface)
            .surface_subtle(self.surface_subtle)
            .hover(self.hover)
            .selected(self.selected)
            .foreground(self.foreground)
            .muted(self.muted)
            .subtle(self.subtle)
            .border(self.border)
            .border_strong(self.border_strong)
            .accent(self.accent)
            .accent_hover(self.accent_hover)
            .accent_soft(self.accent_soft)
            .primary_foreground(self.primary_foreground)
            .dark_foreground(self.dark_foreground)
            .success(self.success)
            .success_text(self.success_text)
            .warning(self.warning)
            .warning_text(self.warning_text)
            .danger(self.danger)
            .danger_hover(self.danger_hover)
            .popup_surface(self.popup_surface)
            .popup_border(self.popup_border)
            .scrim(self.scrim)
            .window_close_hover(self.window_close_hover)
            .build();
        let metrics = kong_gpui_theme::DensityMetrics::builder()
            .menu_item_height(self.metrics.cc_item_height)
            .submenu_item_height(self.metrics.cc_sub_item_height)
            .window_control_width(self.metrics.window_control_width)
            .build();
        kong_gpui_theme::ThemeTokens::builder(palette)
            .metrics(metrics)
            .radius_sm(self.radius_sm)
            .radius_ctrl(self.radius_ctrl)
            .radius_panel(self.radius_panel)
            .radius_window(self.radius_window)
            .build()
    }

    /// 返回当前是否为深色主题。
    pub const fn is_dark(self) -> bool {
        self.dark
    }

    /// 为任意背景色选择满足更高 WCAG 对比度的前景文字色。
    pub fn foreground_on(self, background: Hsla) -> Hsla {
        contrasting_foreground(
            self.surface,
            background,
            self.dark_foreground,
            self.primary_foreground,
        )
    }

    /// 返回适合指定操作系统的无衬线 UI 字体回退栈（Windows `Segoe UI`、macOS/Linux 系统无衬线 + 通用回退）。
    pub fn ui_font_fallbacks_for_os(os: DeviceOs) -> &'static [&'static str] {
        match os {
            DeviceOs::Windows => &["Segoe UI", "Microsoft YaHei UI", ".SystemUIFont"],
            DeviceOs::MacOs => &[".SystemUIFont", "PingFang SC", "Helvetica Neue"],
            DeviceOs::Linux | DeviceOs::Unknown => &[
                ".SystemUIFont",
                "Noto Sans CJK SC",
                "Noto Sans",
                "DejaVu Sans",
                "sans-serif",
            ],
        }
    }

    /// 返回适合指定操作系统的等宽字体回退栈（Linux 不再硬编码未预装的单一 `JetBrains Mono`，改用通用等宽回退）。
    pub fn mono_font_fallbacks_for_os(os: DeviceOs) -> &'static [&'static str] {
        match os {
            DeviceOs::Windows => &["Cascadia Code", "Consolas", "monospace"],
            DeviceOs::MacOs => &["Menlo", "SF Mono", "Monaco", "monospace"],
            DeviceOs::Linux | DeviceOs::Unknown => &[
                "monospace",
                "DejaVu Sans Mono",
                "Noto Sans Mono",
                "Liberation Mono",
            ],
        }
    }

    /// 返回适合指定操作系统的首选等宽字体家族名称，确保未装第三方开发字体时依然可靠渲染。
    pub fn mono_font_family_for_os(os: DeviceOs) -> SharedString {
        SharedString::from(Self::mono_font_fallbacks_for_os(os)[0])
    }

    /// 返回适合本机等宽数字、票据、快捷键与遥测 HUD 的字体家族名称。
    pub fn mono_font_family() -> SharedString {
        Self::mono_font_family_for_os(crate::session::input_bridge::current_local_os())
    }

    /// 构造当前平台的 GPUI `FontFallbacks` 等宽回退链，供需要显式挂载回退栈的等宽容器使用。
    pub fn mono_font_fallbacks() -> FontFallbacks {
        let fonts =
            Self::mono_font_fallbacks_for_os(crate::session::input_bridge::current_local_os())
                .iter()
                .skip(1)
                .map(|name| (*name).to_owned())
                .collect();
        FontFallbacks::from_fonts(fonts)
    }

    /// Windows 下 Segoe UI 在 500 字重上会被 DirectWrite 偏向粗体，适度映射为标准字重保持清爽。
    pub const fn medium_weight(self) -> FontWeight {
        if cfg!(target_os = "windows") {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        }
    }

    /// 返回在线或离线状态胶囊背景色与前景色，避免业务组件散落判断明暗逻辑。
    pub const fn status_pill_colors(self, online: bool) -> (Hsla, Hsla) {
        if online {
            (self.success_pill_bg, self.primary_foreground)
        } else {
            (self.hover, self.subtle)
        }
    }
}

/// 将三态外观偏好与窗口系统外观解析为最终明暗标志。
pub fn resolve_is_dark(preference: ThemePreference, appearance: WindowAppearance) -> bool {
    match preference {
        ThemePreference::Light => false,
        ThemePreference::Dark => true,
        ThemePreference::System => is_dark_appearance(appearance),
    }
}

/// 判断 GPUI `WindowAppearance`（含 macOS Vibrant 变体）是否属于深色外观（委托 `kong_gpui_theme`）。
pub use kong_gpui_theme::is_dark_appearance;

/// 应用用户主题偏好与减动效设置，同时更新 `gpui-kit` 全局主题并保留当前字号缩放。
pub fn apply_theme_preference<T: 'static>(
    preference: ThemePreference,
    reduce_motion: bool,
    appearance: WindowAppearance,
    cx: &mut Context<T>,
) {
    cx.set_global(ActiveThemePreferences {
        preference,
        reduce_motion,
    });
    let font_size = cx
        .try_global::<KitTheme>()
        .map(|theme| theme.font_size)
        .unwrap_or(px(16.0));
    let dark = resolve_is_dark(preference, appearance);
    let kit_mode = if dark {
        KitThemeMode::Dark
    } else {
        KitThemeMode::Light
    };
    KitTheme::change(kit_mode, None, cx.borrow_mut());
    let bundle = CachedThemeBundle::from_dark(dark, font_size);
    let tokens = bundle.tokens;
    cx.set_global(bundle);
    KitTheme::update(cx.borrow_mut(), |theme| {
        kit::apply_kit_palette(theme, tokens);
        theme.font_size = font_size;
    });
}

/// 读取当前全局配置的减动效标志，结合 GPUI 系统减动效判断最终是否允许过渡动效。
pub fn is_motion_allowed(cx: &App) -> bool {
    let user_reduce = cx
        .try_global::<ActiveThemePreferences>()
        .is_some_and(|prefs| prefs.reduce_motion);
    motion_allowed(cx.reduce_motion(), user_reduce)
}
