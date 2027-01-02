//! Windows 防窥保护幕 GDI 双缓冲绘制、磨砂玻璃合成、封面壁纸裁剪与离屏渲染子模块。
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, ptr::null_mut};

use nndesk_domain::PrivacyScreenMode;
use windows::Win32::{
    Foundation::{COLORREF, HWND, RECT},
    Graphics::Gdi::*,
    UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::GetClientRect},
};

use super::{
    BRAND_GLOW_RGBA, BRAND_TEXT, COLOR_ACTION, COLOR_BRAND, COLOR_FALLBACK_N, COLOR_KEYCAP,
    COLOR_PLUS, COLOR_PREFIX, COLOR_SUBTITLE, COLOR_TITLE, CURTAIN_ARTWORK_CACHE, CurtainFonts,
    HINT_ACTION_TEXT, HINT_PILL_BORDER_RGBA, HINT_PILL_FILL_RGBA, HINT_PREFIX_TEXT,
    KEYCAP_ALT_TEXT, KEYCAP_BORDER_RGBA, KEYCAP_CTRL_TEXT, KEYCAP_FILL_RGBA, KEYCAP_P_TEXT,
    OwnedBitmap, OwnedFont, OwnedHdc, PLUS_TEXT, SUBTITLE_TEXT, SelectGuard, TITLE_TEXT,
    resolve_curtain_layout, rgb,
};
use crate::platform::{
    privacy_curtain_artwork::{
        CURTAIN_FALLBACK_BG_RGB, CurtainOverlayLayout, DecodedCurtainBitmap, OverlayRect,
        compute_cover_crop_rect, rasterize_aa_rounded_rect_bgra, rasterize_radial_glow_bgra,
    },
    win_privacy_curtain_gui::active_mode,
};

