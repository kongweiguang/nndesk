//! 隐私防窥保护幕跨平台视觉素材、封面裁剪、抗锯齿软件光栅与 DPI 自适应布局纯逻辑模块。
//!
//! 约束：`MonitorPowerOff`/`Off` 严格绕过图片解码；磨砂玻璃与径向辉光用纯 Rust SDF 预乘 BGRA 光栅生成，
//! 布局算法拆离至 `layout.rs`，跨平台可测且零锯齿 GDI 圆角调用。
//!
//! @author kongweiguang

mod layout;

pub use layout::{
    compute_overlay_layout, compute_overlay_layout_with_measured, fallback_measured_text,
};

use nndesk_domain::PrivacyScreenMode;

/// 内嵌防窥壁纸 PNG（1344×756，16:9 不透明 sRGB，源图无损转码以控制二进制体积）。
pub const CURTAIN_ARTWORK_PNG: &[u8] =
    include_bytes!("../../../../../../resources/privacy/privacy-curtain.png");
/// 内嵌 `nnDesk` 256×256 品牌图标 PNG（含透明通道，解码为预乘 BGRA 用于平滑合成）。
pub const BRAND_ICON_PNG: &[u8] =
    include_bytes!("../../../../../../resources/icons/nndesk-256.png");
/// 防窥壁纸解码失败时的深海军蓝纯色回退背景。
pub const CURTAIN_FALLBACK_BG_RGB: (u8, u8, u8) = (0x06, 0x0D, 0x1B);

/// 各排版角色的逻辑字号（DIP），供原生字体创建与跨平台回退度量共享单一真值。
pub const BRAND_FONT_DIP: f32 = 14.0;
pub const TITLE_FONT_DIP: f32 = 30.0;
pub const SUBTITLE_FONT_DIP: f32 = 15.0;
pub const HINT_FONT_DIP: f32 = 13.0;
pub const KEYCAP_FONT_DIP: f32 = 12.5;
/// 品牌图标与背后柔光辉光的逻辑尺寸（DIP）。
pub const BRAND_ICON_DIP: f32 = 68.0;
pub const BRAND_GLOW_DIP: f32 = 104.0;

/// 解码后的顶向下 32 位 BGRA 位图：壁纸 alpha 为 255；图标与软件光栅为预乘 alpha。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedCurtainBitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// 源图到目标区域的居中 `aspect-fill` 裁剪矩形（源图像素坐标）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CoverCropRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// 客户区内的整数像素矩形（左上原点）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OverlayRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl OverlayRect {
    /// 右边界（开区间）。
    pub const fn right(&self) -> i32 {
        self.x + self.width
    }

    /// 下边界（开区间）。
    pub const fn bottom(&self) -> i32 {
        self.y + self.height
    }

    /// 判断矩形是否完全落在 `width × height` 客户区内。
    pub const fn is_inside(&self, width: i32, height: i32) -> bool {
        self.x >= 0
            && self.y >= 0
            && self.width >= 0
            && self.height >= 0
            && self.right() <= width
            && self.bottom() <= height
    }
}

/// 以 DIP 记录的单段文本宽高 `(width, height)`，DPI/缩放时线性乘以有效像素比例。
pub type TextExtent = (f32, f32);

/// 全部可见文本的原生/回退度量集合。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MeasuredOverlayText {
    pub brand: TextExtent,
    pub title: TextExtent,
    pub subtitle: TextExtent,
    pub prefix: TextExtent,
    pub ctrl: TextExtent,
    pub alt: TextExtent,
    pub p: TextExtent,
    pub plus: TextExtent,
    pub action: TextExtent,
}

/// 防窥幕布居中品牌与紧急退出提示条的 DPI 自适应布局结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CurtainOverlayLayout {
    pub client_width: i32,
    pub client_height: i32,
    pub dpi: u32,
    /// 统一等比缩放系数（`1.0` 表示无需缩小，`< 1.0` 表示窄屏/竖屏/极小屏等比收缩）。
    pub fit: f32,
    /// 窄屏/竖屏下提示条是否折叠为两行（键位行 + 退出说明行）。
    pub stacked_hint: bool,
    pub brand_glow: OverlayRect,
    pub brand_icon: OverlayRect,
    pub brand_label: OverlayRect,
    pub brand_font_px: i32,
    pub title: OverlayRect,
    pub title_font_px: i32,
    pub subtitle: OverlayRect,
    pub subtitle_font_px: i32,
    pub hint_bar: OverlayRect,
    pub hint_prefix: OverlayRect,
    pub keycap_ctrl: OverlayRect,
    pub plus_ctrl_alt: OverlayRect,
    pub keycap_alt: OverlayRect,
    pub plus_alt_p: OverlayRect,
    pub keycap_p: OverlayRect,
    pub hint_action: OverlayRect,
    pub hint_font_px: i32,
    pub keycap_font_px: i32,
}

