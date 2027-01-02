//! NNDesk 界面布局预算与密度度量单一定义源，随窗口 `rem` 缩放保持比例一致。
//!
//! 精确对齐 `design.md` 第 2 章与 HTML 交互原型的关键像素基线：
//! - 主控制台标题栏 `40px`、侧栏 `228px`、Hero 预览卡 `270px`、文件抽屉 `400px`；
//! - 远程会话超薄顶栏 `36px`、控制中心主菜单 `248px`、二级子菜单 `236px`、菜单行高 `34px`。
//!
//! @author kongweiguang

use gpui_kit::{Pixels, px};

/// 跨窗口与面板共享的尺寸度量集合，均按窗口 `rem` 比例计算，避免孤立像素散落。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiMetrics {
    pub titlebar_height: Pixels,
    pub session_topbar_height: Pixels,
    pub window_control_width: Pixels,
    pub sidebar_width: Pixels,
    pub main_padding_x: Pixels,
    pub main_padding_y: Pixels,
    pub panel_padding: Pixels,
    pub section_gap: Pixels,
    pub gap: Pixels,
    pub gap_sm: Pixels,
    pub nav_item_height: Pixels,
    pub control_height: Pixels,
    pub control_height_sm: Pixels,
    pub hero_preview_height: Pixels,
    pub hero_action_height: Pixels,
    pub file_drawer_width: Pixels,
    pub cc_menu_width: Pixels,
    pub cc_submenu_width: Pixels,
    pub cc_item_height: Pixels,
    pub cc_sub_item_height: Pixels,
    pub icon_size: Pixels,
    pub icon_size_sm: Pixels,
}

impl UiMetrics {
    /// 以 `1 rem = 16px` 为设计基准解析全部布局度量，并在字体缩放时等比扩大命中区。
    pub fn resolve(rem_size: Pixels) -> Self {
        let scale = (rem_size.as_f32() / 16.0).clamp(0.75, 2.0);
        Self {
            titlebar_height: px(40.0 * scale),
            session_topbar_height: px(36.0 * scale),
            window_control_width: px(42.0 * scale),
            sidebar_width: px(228.0 * scale),
            main_padding_x: px(32.0 * scale),
            main_padding_y: px(24.0 * scale),
            panel_padding: px(18.0 * scale),
            section_gap: px(20.0 * scale),
            gap: px(10.0 * scale),
            gap_sm: px(6.0 * scale),
            nav_item_height: px(36.0 * scale),
            control_height: px(36.0 * scale),
            control_height_sm: px(28.0 * scale),
            hero_preview_height: px(270.0 * scale),
            hero_action_height: px(46.0 * scale),
            file_drawer_width: px(400.0 * scale),
            cc_menu_width: px(248.0 * scale),
            cc_submenu_width: px(236.0 * scale),
            cc_item_height: px(34.0 * scale),
            cc_sub_item_height: px(30.0 * scale),
            icon_size: px(16.0 * scale),
            icon_size_sm: px(14.0 * scale),
        }
    }
}

impl Default for UiMetrics {
    /// 返回默认 `16px` 基准下的标准界面度量。
    fn default() -> Self {
        Self::resolve(px(16.0))
    }
}