/// 用纯色填充矩形（纯黑真熄屏回退与壁纸解码失败时的海军蓝兜底）。
fn fill_solid(hdc: HDC, rect: &RECT, color: COLORREF) {
    // SAFETY: `CreateSolidBrush` 无前置条件，失败返回无效句柄。
    let brush = unsafe { CreateSolidBrush(color) };
    if brush.is_invalid() {
        return;
    }
    // SAFETY: `rect`/`hdc` 有效且画刷在调用期间存活。
    unsafe {
        let _ = FillRect(hdc, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

/// 构造顶向下 32 位 BGRA `BITMAPINFO`（负 `biHeight` 天然匹配顶向下行序，免手翻行）。
fn top_down_bmi(width: u32, height: u32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        bmiColors: [RGBQUAD::default()],
    }
}

/// 以 `aspect-fill` 封面裁剪与 `HALFTONE` 缩放绘制全屏壁纸；`StretchDIBits` 失败返回 `false`。
fn draw_artwork_background(
    hdc: HDC,
    width: i32,
    height: i32,
    artwork: &DecodedCurtainBitmap,
) -> bool {
    let expected = artwork.width as usize * artwork.height as usize * 4;
    if width <= 0
        || height <= 0
        || artwork.width == 0
        || artwork.height == 0
        || artwork.bgra.len() != expected
    {
        return false;
    }
    let Some(crop) =
        compute_cover_crop_rect(artwork.width, artwork.height, width as u32, height as u32)
    else {
        return false;
    };
    let bmi = top_down_bmi(artwork.width, artwork.height);
    // GDI `StretchDIBits` 的 `ySrc` 以位图底部为原点；顶向下 DIB 需换算自底向上行偏移。
    let src_y = (artwork.height as i32 - crop.y - crop.height).max(0);
    // SAFETY: 位图缓冲与 DIB 头在调用期间存活，负高度表示顶向下行序。
    let copied = unsafe {
        let _ = SetStretchBltMode(hdc, HALFTONE);
        let _ = SetBrushOrgEx(hdc, 0, 0, None);
        StretchDIBits(
            hdc,
            0,
            0,
            width,
            height,
            crop.x,
            src_y,
            crop.width,
            crop.height,
            Some(artwork.bgra.as_ptr().cast::<c_void>()),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        )
    };
    copied > 0
}

/// 将顶向下预乘 BGRA 位图通过临时 DIB Section + `AlphaBlend` 平滑合成到目标矩形。
fn alpha_blend_top_down_bgra(hdc: HDC, rect: OverlayRect, bitmap: &DecodedCurtainBitmap) -> bool {
    let expected = bitmap.width as usize * bitmap.height as usize * 4;
    if rect.width <= 0
        || rect.height <= 0
        || bitmap.width == 0
        || bitmap.height == 0
        || bitmap.bgra.len() != expected
    {
        return false;
    }
    let bmi = top_down_bmi(bitmap.width, bitmap.height);
    let mut bits: *mut c_void = null_mut();
    // SAFETY: `bmi` 合法且输出指针有效；失败返回错误不产生句柄泄漏。
    let Ok(dib) =
        (unsafe { CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) })
    else {
        return false;
    };
    if dib.is_invalid() || bits.is_null() {
        if !dib.is_invalid() {
            let _ = unsafe { DeleteObject(dib.into()) };
        }
        return false;
    }
    let bitmap_guard = OwnedBitmap(dib);
    // SAFETY: DIB 缓冲严格为 `width * height * 4` 字节且与源位图顶向下行序一致。
    unsafe { std::ptr::copy_nonoverlapping(bitmap.bgra.as_ptr(), bits.cast::<u8>(), expected) };
    // SAFETY: 创建临时内存 DC；失败时随局部守卫自动释放位图。
    let mem_dc = unsafe { CreateCompatibleDC(Some(hdc)) };
    if mem_dc.is_invalid() {
        return false;
    }
    let owned_dc = OwnedHdc(mem_dc);
    let Some(_selected) = SelectGuard::new(owned_dc.0, bitmap_guard.0.into()) else {
        return false;
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    // SAFETY: 源/目标 DC 与位图均有效，像素为预乘 BGRA。
    let ok = unsafe {
        AlphaBlend(
            hdc,
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            owned_dc.0,
            0,
            0,
            bitmap.width as i32,
            bitmap.height as i32,
            blend,
        )
    };
    ok.as_bool()
}

/// 用 `image::imageops::resize`（`Lanczos3`）缩放预乘 RGBA 品牌图标并转回预乘 BGRA。
fn scale_brand_icon_bgra(source: &DecodedCurtainBitmap, dst_w: u32, dst_h: u32) -> Option<Vec<u8>> {
    let expected = source.width as usize * source.height as usize * 4;
    if source.width == 0
        || source.height == 0
        || dst_w == 0
        || dst_h == 0
        || source.bgra.len() != expected
    {
        return None;
    }
    let mut rgba = Vec::with_capacity(expected);
    for px in source.bgra.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
    }
    let image = image::RgbaImage::from_raw(source.width, source.height, rgba)?;
    let resized =
        image::imageops::resize(&image, dst_w, dst_h, image::imageops::FilterType::Lanczos3);
    let mut out = Vec::with_capacity(dst_w as usize * dst_h as usize * 4);
    for px in resized.pixels() {
        let a = px[3];
        // Lanczos 振铃可能令预乘通道轻微越界，钳制到 alpha 以内防止加性溢色。
        out.extend_from_slice(&[px[2].min(a), px[1].min(a), px[0].min(a), a]);
    }
    Some(out)
}

/// 绘制抗锯齿磨砂玻璃提示胶囊与三枚键帽表面（零 GDI `RoundRect` 调用）。
fn draw_glass_surfaces(hdc: HDC, layout: &CurtainOverlayLayout, px_per_dip: f32) {
    let border = px_per_dip.clamp(1.0, 2.5);
    let paint = |rect: OverlayRect, radius: f32, fill: [u8; 4], edge: [u8; 4]| {
        if rect.width > 0 && rect.height > 0 {
            let bmp = rasterize_aa_rounded_rect_bgra(
                rect.width as u32,
                rect.height as u32,
                radius,
                fill,
                edge,
                border,
            );
            let _ = alpha_blend_top_down_bgra(hdc, rect, &bmp);
        }
    };
    let bar = layout.hint_bar;
    paint(
        bar,
        bar.height as f32 * 0.5,
        HINT_PILL_FILL_RGBA,
        HINT_PILL_BORDER_RGBA,
    );
    let radius = (6.0 * px_per_dip).max(1.0);
    for rect in [layout.keycap_ctrl, layout.keycap_alt, layout.keycap_p] {
        paint(rect, radius, KEYCAP_FILL_RGBA, KEYCAP_BORDER_RGBA);
    }
}

/// 在指定矩形内绘制居中单行 ClearType 文本（字体由外部一次性创建并复用）。
fn draw_text_centered(hdc: HDC, rect: OverlayRect, text: &str, font: &OwnedFont, color: COLORREF) {
    if rect.width <= 0 || rect.height <= 0 {
        return;
    }
    let Some(_selected) = SelectGuard::new(hdc, font.0.into()) else {
        return;
    };
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut draw_rect = RECT {
        left: rect.x,
        top: rect.y,
        right: rect.right(),
        bottom: rect.bottom(),
    };
    // SAFETY: 字体已选入，矩形与文本缓冲在调用期间有效。
    unsafe {
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, color);
        let _ = SetTextCharacterExtra(hdc, 0);
        let _ = DrawTextW(
            hdc,
            &mut wide,
            &mut draw_rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
}

/// 数据驱动绘制全部 10 段居中文本，复用同一批字体与统一样式表。
fn draw_curtain_texts(hdc: HDC, layout: &CurtainOverlayLayout, fonts: &CurtainFonts) {
    let d = |r, t: &str, f: &OwnedFont, c| draw_text_centered(hdc, r, t, f, c);
    let (l, f) = (layout, fonts);
    d(l.brand_label, BRAND_TEXT, &f.brand, COLOR_BRAND);
    d(l.title, TITLE_TEXT, &f.title, COLOR_TITLE);
    d(l.subtitle, SUBTITLE_TEXT, &f.subtitle, COLOR_SUBTITLE);
    d(l.hint_prefix, HINT_PREFIX_TEXT, &f.hint, COLOR_PREFIX);
    d(l.keycap_ctrl, KEYCAP_CTRL_TEXT, &f.keycap, COLOR_KEYCAP);
    d(l.plus_ctrl_alt, PLUS_TEXT, &f.hint, COLOR_PLUS);
    d(l.keycap_alt, KEYCAP_ALT_TEXT, &f.keycap, COLOR_KEYCAP);
    d(l.plus_alt_p, PLUS_TEXT, &f.hint, COLOR_PLUS);
    d(l.keycap_p, KEYCAP_P_TEXT, &f.keycap, COLOR_KEYCAP);
    d(l.hint_action, HINT_ACTION_TEXT, &f.hint, COLOR_ACTION);
}

/// 绘制 `BlackoutCurtain` 完整视觉：壁纸或深蓝回退、柔光、品牌图标、磨砂玻璃与文字。
fn paint_blackout_curtain(hdc: HDC, width: i32, height: i32, dpi: u32) {
    if width <= 0 || height <= 0 {
        return;
    }
    let dpi = dpi.max(96);
    CURTAIN_ARTWORK_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.ensure_loaded(PrivacyScreenMode::BlackoutCurtain);
        let backdrop_ok = match cache.artwork.as_ref() {
            Some(artwork) => draw_artwork_background(hdc, width, height, artwork),
            None => false,
        };
        if !backdrop_ok {
            let full = RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };
            let bg = CURTAIN_FALLBACK_BG_RGB;
            fill_solid(hdc, &full, rgb(bg.0, bg.1, bg.2));
        }
        let Some((layout, fonts, px_per_dip)) = resolve_curtain_layout(hdc, width, height, dpi)
        else {
            return;
        };
        let glow =
            rasterize_radial_glow_bgra(layout.brand_glow.width.max(1) as u32, BRAND_GLOW_RGBA);
        let _ = alpha_blend_top_down_bgra(hdc, layout.brand_glow, &glow);
        match cache.brand.as_ref() {
            Some(icon) => {
                let icon_rect = layout.brand_icon;
                let (w, h) = (
                    icon_rect.width.max(1) as u32,
                    icon_rect.height.max(1) as u32,
                );
                if let Some(bgra) = scale_brand_icon_bgra(icon, w, h) {
                    let scaled = DecodedCurtainBitmap {
                        width: w,
                        height: h,
                        bgra,
                    };
                    let _ = alpha_blend_top_down_bgra(hdc, icon_rect, &scaled);
                }
            }
            None => draw_text_centered(hdc, layout.brand_icon, "N", &fonts.title, COLOR_FALLBACK_N),
        }
        draw_glass_surfaces(hdc, &layout, px_per_dip);
        draw_curtain_texts(hdc, &layout, &fonts);
    });
}