impl CurtainOverlayLayout {
    /// 返回布局中全部可见矩形，供外置测试统一校验边界约束。
    pub fn all_rects(&self) -> [OverlayRect; 13] {
        [
            self.brand_glow,
            self.brand_icon,
            self.brand_label,
            self.title,
            self.subtitle,
            self.hint_bar,
            self.hint_prefix,
            self.keycap_ctrl,
            self.plus_ctrl_alt,
            self.keycap_alt,
            self.plus_alt_p,
            self.keycap_p,
            self.hint_action,
        ]
    }
}

/// 防窥幕软件光栅与 PNG 解码允许的单边最大像素数，防止恶意/异常输入导致整数溢出或巨量分配。
const MAX_CURTAIN_BITMAP_DIM: u32 = 16_384;
/// 防窥幕 BGRA 位图允许的最大总字节数（256 MiB）。
const MAX_CURTAIN_BITMAP_BYTES: usize = 256 * 1024 * 1024;

/// 以溢出安全乘法计算 BGRA 位图所需字节长度并核验硬上限。
fn checked_bgra_byte_len(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err("位图尺寸为 0".to_owned());
    }
    if width > MAX_CURTAIN_BITMAP_DIM || height > MAX_CURTAIN_BITMAP_DIM {
        return Err(format!(
            "位图尺寸（{width}x{height}）超过安全上限（{MAX_CURTAIN_BITMAP_DIM}）"
        ));
    }
    let bytes = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("位图尺寸（{width}x{height}）字节计算溢出"))?;
    if bytes > MAX_CURTAIN_BITMAP_BYTES {
        return Err(format!(
            "位图字节数（{bytes}）超过安全上限（{MAX_CURTAIN_BITMAP_BYTES}）"
        ));
    }
    Ok(bytes)
}

/// 公共 PNG 解码：不透明模式输出壁纸 BGRA，预乘模式输出适配 `AlphaBlend` 的品牌图标 BGRA。
fn decode_png_bgra(
    png_bytes: &[u8],
    label: &str,
    premultiply: bool,
) -> Result<DecodedCurtainBitmap, String> {
    let image = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
        .map_err(|err| format!("解码{label} PNG 失败：{err}"))?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let capacity =
        checked_bgra_byte_len(width, height).map_err(|reason| format!("{label}{reason}"))?;
    let mut bgra = Vec::with_capacity(capacity);
    for px in rgba.pixels() {
        let a = px[3];
        let pre = |c: u8| {
            if premultiply {
                ((u16::from(c) * u16::from(a) + 127) / 255) as u8
            } else {
                c
            }
        };
        let out_a = if premultiply { a } else { 0xFF };
        bgra.extend_from_slice(&[pre(px[2]), pre(px[1]), pre(px[0]), out_a]);
    }
    Ok(DecodedCurtainBitmap {
        width,
        height,
        bgra,
    })
}

/// 将 PNG 字节解码为不透明顶向下 BGRA 壁纸位图（损坏/空尺寸返回可读错误走纯色回退）。
pub fn decode_curtain_artwork_bgra_from_bytes(
    png_bytes: &[u8],
) -> Result<DecodedCurtainBitmap, String> {
    decode_png_bgra(png_bytes, "防窥壁纸", false)
}

/// 解码内嵌默认防窥壁纸为不透明 BGRA 位图。
pub fn decode_default_curtain_artwork_bgra() -> Result<DecodedCurtainBitmap, String> {
    decode_curtain_artwork_bgra_from_bytes(CURTAIN_ARTWORK_PNG)
}

/// 将 PNG 字节解码为预乘 alpha 的顶向下 BGRA 品牌图标位图（适配 `AlphaBlend`）。
pub fn decode_brand_icon_bgra_from_bytes(png_bytes: &[u8]) -> Result<DecodedCurtainBitmap, String> {
    decode_png_bgra(png_bytes, "品牌图标", true)
}

/// 按模式决定是否执行壁纸解码：`MonitorPowerOff` 与 `Off` 严格绕过解码器，仅黑幕模式加载素材。
pub fn load_curtain_artwork_for_mode(
    mode: PrivacyScreenMode,
    decoder: impl FnOnce() -> Result<DecodedCurtainBitmap, String>,
) -> Result<Option<DecodedCurtainBitmap>, String> {
    match mode {
        PrivacyScreenMode::MonitorPowerOff | PrivacyScreenMode::Off => Ok(None),
        PrivacyScreenMode::BlackoutCurtain => decoder().map(Some),
    }
}

