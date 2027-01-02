//! 右下角鼠标穿透四行紧凑性能遥测浮窗（HUD）：nnDesk 原创磨砂卡片设计。
//!
//! 视觉与交互契约：
//! - 顶部状态条：链路状态色点 + `P2P 直连` / `P2P 局域网` / `加密中转` + 右对齐等宽计时 `HH:MM:SS`；
//! - 指标行：`帧率` / `码率`、`延迟` / `帧耗时` / `丢包`，以及完整分辨率与编解码摘要；
//! - 严禁附加任何鼠标事件监听，保证指针点击与滚轮完全穿透到底层远程桌面画布，零硬编码色值。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, FontWeight, Hsla, div, prelude::*, px};
use nndesk_proto::{
    ChromaSubsampling, ColorDepth, P2pUpgradePhase, TelemetrySnapshot, TransportPathKind,
    VideoCodecKind,
};

use crate::{
    session::{
        control_center::{CONTROL_CENTER_PANEL_MIN_WIDTH_PX, CONTROL_CENTER_PANEL_WIDTH_PX},
        network_popover::{format_bandwidth_label, format_resolution_label},
    },
    theme::ThemeTokens,
};

/// 单帧编码+解码处理总耗时告警等级，用于驱动 HUD 文字语义色。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameDelaySeverity {
    /// `<= 25.0 ms`（正常流畅区间）：高对比前景字。
    Normal,
    /// `> 25.0 ms && <= 50.0 ms`（编解码耗时偏高预警）：明亮琥珀黄。
    Warning,
    /// `> 50.0 ms`（明显编解码瓶颈或积压）：清晰亮红告警。
    Critical,
}

/// 根据端到端单帧编解码总耗时（毫秒）判定 HUD 告警等级。
pub fn classify_frame_delay_severity(frame_ms: f32) -> FrameDelaySeverity {
    if !frame_ms.is_finite() || frame_ms <= 25.0 {
        FrameDelaySeverity::Normal
    } else if frame_ms <= 50.0 {
        FrameDelaySeverity::Warning
    } else {
        FrameDelaySeverity::Critical
    }
}

/// 从 `TelemetrySnapshot` 提取真实单帧处理总耗时（毫秒）：
/// 优先汇总 `encode_ms + decode_ms`，若尚未上报细分项但存在 `e2e_est_ms > rtt_ms` 则采用差值兜底。
pub fn compute_frame_delay_ms(telemetry: &TelemetrySnapshot) -> f32 {
    let sum = telemetry.encode_ms.max(0.0) + telemetry.decode_ms.max(0.0);
    if sum > 0.0 {
        return sum;
    }
    if telemetry.e2e_est_ms > telemetry.rtt_ms {
        return (telemetry.e2e_est_ms - telemetry.rtt_ms) as f32;
    }
    0.0
}

/// 格式化 HUD 分辨率与编解码摘要（如 `3840×2160 (4K) · HEVC HW`、`2560×1440 (2K) · HEVC HW 4:4:4`）。
///
/// 设计原因：当被控端 `PeerCapabilitiesExt` 权威上报 `host_hw_encode` 与本地解码加速态不一致时，
/// 诚实标注 `SW/HW`（软编/硬解）或 `HW/SW`（硬编/软解），杜绝单侧降级却笼统显示 `HW` 隐藏降级态。
pub fn format_hud_resolution_summary(
    effective_res: (u32, u32),
    telemetry: &TelemetrySnapshot,
) -> String {
    let res_label = format_resolution_label(effective_res, telemetry);

    let codec = match telemetry.codec {
        Some(VideoCodecKind::Hevc) => "HEVC",
        Some(VideoCodecKind::Av1) => "AV1",
        Some(VideoCodecKind::H264) => "H.264",
        None => "AUTO",
    };
    let accel = match (telemetry.host_hw_encode, telemetry.hw_accelerated) {
        (Some(true) | None, true) => "HW",
        (Some(false) | None, false) => "SW",
        (Some(false), true) => "SW/HW",
        (Some(true), false) => "HW/SW",
    };
    if telemetry.chroma == Some(ChromaSubsampling::Yuv444)
        && telemetry.color_depth == Some(ColorDepth::Bit10)
    {
        format!("{res_label} · {codec} {accel} 4:4:4 HDR10")
    } else if telemetry.chroma == Some(ChromaSubsampling::Yuv444) {
        format!("{res_label} · {codec} {accel} 4:4:4")
    } else if telemetry.color_depth == Some(ColorDepth::Bit10) {
        format!("{res_label} · {codec} {accel} HDR10")
    } else {
        format!("{res_label} · {codec} {accel}")
    }
}

