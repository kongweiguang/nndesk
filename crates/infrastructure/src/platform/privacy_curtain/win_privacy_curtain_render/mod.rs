//! Windows 防窥保护幕原生高 DPI 绘制：原生文本度量、抗锯齿磨砂玻璃合成、品牌柔光与双缓冲。
//!
//! 约束：`MonitorPowerOff` 严格纯黑且零素材/文字/辉光；GDI 句柄 RAII 回收；
//! 字体/度量/素材缓存位于本模块，双缓冲与离屏光栅合成拆离至 `gdi_draw.rs`。
//!
//! @author kongweiguang

#![cfg(windows)]

mod gdi_draw;

pub use gdi_draw::{curtain_layout_for_test, render_blackout_curtain_to_bgra};
pub(crate) use gdi_draw::{invalidate_curtain_for_dpi_change, paint_curtain_window};

use std::cell::RefCell;

use nndesk_domain::PrivacyScreenMode;
use windows::Win32::{
    Foundation::{COLORREF, SIZE},
    Graphics::Gdi::*,
};

use super::privacy_curtain_artwork::{
    BRAND_FONT_DIP, BRAND_ICON_PNG, CurtainOverlayLayout, DecodedCurtainBitmap, HINT_FONT_DIP,
    KEYCAP_FONT_DIP, MeasuredOverlayText, SUBTITLE_FONT_DIP, TITLE_FONT_DIP, TextExtent,
    compute_overlay_layout_with_measured, decode_brand_icon_bgra_from_bytes,
    decode_default_curtain_artwork_bgra, fallback_measured_text, load_curtain_artwork_for_mode,
};

pub(super) const FONT_FACE: &str = "Microsoft YaHei UI";
pub(super) const BRAND_TEXT: &str = "nnDesk";
pub(super) const TITLE_TEXT: &str = "隐私防窥模式已开启";
pub(super) const SUBTITLE_TEXT: &str = "此屏幕正在受到远程安全保护";
pub(super) const HINT_PREFIX_TEXT: &str = "本机按";
pub(super) const KEYCAP_CTRL_TEXT: &str = "Ctrl";
pub(super) const KEYCAP_ALT_TEXT: &str = "Alt";
pub(super) const KEYCAP_P_TEXT: &str = "P";
pub(super) const PLUS_TEXT: &str = "+";
pub(super) const HINT_ACTION_TEXT: &str = "紧急退出并锁屏";

/// 磨砂玻璃提示胶囊与键帽的半透明配色（与 macOS 端保持同一视觉语言）。
pub(super) const HINT_PILL_FILL_RGBA: [u8; 4] = [12, 24, 46, 188];
pub(super) const HINT_PILL_BORDER_RGBA: [u8; 4] = [96, 165, 250, 76];
pub(super) const KEYCAP_FILL_RGBA: [u8; 4] = [26, 48, 86, 210];
pub(super) const KEYCAP_BORDER_RGBA: [u8; 4] = [125, 190, 255, 105];
pub(super) const BRAND_GLOW_RGBA: [u8; 4] = [59, 130, 246, 56];

/// 组装 Win32 GDI `COLORREF` 颜色常量。
pub(super) const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

pub(super) const COLOR_BRAND: COLORREF = rgb(0x9D, 0xB8, 0xDF);
pub(super) const COLOR_TITLE: COLORREF = rgb(0xF1, 0xF6, 0xFF);
pub(super) const COLOR_SUBTITLE: COLORREF = rgb(0xB4, 0xC5, 0xDC);
pub(super) const COLOR_PREFIX: COLORREF = rgb(0x9F, 0xB6, 0xD4);
pub(super) const COLOR_KEYCAP: COLORREF = rgb(0xE6, 0xF0, 0xFF);
pub(super) const COLOR_PLUS: COLORREF = rgb(0x7E, 0x97, 0xB8);
pub(super) const COLOR_ACTION: COLORREF = rgb(0xD6, 0xE4, 0xF7);
pub(super) const COLOR_FALLBACK_N: COLORREF = rgb(0x9D, 0xC8, 0xFF);

/// 将 DIP 尺寸按 DPI 缩放为整数像素。
fn dip_px(dpi: u32, dip: f32) -> i32 {
    (dpi.max(96) as f32 / 96.0 * dip).round().max(1.0) as i32
}

pub(super) struct OwnedHdc(pub(super) HDC);
impl Drop for OwnedHdc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}
pub(super) struct OwnedBitmap(pub(super) HBITMAP);
impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { DeleteObject(self.0.into()) };
        }
    }
}
pub(super) struct OwnedFont(pub(super) HFONT);
impl Drop for OwnedFont {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { DeleteObject(self.0.into()) };
        }
    }
}

