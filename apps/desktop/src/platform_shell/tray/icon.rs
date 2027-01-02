//! 系统托盘品牌图标解码、程序化回退及被控状态徽标合成子模块（`tray` 内部模块）。
//!
//! @author kongweiguang

use image::{ImageFormat, imageops::FilterType};
use tracing::warn;
use tray_icon::Icon;

/// 品牌 2B 陶瓷白·苹果蓝 256×256 高清图标编译期内嵌字节（与标题栏、任务栏图标 100% 统一）。
pub const BRAND_TRAY_ICON_PNG: &[u8] =
    include_bytes!("../../../../../resources/icons/nndesk-256.png");

/// 系统托盘标准 RGBA 图标尺寸（32×32，兼顾高 DPI 托盘清晰度与各平台内存开销）。
pub const TRAY_ICON_SIZE: u32 = 32;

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