/// 遥测 HUD 固定宽度，保障分辨率与编码摘要完整展示。
pub const TELEMETRY_HUD_WIDTH_PX: f32 = 276.0;
/// 遥测 HUD 与画布右边缘之间的固定间距。
pub const TELEMETRY_HUD_RIGHT_MARGIN_PX: f32 = 12.0;
/// 菜单打开时，窄于此宽度的视口隐藏右下角 HUD。
pub const TELEMETRY_HUD_OVERLAY_MIN_WIDTH_PX: f32 = 680.0;
/// 菜单打开时，低于此高度的视口隐藏右下角 HUD，并与控制中心净空阈值共用。
pub const TELEMETRY_HUD_OVERLAY_MIN_HEIGHT_PX: f32 = 520.0;
/// 性能遥测浮窗（HUD）在标准高度视口中预留给右下角卡片的垂直净空（卡片高度、边距与呼吸间距）。
pub const TELEMETRY_HUD_BOTTOM_RESERVE_PX: f32 = 144.0;

/// 判定当前非全屏布局下是否应渲染右下角性能遥测浮窗（HUD）。
pub fn should_render_telemetry_hud(
    hud_visible: bool,
    has_open_overlay: bool,
    viewport_width: f32,
    viewport_height: f32,
) -> bool {
    should_render_telemetry_hud_for_layout(
        hud_visible,
        has_open_overlay,
        false,
        viewport_width,
        viewport_height,
    )
}

/// 判定在当前窗口/全屏布局下是否渲染右下角性能遥测浮窗（HUD）。
///
/// 设计原因：全屏时控制中心居中展开，低于约 940px 宽时会在水平方向与右下角 HUD 相交，
/// 因此需同时检查最小宽高阈值与全屏居中面板的水平碰撞。
pub fn should_render_telemetry_hud_for_layout(
    hud_visible: bool,
    has_open_overlay: bool,
    fullscreen: bool,
    viewport_width: f32,
    viewport_height: f32,
) -> bool {
    if !hud_visible {
        return false;
    }
    if !has_open_overlay {
        return true;
    }
    if viewport_width < TELEMETRY_HUD_OVERLAY_MIN_WIDTH_PX
        || viewport_height < TELEMETRY_HUD_OVERLAY_MIN_HEIGHT_PX
    {
        return false;
    }
    if fullscreen {
        let panel_width = CONTROL_CENTER_PANEL_WIDTH_PX
            .min((viewport_width - 16.0).max(CONTROL_CENTER_PANEL_MIN_WIDTH_PX));
        let panel_right = (viewport_width + panel_width) * 0.5;
        let hud_left = viewport_width - TELEMETRY_HUD_RIGHT_MARGIN_PX - TELEMETRY_HUD_WIDTH_PX;
        if panel_right + 12.0 > hud_left {
            return false;
        }
    }
    true
}

/// 主标签始终表示实际承载画面的路径，只有中继探测需要同行补充进度。
pub fn format_hud_path_badge(
    path_kind: TransportPathKind,
    phase: P2pUpgradePhase,
) -> (&'static str, Option<&'static str>) {
    match (path_kind, phase) {
        (TransportPathKind::Relay, P2pUpgradePhase::Probing) => (
            crate::i18n::t("session.telemetry.path_relay"),
            Some(crate::i18n::t("session.telemetry.path_probing_suffix")),
        ),
        (TransportPathKind::Relay, _) => (crate::i18n::t("session.telemetry.path_relay"), None),
        (TransportPathKind::DirectLan, _) => {
            (crate::i18n::t("session.telemetry.path_direct_lan"), None)
        }
        (TransportPathKind::DirectWan, _) => {
            (crate::i18n::t("session.telemetry.path_direct_wan"), None)
        }
        (TransportPathKind::Connecting, _) => {
            (crate::i18n::t("session.telemetry.path_connecting"), None)
        }
    }
}