/// 选入 GDI 对象并在离开作用域时恢复旧对象；`SelectObject` 返回无效句柄时拒绝继续绘制。
pub(super) struct SelectGuard {
    hdc: HDC,
    previous: HGDIOBJ,
}

impl SelectGuard {
    /// 将 `object` 选入 `hdc`；若 `SelectObject` 失败返回 `None` 保证调用方回退安全路径。
    pub(super) fn new(hdc: HDC, object: HGDIOBJ) -> Option<Self> {
        // SAFETY: `hdc` 有效且 `object` 为当前仍存活的 GDI 对象。
        let previous = unsafe { SelectObject(hdc, object) };
        (!previous.is_invalid()).then_some(Self { hdc, previous })
    }
}

impl Drop for SelectGuard {
    fn drop(&mut self) {
        // SAFETY: 恢复原对象，保证随后释放自有对象时其已不再被 DC 选中。
        let _ = unsafe { SelectObject(self.hdc, self.previous) };
    }
}

/// 创建指定像素高度与字重的 `Microsoft YaHei UI` 字体。
fn create_font(px: i32, weight: i32) -> Option<OwnedFont> {
    let mut lf = LOGFONTW {
        lfHeight: -px.max(1),
        lfWeight: weight,
        lfCharSet: DEFAULT_CHARSET,
        lfOutPrecision: OUT_DEFAULT_PRECIS,
        lfClipPrecision: CLIP_DEFAULT_PRECIS,
        lfQuality: CLEARTYPE_QUALITY,
        lfPitchAndFamily: DEFAULT_PITCH.0,
        ..Default::default()
    };
    for (dst, ch) in lf.lfFaceName.iter_mut().zip(FONT_FACE.encode_utf16()) {
        *dst = ch;
    }
    // SAFETY: `lf` 为已填充的合法逻辑字体描述，返回句柄由 `OwnedFont` 回收。
    let font = unsafe { CreateFontIndirectW(&lf) };
    (!font.is_invalid()).then_some(OwnedFont(font))
}

/// 5 个排版角色的原生字体集合：每次绘制仅创建一次并供度量/绘制共享。
pub(super) struct CurtainFonts {
    pub(super) brand: OwnedFont,
    pub(super) title: OwnedFont,
    pub(super) subtitle: OwnedFont,
    pub(super) hint: OwnedFont,
    pub(super) keycap: OwnedFont,
}

impl CurtainFonts {
    /// 按 `[brand, title, subtitle, hint, keycap]` 像素高度创建字体集合。
    fn create(px: [i32; 5]) -> Option<Self> {
        Some(Self {
            brand: create_font(px[0], FW_SEMIBOLD.0 as i32)?,
            title: create_font(px[1], FW_SEMIBOLD.0 as i32)?,
            subtitle: create_font(px[2], FW_NORMAL.0 as i32)?,
            hint: create_font(px[3], FW_NORMAL.0 as i32)?,
            keycap: create_font(px[4], FW_SEMIBOLD.0 as i32)?,
        })
    }

    /// 按布局计算出的字体像素高度重建字体集合，确保绘制与度量 1:1 对齐。
    fn from_layout(layout: &CurtainOverlayLayout) -> Option<Self> {
        Self::create([
            layout.brand_font_px,
            layout.title_font_px,
            layout.subtitle_font_px,
            layout.hint_font_px,
            layout.keycap_font_px,
        ])
    }
}

/// 选中指定字体后用原生 `GetTextExtentPoint32W` 测量单行文本像素宽高。
fn measure_text_px(hdc: HDC, font: &OwnedFont, text: &str) -> Option<(i32, i32)> {
    let _selected = SelectGuard::new(hdc, font.0.into())?;
    let wide: Vec<u16> = text.encode_utf16().collect();
    let mut size = SIZE::default();
    // SAFETY: 字体已成功选入且 `wide` 在调用期间有效。
    let ok = unsafe { GetTextExtentPoint32W(hdc, &wide, &mut size) };
    (ok.as_bool() && size.cx > 0 && size.cy > 0).then_some((size.cx, size.cy))
}

