//! 共享窗口控制按钮与跨平台关闭拦截薄封装：
//! 全部状态表、平台判定、纯矢量三键与动作派发已下沉至 `kong_gpui_primitives`（Bug #14）。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Decorations, Pixels, Window, WindowControls, div, prelude::*};
pub use kong_gpui_primitives::{
    CaptionLabels, HostPlatform, WindowCaptionAction, WindowCaptionButtons, WindowCloseRegistry,
    caption_action_for_area, register_window_should_close, renders_window_caption_buttons,
    request_window_close, uses_explicit_caption_actions, visible_caption_button_count,
};
use nndesk_proto::DeviceOs;

use crate::theme::ThemeTokens;

/// 将 NNDesk 领域 `DeviceOs` 映射为平台无关 `kong_gpui_primitives::HostPlatform`。
pub const fn host_platform_from_device_os(platform: DeviceOs) -> HostPlatform {
    match platform {
        DeviceOs::Windows => HostPlatform::Windows,
        DeviceOs::MacOs => HostPlatform::MacOs,
        DeviceOs::Linux => HostPlatform::Linux,
        DeviceOs::Unknown => HostPlatform::Unknown,
    }
}

/// 判断指定平台与窗口装饰模式是否由应用侧自绘窗口控制按钮。
pub const fn renders_native_window_controls(platform: DeviceOs, decorations: Decorations) -> bool {
    renders_window_caption_buttons(host_platform_from_device_os(platform), decorations)
}

/// 判断窗口控制按钮是否需要客户端显式点击动作。
pub const fn uses_explicit_window_controls(platform: DeviceOs, is_fullscreen: bool) -> bool {
    uses_explicit_caption_actions(host_platform_from_device_os(platform), is_fullscreen)
}

/// 统计应用侧实际渲染的右侧系统窗口控制按钮数量。
pub const fn visible_window_control_count_for(
    platform: DeviceOs,
    decorations: Decorations,
    controls: WindowControls,
) -> usize {
    visible_caption_button_count(
        host_platform_from_device_os(platform),
        decorations,
        controls,
    )
}

/// 渲染原生无框窗口控制按钮组（委托 `kong_gpui_primitives::WindowCaptionButtons`）。
pub fn native_window_controls(
    id_prefix: &'static str,
    height: Pixels,
    window: &Window,
    theme: ThemeTokens,
) -> AnyElement {
    let _ = window;
    if cfg!(target_os = "macos") {
        return div().into_any_element();
    }
    let labels = CaptionLabels::builder()
        .minimize(crate::i18n::t("common.window.minimize"))
        .maximize(crate::i18n::t("common.window.maximize"))
        .restore(crate::i18n::t("common.window.restore"))
        .exit_fullscreen(crate::i18n::t("common.window.exit_fullscreen"))
        .close(crate::i18n::t("common.window.close"))
        .build();
    let platform = host_platform_from_device_os(crate::session::input_bridge::current_local_os());
    WindowCaptionButtons::new(id_prefix, height, theme.to_kong_tokens())
        .platform(platform)
        .labels(labels)
        .into_any_element()
}

#[cfg(test)]
#[path = "../../tests/suites/window_controls.rs"]
mod tests;