/// 渲染右下角 click-through 遥测卡片，以四行紧凑布局完整展示常用指标与分辨率/编码摘要。
///
/// 始终锚定在画布右下角，绝不因控制中心展开而漂移至屏幕中央。
pub fn render(
    elapsed_text: String,
    effective_res: (u32, u32),
    telemetry: &TelemetrySnapshot,
    theme: ThemeTokens,
) -> AnyElement {
    let (path_text, suffix) =
        format_hud_path_badge(telemetry.path_kind, telemetry.p2p_upgrade_phase);
    let is_connecting = telemetry.path_kind == TransportPathKind::Connecting;
    let path_dot_color = match telemetry.path_kind {
        TransportPathKind::DirectLan | TransportPathKind::DirectWan => theme.telemetry_hud_accent,
        TransportPathKind::Relay => theme.telemetry_hud_warning,
        TransportPathKind::Connecting => theme.telemetry_hud_secondary,
    };
    let path_text_color = if is_connecting {
        theme.telemetry_hud_secondary
    } else {
        theme.telemetry_hud_foreground.opacity(0.92)
    };

    let fps_text = if is_connecting {
        "--".to_owned()
    } else {
        format!("{:.0} fps", telemetry.fps.max(0.0))
    };
    let bitrate_text = if is_connecting {
        "--".to_owned()
    } else {
        format_bandwidth_label(telemetry.bitrate_kbps)
    };
    let rtt_text = if is_connecting {
        "--".to_owned()
    } else {
        format!("{} ms", telemetry.rtt_ms)
    };

    let frame_ms = compute_frame_delay_ms(telemetry);
    let frm_text = if is_connecting {
        "--".to_owned()
    } else {
        format!("{frame_ms:.1} ms")
    };
    let frm_color = if is_connecting {
        theme.telemetry_hud_foreground
    } else {
        match classify_frame_delay_severity(frame_ms) {
            FrameDelaySeverity::Normal => theme.telemetry_hud_foreground,
            FrameDelaySeverity::Warning => theme.telemetry_hud_warning,
            FrameDelaySeverity::Critical => theme.telemetry_hud_danger,
        }
    };

    let loss_pct = telemetry.packet_loss_pct.max(0.0);
    let loss_text = if is_connecting {
        "--".to_owned()
    } else {
        format!("{loss_pct:.1}%")
    };
    let loss_color = if is_connecting {
        theme.telemetry_hud_foreground
    } else if loss_pct >= 5.0 {
        theme.telemetry_hud_danger
    } else if loss_pct >= 2.0 {
        theme.telemetry_hud_warning
    } else {
        theme.telemetry_hud_foreground
    };

    let mode_text = if is_connecting {
        "--".to_owned()
    } else {
        format_hud_resolution_summary(effective_res, telemetry)
    };
    let label_color = theme.telemetry_hud_secondary;

    div()
        .id("session-telemetry-hud")
        .absolute()
        .right(px(TELEMETRY_HUD_RIGHT_MARGIN_PX))
        .bottom(px(18.0))
        .w(px(TELEMETRY_HUD_WIDTH_PX))
        .px(px(9.5))
        .py(px(6.5))
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.telemetry_hud_border)
        .bg(theme.telemetry_hud_surface)
        .text_color(theme.telemetry_hud_foreground)
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .w_full()
                .pb(px(4.0))
                .border_b_1()
                .border_color(theme.telemetry_hud_divider)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .w(px(5.5))
                                .h(px(5.5))
                                .rounded_full()
                                .bg(path_dot_color)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(path_text_color)
                                .child(path_text),
                        )
                        .when_some(suffix, |row, suffix| {
                            row.child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(label_color)
                                    .child(suffix),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(11.0))
                        .text_color(theme.telemetry_hud_foreground.opacity(0.92))
                        .child(elapsed_text),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(hud_metric_cell(
                    crate::i18n::t("session.telemetry.metric_fps"),
                    fps_text,
                    label_color,
                    theme.telemetry_hud_foreground,
                ))
                .child(hud_metric_cell(
                    crate::i18n::t("session.telemetry.metric_bitrate"),
                    bitrate_text,
                    label_color,
                    theme.telemetry_hud_foreground,
                )),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(hud_inline_metric(
                    crate::i18n::t("session.telemetry.metric_rtt"),
                    rtt_text,
                    label_color,
                    theme.telemetry_hud_foreground,
                ))
                .child(hud_inline_metric(
                    crate::i18n::t("session.telemetry.metric_frame_delay"),
                    frm_text,
                    label_color,
                    frm_color,
                ))
                .child(hud_inline_metric(
                    crate::i18n::t("session.telemetry.metric_loss"),
                    loss_text,
                    label_color,
                    loss_color,
                )),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .border_t_1()
                .border_color(theme.telemetry_hud_divider)
                .pt(px(3.0))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .font_family(ThemeTokens::mono_font_family())
                        .text_size(px(10.5))
                        .text_color(theme.telemetry_hud_foreground.opacity(0.92))
                        .child(mode_text),
                ),
        )
        .into_any_element()
}

/// 渲染紧凑单行指标并禁止收缩，避免三项数据在窄 HUD 中互相挤压。
fn hud_inline_metric(
    label: &'static str,
    value: String,
    label_color: Hsla,
    value_color: Hsla,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .flex_shrink_0()
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(10.0))
                .text_color(label_color)
                .child(label),
        )
        .child(
            div()
                .font_family(ThemeTokens::mono_font_family())
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(value_color)
                .child(value),
        )
        .into_any_element()
}

/// 渲染双列遥测网格中的单个指标单元格（左弱化微标签 + 右等宽清晰数值）。
fn hud_metric_cell(
    label: &'static str,
    value: String,
    label_color: Hsla,
    value_color: Hsla,
) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(10.0))
                .text_color(label_color)
                .child(label),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(ThemeTokens::mono_font_family())
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(value_color)
                .child(value),
        )
        .into_any_element()
}
