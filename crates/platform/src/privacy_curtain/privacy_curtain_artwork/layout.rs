//! 防窥保护幕居中品牌与紧急退出提示条的 DPI 自适应布局与等比收敛纯逻辑。
//!
//! @author kongweiguang

use super::{
    BRAND_FONT_DIP, BRAND_GLOW_DIP, BRAND_ICON_DIP, CurtainOverlayLayout, HINT_FONT_DIP,
    KEYCAP_FONT_DIP, MeasuredOverlayText, OverlayRect, SUBTITLE_FONT_DIP, TITLE_FONT_DIP,
    TextExtent,
};

/// 保守估算单行文本 DIP 宽高：CJK 按 1.05 字宽、ASCII 按 0.70、空格 0.40，行高 1.4 倍。
fn estimate_text_extent(text: &str, font_dip: f32) -> TextExtent {
    let units: f32 = text
        .chars()
        .map(|ch| {
            if ch == ' ' {
                0.40
            } else if ch.is_ascii() {
                0.70
            } else {
                1.05
            }
        })
        .sum();
    (units * font_dip, (font_dip * 1.4).ceil())
}

/// 无原生文本度量时的保守 DIP 回退度量；`dpi` 仅对齐原生入口签名与零值兜底。
pub fn fallback_measured_text(dpi: u32) -> MeasuredOverlayText {
    let _ = dpi.max(96);
    MeasuredOverlayText {
        brand: estimate_text_extent("nnDesk", BRAND_FONT_DIP),
        title: estimate_text_extent("隐私防窥模式已开启", TITLE_FONT_DIP),
        subtitle: estimate_text_extent("此屏幕正在受到远程安全保护", SUBTITLE_FONT_DIP),
        prefix: estimate_text_extent("本机按", HINT_FONT_DIP),
        ctrl: estimate_text_extent("Ctrl", KEYCAP_FONT_DIP),
        alt: estimate_text_extent("Alt", KEYCAP_FONT_DIP),
        p: estimate_text_extent("P", KEYCAP_FONT_DIP),
        plus: estimate_text_extent("+", HINT_FONT_DIP),
        action: estimate_text_extent("紧急退出并锁屏", HINT_FONT_DIP),
    }
}

/// 将矩形钳制到 `width × height` 客户区内，避免取整或极小屏导致任何绘制越界。
fn clamp_rect(rect: OverlayRect, width: i32, height: i32) -> OverlayRect {
    let x = rect.x.clamp(0, width);
    let y = rect.y.clamp(0, height);
    OverlayRect {
        x,
        y,
        width: rect.width.max(0).min(width - x),
        height: rect.height.max(0).min(height - y),
    }
}

/// 将布局内全部矩形统一钳制到客户区，保证任何屏幕尺寸下都无越界绘制。
fn clamp_overlay_layout(mut layout: CurtainOverlayLayout) -> CurtainOverlayLayout {
    let (w, h) = (layout.client_width, layout.client_height);
    for rect in [
        &mut layout.brand_glow,
        &mut layout.brand_icon,
        &mut layout.brand_label,
        &mut layout.title,
        &mut layout.subtitle,
        &mut layout.hint_bar,
        &mut layout.hint_prefix,
        &mut layout.keycap_ctrl,
        &mut layout.plus_ctrl_alt,
        &mut layout.keycap_alt,
        &mut layout.plus_alt_p,
        &mut layout.keycap_p,
        &mut layout.hint_action,
    ] {
        *rect = clamp_rect(*rect, w, h);
    }
    layout
}

const SLOT_PREFIX: usize = 0;
const SLOT_CTRL: usize = 1;
const SLOT_PLUS1: usize = 2;
const SLOT_ALT: usize = 3;
const SLOT_PLUS2: usize = 4;
const SLOT_P: usize = 5;
const SLOT_ACTION: usize = 6;

/// 复用同一套横向排布算法：按前置间距排列，条带内垂直居中，整体以 `center_x` 居中。
fn place_hint_row(
    center_x: i32,
    band_y: i32,
    band_h: i32,
    specs: &[(usize, i32, i32, i32)],
    slots: &mut [OverlayRect; 7],
) {
    let total_w: i32 = specs.iter().map(|&(_, w, _, g)| w.max(0) + g.max(0)).sum();
    let mut x = center_x - total_w / 2;
    for &(slot, width, height, gap_before) in specs {
        x += gap_before.max(0);
        slots[slot] = OverlayRect {
            x,
            y: band_y + (band_h - height).max(0) / 2,
            width: width.max(0),
            height: height.max(0),
        };
        x += width.max(0);
    }
}

