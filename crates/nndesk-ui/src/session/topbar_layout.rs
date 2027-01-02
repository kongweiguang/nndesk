//! 会话顶栏紧凑布局策略与拖拽关弹层辅助（自 `topbar.rs` 拆离）。
//!
//! @author kongweiguang

use gpui_kit::{
    Context, MouseDownEvent, Window,
};
use nndesk_domain::DeviceOs;

use crate::{
    session::RemoteSessionView,
    theme::ui_surface::session_topbar_budget,
};



/// 顶栏在不同窗口宽度与紧凑小窗模式（520×340）下的自适应布局决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TopbarLayoutPolicy {
    pub compact_bar: bool,
    pub show_mini_restore_button: bool,
    pub show_elapsed_timer: bool,
    pub show_device_name: bool,
    pub show_security_trigger: bool,
    pub show_control_center_label: bool,
    pub show_signal_indicator: bool,
}

/// 根据当前窗口逻辑像素宽度与 `mini_window_mode` 计算顶栏自适应可见性：
/// - 安全盾牌固定在右侧紧邻控制中心，即便在 `520×340` 小窗中也保持可见；
/// - `mini_window_mode` 下隐藏设备名、非关键计时文本与 `[控制中心]` 文字标签（保留图标 + Tooltip），
///   紧凑排列 `[还原]` `[🎙]` `[🔊]` `[🛡]` `[控制中心图标]`，保证左侧显示器页签与 `[+][▾]` 完整可见、零裁切。
pub fn compute_topbar_layout_policy(
    viewport_width_px: f32,
    mini_window_mode: bool,
) -> TopbarLayoutPolicy {
    let compact_bar = mini_window_mode || viewport_width_px < 760.0;
    TopbarLayoutPolicy {
        compact_bar,
        show_mini_restore_button: mini_window_mode,
        show_elapsed_timer: !compact_bar,
        show_device_name: !mini_window_mode && viewport_width_px >= 640.0,
        show_security_trigger: true,
        show_control_center_label: !mini_window_mode && viewport_width_px >= 680.0,
        show_signal_indicator: !mini_window_mode || viewport_width_px >= 500.0,
    }
}

/// 估算在给定窗口宽度、平台与系统控制键尺寸下，左侧显示器页签槽（页签 + `[+][▾]` + 拖动区）可获得的精确逻辑像素宽度，
/// 供外置回归测试校验 `520px` 宽 Windows 小窗下左侧页签与 `[+][▾]` 零裁切预算。
pub fn estimate_topbar_left_tabs_budget_px(
    viewport_width_px: f32,
    mini_window_mode: bool,
    os: DeviceOs,
    window_control_width_px: f32,
    control_button_count: usize,
) -> f32 {
    let policy = compute_topbar_layout_policy(viewport_width_px, mini_window_mode);
    let budget = session_topbar_budget(os, window_control_width_px, control_button_count);
    let left_gap = if mini_window_mode { 4.0 } else { 6.0 };
    let mut left_fixed = budget.left_inset_px + 20.0 + left_gap;
    if policy.show_device_name {
        left_fixed += if policy.compact_bar { 76.0 } else { 120.0 } + left_gap;
    }

    let right_gap = if mini_window_mode { 2.0 } else { 4.0 };
    let icon_btn_w = if policy.compact_bar { 26.0 } else { 28.0 };
    let mut right_items_w = 0.0_f32;
    let mut item_count = 0usize;

    let mut add_item = |w: f32| {
        if item_count > 0 {
            right_items_w += right_gap;
        }
        right_items_w += w;
        item_count += 1;
    };

    if policy.show_signal_indicator {
        add_item(if policy.show_elapsed_timer {
            88.0
        } else {
            24.0
        });
    }
    if policy.show_mini_restore_button {
        add_item(52.0);
    }
    // [🎙] + [🔊]
    add_item(icon_btn_w);
    add_item(icon_btn_w);
    if policy.show_security_trigger {
        add_item(icon_btn_w);
    }
    // [控制中心]
    add_item(if policy.show_control_center_label {
        84.0
    } else {
        icon_btn_w
    });

    let win_ctrl_total = if budget.show_right_window_controls {
        budget.right_controls_width_px + 9.0
    } else {
        budget.right_edge_padding_px
    };

    (viewport_width_px - left_fixed - right_items_w - win_ctrl_total).max(0.0)
}

/// 在顶栏拖动区按下时收起互斥弹层并归还画布捕获与焦点，保证品牌区、空白、边距与控件间隙均可优雅收起弹层。
pub(super) fn dismiss_topbar_popover_on_drag(
    view: &mut RemoteSessionView,
    _event: &MouseDownEvent,
    window: &mut Window,
    cx: &mut Context<RemoteSessionView>,
) {
    view.active_topbar_popover = None;
    view.restore_canvas_capture_state(window, cx);
}