/// 将指定模式的目标帧绘制到 `target_hdc`；`MonitorPowerOff` 严格纯黑且零素材/文字/辉光。
fn paint_target(hdc: HDC, mode: PrivacyScreenMode, width: i32, height: i32, dpi: u32) {
    let full = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    match mode {
        PrivacyScreenMode::MonitorPowerOff => fill_solid(hdc, &full, rgb(0, 0, 0)),
        PrivacyScreenMode::BlackoutCurtain => paint_blackout_curtain(hdc, width, height, dpi),
        PrivacyScreenMode::Off => fill_solid(hdc, &full, rgb(0, 0, 0)),
    }
}

/// 双缓冲资源集合：字段声明顺序确保析构时先恢复旧对象、再删位图、最后删内存 DC。
struct DoubleBuffer {
    _selected: SelectGuard,
    _bitmap: OwnedBitmap,
    dc: OwnedHdc,
}

/// 防窥幕布窗口 `WM_PAINT` 唯一入口：按当前模式双缓冲绘制并保证所有 GDI 句柄严格回收。
pub(crate) fn paint_curtain_window(hwnd: HWND) {
    let mode = active_mode();
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: `BeginPaint` 与函数末尾 `EndPaint` 严格配对。
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.is_invalid() {
        return;
    }
    let mut client = RECT::default();
    // SAFETY: `hwnd` 有效，读取客户区矩形。
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
        let _ = unsafe { EndPaint(hwnd, &ps) };
        return;
    }
    let (width, height) = (
        (client.right - client.left).max(0),
        (client.bottom - client.top).max(0),
    );
    if width == 0 || height == 0 {
        let _ = unsafe { EndPaint(hwnd, &ps) };
        return;
    }
    // SAFETY: `hwnd` 有效，查询失败返回 0 时按 96 DPI 兜底。
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let mut buffer: Option<DoubleBuffer> = None;
    let mut target_hdc = hdc;
    // SAFETY: 尝试创建兼容内存 DC 与位图并校验 `SelectObject`；任一失败都回退直接绘制窗口 DC。
    unsafe {
        let mem_dc = CreateCompatibleDC(Some(hdc));
        if !mem_dc.is_invalid() {
            let bitmap = CreateCompatibleBitmap(hdc, width, height);
            if !bitmap.is_invalid() {
                if let Some(selected) = SelectGuard::new(mem_dc, bitmap.into()) {
                    buffer = Some(DoubleBuffer {
                        _selected: selected,
                        _bitmap: OwnedBitmap(bitmap),
                        dc: OwnedHdc(mem_dc),
                    });
                    target_hdc = mem_dc;
                } else {
                    let _ = DeleteObject(bitmap.into());
                    let _ = DeleteDC(mem_dc);
                }
            } else {
                let _ = DeleteDC(mem_dc);
            }
        }
    }
    paint_target(target_hdc, mode, width, height, dpi);
    if let Some(buffer) = &buffer {
        // SAFETY: 双缓冲内容已绘制完成，整帧复制回窗口 DC；失败时回退直接重绘窗口 DC。
        if unsafe { BitBlt(hdc, 0, 0, width, height, Some(buffer.dc.0), 0, 0, SRCCOPY) }.is_err() {
            paint_target(hdc, mode, width, height, dpi);
        }
    }
    let _ = unsafe { EndPaint(hwnd, &ps) };
}