/// 在有效缩放系数 `u`（像素每 DIP）下构建未钳制布局，并返回自然内容宽高供等比收敛。
fn build_overlay_layout(
    client_w: i32,
    client_h: i32,
    dpi: u32,
    u: f32,
    stacked: bool,
    m: &MeasuredOverlayText,
    margin_px: i32,
) -> (CurtainOverlayLayout, i32, i32) {
    let scale = dpi.max(96) as f32 / 96.0;
    let px = |d: f32| -> i32 { (d * u).round().max(1.0) as i32 };
    let gap = |d: f32| -> i32 { (d * u).round().max(0.0) as i32 };
    let th = |e: TextExtent| -> i32 { (e.1 * u).ceil() as i32 + (4.0 * u).ceil() as i32 + 2 };
    let tw = |e: TextExtent| -> i32 { (e.0 * u).ceil().max(1.0) as i32 };
    let label = |e: TextExtent| -> i32 { (e.0 * u).ceil() as i32 + (6.0 * u).ceil() as i32 + 2 };
    let key = |e: TextExtent| -> i32 { (e.0 * u).ceil() as i32 + 2 * (10.0 * u).ceil() as i32 + 2 };
    let rect = |x: i32, y: i32, width: i32, height: i32| OverlayRect {
        x,
        y,
        width,
        height,
    };
    let max_of = |v: &[i32]| v.iter().copied().max().unwrap_or(1);
    let (brand_h, title_h, sub_h) = (th(m.brand), th(m.title), th(m.subtitle));
    let keycap_h = max_of(&[px(26.0), th(m.ctrl), th(m.alt), th(m.p)]);
    let line_h = max_of(&[keycap_h, th(m.prefix), th(m.action), th(m.plus)]);
    let glow = px(BRAND_GLOW_DIP);
    let icon = px(BRAND_ICON_DIP).min(glow);
    let (g_glow_brand, g_brand_title, g_title_sub, g_sub_hint) =
        (gap(10.0), gap(14.0), gap(6.0), gap(24.0));
    let (g_pre_ctrl, g_inline, g_action, g_stack, pad_st) =
        (gap(8.0), gap(5.0), gap(10.0), gap(6.0), gap(10.0));
    let pad_x = gap(16.0).max(1);
    let (p_w, a_w, plus_w) = (label(m.prefix), label(m.action), label(m.plus));
    let (ctrl_w, alt_w, key_p_w) = (key(m.ctrl), key(m.alt), key(m.p));
    let key_row_w = [p_w, ctrl_w, plus_w, alt_w, plus_w, key_p_w]
        .into_iter()
        .sum::<i32>()
        + g_pre_ctrl
        + 4 * g_inline;
    let (hint_w, hint_h) = if stacked {
        (
            (max_of(&[key_row_w, a_w]) + 2 * pad_x).max(1),
            (2 * (pad_st + line_h) + g_stack).max(1),
        )
    } else {
        (
            (key_row_w + g_action + a_w + 2 * pad_x).max(1),
            px(46.0).max(line_h + gap(16.0)),
        )
    };
    let total_h = glow
        + g_glow_brand
        + brand_h
        + g_brand_title
        + title_h
        + g_title_sub
        + sub_h
        + g_sub_hint
        + hint_h;
    let content_w = max_of(&[hint_w, glow, tw(m.brand), tw(m.title), tw(m.subtitle)]).max(1);
    let top = ((client_h - total_h) / 2).max(0);
    let cx = |w: i32| ((client_w - w) / 2).max(0);
    let avail_w = (client_w - margin_px * 2).max(1);
    let text_x = ((client_w - avail_w) / 2).max(0);
    let brand_glow = rect(cx(glow), top, glow, glow);
    let off = (glow - icon) / 2;
    let brand_icon = rect(brand_glow.x + off, top + off, icon, icon);
    let mut y = top + glow + g_glow_brand;
    // 品牌名/标题/副标题占满可用内容宽度，居中绘制时 ClearType 横向溢出永不被裁剪。
    let brand_label = rect(text_x, y, avail_w, brand_h);
    y += brand_h + g_brand_title;
    let title = rect(text_x, y, avail_w, title_h);
    y += title_h + g_title_sub;
    let subtitle = rect(text_x, y, avail_w, sub_h);
    y += sub_h + g_sub_hint;
    let hint_bar = rect(cx(hint_w), y, hint_w, hint_h);
    let mut slots = [OverlayRect::default(); 7];
    let bar_cx = hint_bar.x + hint_w / 2;
    let specs = [
        (SLOT_PREFIX, p_w, line_h, 0),
        (SLOT_CTRL, ctrl_w, keycap_h, g_pre_ctrl),
        (SLOT_PLUS1, plus_w, line_h, g_inline),
        (SLOT_ALT, alt_w, keycap_h, g_inline),
        (SLOT_PLUS2, plus_w, line_h, g_inline),
        (SLOT_P, key_p_w, keycap_h, g_inline),
        (SLOT_ACTION, a_w, line_h, g_action),
    ];
    if stacked {
        let l1 = hint_bar.y + pad_st;
        place_hint_row(bar_cx, l1, line_h, &specs[..6], &mut slots);
        let act = [(SLOT_ACTION, a_w, line_h, 0)];
        place_hint_row(bar_cx, l1 + line_h + g_stack, line_h, &act, &mut slots);
    } else {
        place_hint_row(bar_cx, hint_bar.y, hint_h, &specs, &mut slots);
    }
    let layout = CurtainOverlayLayout {
        client_width: client_w,
        client_height: client_h,
        dpi,
        fit: u / scale,
        stacked_hint: stacked,
        brand_glow,
        brand_icon,
        brand_label,
        brand_font_px: px(BRAND_FONT_DIP),
        title,
        title_font_px: px(TITLE_FONT_DIP),
        subtitle,
        subtitle_font_px: px(SUBTITLE_FONT_DIP),
        hint_bar,
        hint_prefix: slots[SLOT_PREFIX],
        keycap_ctrl: slots[SLOT_CTRL],
        plus_ctrl_alt: slots[SLOT_PLUS1],
        keycap_alt: slots[SLOT_ALT],
        plus_alt_p: slots[SLOT_PLUS2],
        keycap_p: slots[SLOT_P],
        hint_action: slots[SLOT_ACTION],
        hint_font_px: px(HINT_FONT_DIP),
        keycap_font_px: px(KEYCAP_FONT_DIP),
    };
    (layout, content_w, total_h)
}