/// 计算源图到目标尺寸的居中 `aspect-fill` 裁剪矩形，保证不拉伸、不留黑边。
pub fn compute_cover_crop_rect(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Option<CoverCropRect> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let src_aspect = f64::from(src_w) / f64::from(src_h);
    let dst_aspect = f64::from(dst_w) / f64::from(dst_h);
    let (crop_w, crop_h) = if src_aspect > dst_aspect {
        let width = (f64::from(src_h) * dst_aspect).round() as i64;
        (width.clamp(1, i64::from(src_w)), i64::from(src_h))
    } else {
        let height = (f64::from(src_w) / dst_aspect).round() as i64;
        (i64::from(src_w), height.clamp(1, i64::from(src_h)))
    };
    let x = (i64::from(src_w) - crop_w) / 2;
    let y = (i64::from(src_h) - crop_h) / 2;
    Some(CoverCropRect {
        x: x as i32,
        y: y as i32,
        width: crop_w as i32,
        height: crop_h as i32,
    })
}

/// 将 RGBA 颜色按覆盖率与层 alpha 量化为预乘 BGRA 字节，严格保持通道不超过 alpha。
fn premultiplied_u8(rgba: [u8; 4], coverage: f32) -> [u8; 4] {
    let cov = coverage.clamp(0.0, 1.0);
    let a = f32::from(rgba[3]);
    let q = |c: u8| (f32::from(c) * a / 255.0 * cov).round() as u8;
    [q(rgba[2]), q(rgba[1]), q(rgba[0]), (a * cov).round() as u8]
}

/// 以有向距离场（SDF）软件光栅生成抗锯齿圆角矩形/胶囊，输出顶向下预乘 BGRA 位图。
///
/// `coverage = clamp(0.5 - signed_distance, 0..1)` 给出 1px 平滑边缘，填充与描边分层合成。
pub fn rasterize_aa_rounded_rect_bgra(
    width: u32,
    height: u32,
    radius: f32,
    fill_rgba: [u8; 4],
    border_rgba: [u8; 4],
    border_px: f32,
) -> DecodedCurtainBitmap {
    let Ok(capacity) = checked_bgra_byte_len(width, height) else {
        return DecodedCurtainBitmap {
            width: 0,
            height: 0,
            bgra: Vec::new(),
        };
    };
    let mut bgra = Vec::with_capacity(capacity);
    let (half_w, half_h) = (width as f32 * 0.5, height as f32 * 0.5);
    let corner = radius.clamp(0.0, half_w.min(half_h));
    let border = border_px.max(0.0);
    for y in 0..height {
        let py = y as f32 + 0.5 - half_h;
        for x in 0..width {
            let px = x as f32 + 0.5 - half_w;
            let qx = px.abs() - (half_w - corner);
            let qy = py.abs() - (half_h - corner);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let dist = outside + qx.max(qy).min(0.0) - corner;
            let outer = (0.5 - dist).clamp(0.0, 1.0);
            if outer <= 0.0 {
                bgra.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let inner = if border > 0.0 {
                (0.5 - (dist + border)).clamp(0.0, 1.0)
            } else {
                outer
            };
            let fill = premultiplied_u8(fill_rgba, inner);
            let edge = premultiplied_u8(border_rgba, (outer - inner).max(0.0));
            bgra.extend_from_slice(&[
                fill[0].saturating_add(edge[0]),
                fill[1].saturating_add(edge[1]),
                fill[2].saturating_add(edge[2]),
                fill[3].saturating_add(edge[3]),
            ]);
        }
    }
    DecodedCurtainBitmap {
        width,
        height,
        bgra,
    }
}

/// 以径向平滑衰减软件光栅生成品牌图标背后的柔光蓝色氛围辉光（顶向下预乘 BGRA）。
pub fn rasterize_radial_glow_bgra(size: u32, center_rgba: [u8; 4]) -> DecodedCurtainBitmap {
    let Ok(capacity) = checked_bgra_byte_len(size, size) else {
        return DecodedCurtainBitmap {
            width: 0,
            height: 0,
            bgra: Vec::new(),
        };
    };
    let mut bgra = Vec::with_capacity(capacity);
    let center = (size as f32 - 1.0) * 0.5;
    let radius = (size as f32 * 0.5).max(1.0);
    for y in 0..size {
        let dy = y as f32 - center;
        for x in 0..size {
            let dx = x as f32 - center;
            let t = (1.0 - (dx * dx + dy * dy).sqrt() / radius).clamp(0.0, 1.0);
            bgra.extend_from_slice(&premultiplied_u8(center_rgba, t * t * (3.0 - 2.0 * t)));
        }
    }
    DecodedCurtainBitmap {
        width: size,
        height: size,
        bgra,
    }
}