/// 供窗口过程在 `WM_DPICHANGED` 时请求按新 DPI 重排并重绘整窗。
pub(crate) fn invalidate_curtain_for_dpi_change(hwnd: HWND) {
    // SAFETY: `hwnd` 为当前有效防窥幕布窗口。
    let _ = unsafe { InvalidateRect(Some(hwnd), None, true) };
}

/// 在顶向下 32 位离屏 DIB Section 上执行 `draw`，供原生测试渲染与度量校验共用。
fn with_offscreen_dib<R>(
    width: u32,
    height: u32,
    draw: impl FnOnce(HDC, &mut [u8]) -> Result<R, String>,
) -> Result<R, String> {
    if width == 0 || height == 0 {
        return Err("离屏防窥幕布尺寸为 0".to_owned());
    }
    // SAFETY: 创建兼容内存 DC；失败返回无效句柄。
    let mem_dc = unsafe { CreateCompatibleDC(None) };
    if mem_dc.is_invalid() {
        return Err("CreateCompatibleDC 创建离屏 DC 失败".to_owned());
    }
    let owned_dc = OwnedHdc(mem_dc);
    let bmi = top_down_bmi(width, height);
    let mut bits: *mut c_void = null_mut();
    // SAFETY: `bmi` 与输出指针有效，失败返回错误不泄漏句柄。
    let dib =
        unsafe { CreateDIBSection(Some(owned_dc.0), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
            .map_err(|err| format!("CreateDIBSection 创建离屏位图失败：{err}"))?;
    if dib.is_invalid() || bits.is_null() {
        if !dib.is_invalid() {
            let _ = unsafe { DeleteObject(dib.into()) };
        }
        return Err("CreateDIBSection 返回空位图".to_owned());
    }
    let owned_bitmap = OwnedBitmap(dib);
    let Some(_selected) = SelectGuard::new(owned_dc.0, owned_bitmap.0.into()) else {
        return Err("SelectObject 选入离屏位图失败".to_owned());
    };
    // SAFETY: DIB Section 至少 `width * height * 4` 字节且在本函数作用域内有效。
    let pixels = unsafe {
        std::slice::from_raw_parts_mut(bits.cast::<u8>(), width as usize * height as usize * 4)
    };
    draw(owned_dc.0, pixels)
}

/// 离屏渲染完整黑幕防窥画面为顶向下 BGRA（与窗口 `WM_PAINT` 共享同一绘制路径）。
pub fn render_blackout_curtain_to_bgra(
    width: u32,
    height: u32,
    dpi: u32,
) -> Result<DecodedCurtainBitmap, String> {
    with_offscreen_dib(width, height, |hdc, pixels| {
        paint_blackout_curtain(hdc, width as i32, height as i32, dpi.max(96));
        let mut bgra = pixels.to_vec();
        // GDI 32 位 DIB 不保证写入 alpha 字节；预览输出统一标记为不透明。
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }
        Ok(DecodedCurtainBitmap {
            width,
            height,
            bgra,
        })
    })
}

/// 返回与正式 `WM_PAINT` 一致的原生度量布局，供外置测试核对每段文本零裁剪。
pub fn curtain_layout_for_test(
    width: u32,
    height: u32,
    dpi: u32,
) -> Result<CurtainOverlayLayout, String> {
    // SAFETY: 创建临时内存 DC；失败返回无效句柄。
    let hdc = unsafe { CreateCompatibleDC(None) };
    if hdc.is_invalid() {
        return Err("CreateCompatibleDC 创建测试 DC 失败".to_owned());
    }
    let owned = OwnedHdc(hdc);
    resolve_curtain_layout(owned.0, width as i32, height as i32, dpi.max(96))
        .map(|(layout, _, _)| layout)
        .ok_or_else(|| "创建字体或解析原生文本布局失败".to_owned())
}