/// 使用给定文本度量计算布局：按 `avail_w × avail_h` 迭代求统一等比 `fit`，零越界绘制。
pub fn compute_overlay_layout_with_measured(
    client_w: i32,
    client_h: i32,
    dpi: u32,
    measured: &MeasuredOverlayText,
) -> CurtainOverlayLayout {
    let (w, h) = (client_w.max(0), client_h.max(0));
    let dpi = dpi.max(96);
    let scale = dpi as f32 / 96.0;
    if w == 0 || h == 0 {
        return CurtainOverlayLayout {
            client_width: w,
            client_height: h,
            dpi,
            ..CurtainOverlayLayout::default()
        };
    }
    let margin = (12.0 * scale)
        .min(w as f32 * 0.04)
        .min(h as f32 * 0.04)
        .max(2.0);
    let margin_px = (margin.floor() as i32)
        .min(((w.min(h) - 1).max(0)) / 2)
        .max(0);
    let avail_w = (w - margin_px * 2).max(1);
    let avail_h = (h - margin_px * 2).max(1);
    let single = build_overlay_layout(w, h, dpi, scale, false, measured, margin_px);
    let stacked = w < h || single.0.hint_bar.width > avail_w;

    let mut u = scale;
    let mut resolved = None;
    for _ in 0..5 {
        let (candidate, content_w, content_h) =
            build_overlay_layout(w, h, dpi, u, stacked, measured, margin_px);
        let ratio = (avail_w as f32 / content_w.max(1) as f32)
            .min(avail_h as f32 / content_h.max(1) as f32);
        if ratio >= 0.9995 {
            resolved = Some(candidate);
            break;
        }
        let next = (u * ratio * 0.998).max(scale * 0.05);
        if (next - u).abs() < 1e-4 {
            resolved = Some(candidate);
            break;
        }
        u = next;
    }
    let raw = resolved
        .unwrap_or_else(|| build_overlay_layout(w, h, dpi, u, stacked, measured, margin_px).0);
    clamp_overlay_layout(raw)
}

/// 使用保守回退度量计算布局的便捷入口（非 Windows 与布局单测使用）。
pub fn compute_overlay_layout(client_w: i32, client_h: i32, dpi: u32) -> CurtainOverlayLayout {
    compute_overlay_layout_with_measured(client_w, client_h, dpi, &fallback_measured_text(dpi))
}