/// 原生测量全部 9 段文本并折算为 DIP 供布局统一缩放，失败时逐项回退保守值。
fn measure_curtain_text(
    hdc: HDC,
    fonts: &CurtainFonts,
    px_per_dip: f32,
    dpi: u32,
) -> MeasuredOverlayText {
    let fallback = fallback_measured_text(dpi);
    let scale = px_per_dip.max(0.01);
    let one = |font: &OwnedFont, text: &str, fb: TextExtent| -> TextExtent {
        measure_text_px(hdc, font, text)
            .map(|(w, h)| (w as f32 / scale, h as f32 / scale))
            .unwrap_or(fb)
    };
    MeasuredOverlayText {
        brand: one(&fonts.brand, BRAND_TEXT, fallback.brand),
        title: one(&fonts.title, TITLE_TEXT, fallback.title),
        subtitle: one(&fonts.subtitle, SUBTITLE_TEXT, fallback.subtitle),
        prefix: one(&fonts.hint, HINT_PREFIX_TEXT, fallback.prefix),
        ctrl: one(&fonts.keycap, KEYCAP_CTRL_TEXT, fallback.ctrl),
        alt: one(&fonts.keycap, KEYCAP_ALT_TEXT, fallback.alt),
        p: one(&fonts.keycap, KEYCAP_P_TEXT, fallback.p),
        plus: one(&fonts.hint, PLUS_TEXT, fallback.plus),
        action: one(&fonts.hint, HINT_ACTION_TEXT, fallback.action),
    }
}

/// 先按 DPI 基准字体原生度量求布局；小屏 `fit < 1` 时按拟合字号重测一次并二次求布局。
pub(super) fn resolve_curtain_layout(
    hdc: HDC,
    width: i32,
    height: i32,
    dpi: u32,
) -> Option<(CurtainOverlayLayout, CurtainFonts, f32)> {
    let dpi = dpi.max(96);
    let scale = dpi as f32 / 96.0;
    let base = CurtainFonts::create([
        dip_px(dpi, BRAND_FONT_DIP),
        dip_px(dpi, TITLE_FONT_DIP),
        dip_px(dpi, SUBTITLE_FONT_DIP),
        dip_px(dpi, HINT_FONT_DIP),
        dip_px(dpi, KEYCAP_FONT_DIP),
    ])?;
    let mut px_per_dip = scale;
    let measured = measure_curtain_text(hdc, &base, px_per_dip, dpi);
    let mut layout = compute_overlay_layout_with_measured(width, height, dpi, &measured);
    if layout.fit < 0.999
        && let Some(fitted) = CurtainFonts::from_layout(&layout)
    {
        px_per_dip = (scale * layout.fit).max(0.05);
        let remeasured = measure_curtain_text(hdc, &fitted, px_per_dip, dpi);
        layout = compute_overlay_layout_with_measured(width, height, dpi, &remeasured);
        px_per_dip = (scale * layout.fit).max(0.05);
    }
    let fonts = CurtainFonts::from_layout(&layout)?;
    Some((layout, fonts, px_per_dip))
}

/// 防窥幕布素材缓存：每个 GUI 线程活跃运行期最多解码一次壁纸与品牌图标。
struct CurtainArtworkCache {
    loaded: bool,
    artwork: Option<DecodedCurtainBitmap>,
    brand: Option<DecodedCurtainBitmap>,
}

impl CurtainArtworkCache {
    /// 构造尚未加载任何素材的空缓存。
    const fn new() -> Self {
        Self {
            loaded: false,
            artwork: None,
            brand: None,
        }
    }

    /// 仅在黑幕模式下加载一次素材；`MonitorPowerOff` 严格绕过解码器。
    fn ensure_loaded(&mut self, mode: PrivacyScreenMode) {
        if mode != PrivacyScreenMode::BlackoutCurtain || self.loaded {
            return;
        }
        self.loaded = true;
        self.artwork = load_curtain_artwork_for_mode(mode, decode_default_curtain_artwork_bgra)
            .ok()
            .flatten();
        self.brand = load_curtain_artwork_for_mode(mode, || {
            decode_brand_icon_bgra_from_bytes(BRAND_ICON_PNG)
        })
        .ok()
        .flatten();
    }

    /// 释放全部已解码位图缓冲。
    fn clear(&mut self) {
        self.loaded = false;
        self.artwork = None;
        self.brand = None;
    }
}

thread_local! {
    pub(super) static CURTAIN_ARTWORK_CACHE: RefCell<CurtainArtworkCache> =
        const { RefCell::new(CurtainArtworkCache::new()) };
}

/// 释放当前 GUI 线程持有的防窥素材缓存（`Off` 成功与运行期销毁时调用）。
pub(crate) fn clear_curtain_artwork_cache() {
    CURTAIN_ARTWORK_CACHE.with(|cache| cache.borrow_mut().clear());
}
