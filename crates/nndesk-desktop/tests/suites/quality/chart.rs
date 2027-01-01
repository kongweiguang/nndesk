//! 同一张小字图供合成采集器和验收器使用。以采集位置对齐，禁止在解码图里搜索最有利的偏移。
//! @author kongweiguang

use super::TextScore;
use std::sync::OnceLock;

pub(super) const WIDTH: usize = 608;
pub(super) const HEIGHT: usize = 224;
pub(super) const AREA: usize = WIDTH * HEIGHT;
const LINE: usize = 28;

/// 固定 14～18 像素的中文、数字和代码图，不依赖被测机字体或真实桌面。
pub(super) fn reference() -> &'static [u8] {
    static IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let image = image::load_from_memory(include_bytes!("office.png"))
            .expect("小字基准图损坏")
            .to_rgb8();
        assert_eq!(image.dimensions(), (WIDTH as u32, HEIGHT as u32));
        image.pixels().map(|p| p[1]).collect()
    })
}

/// 每组只在同字号、等宽的易混字符间比较。若另一字的平方误差更小或打平，就不能证明原字能分清。
/// 逐字比较能发现单个 0 变成 O 等整张图笔画重合度很高的错误。
fn confused_glyphs(original: &[u8], decoded: &[u8]) -> usize {
    const GROUPS: &[(usize, usize, &[usize])] = &[
        (4, 8, &[64, 72, 144]),         // > = !
        (6, 16, &[233, 254, 275, 296]), // 日 目 口 回
        (6, 16, &[328, 349, 370]),      // 己 已 巳
        (7, 10, &[16, 36]),             // 0 O
        (7, 10, &[56, 76, 96, 116]),    // 1 l I |
        (7, 10, &[136, 156, 176]),      // 6 8 9
    ];
    let mut misses = 0;
    for &(row, width, columns) in GROUPS {
        for &actual in columns {
            let error = |x: usize| {
                let mut sum = 0u32;
                for y in row * LINE..(row + 1) * LINE {
                    for dx in 0..width {
                        let i = y * WIDTH + dx;
                        let delta = decoded[i + actual].abs_diff(original[i + x]);
                        sum += u32::from(delta).pow(2);
                    }
                }
                sum
            };
            let expected = error(actual);
            if columns.iter().any(|&x| x != actual && error(x) <= expected) {
                misses += 1;
            }
        }
    }
    misses
}

/// 用参考图的前景和背景分别计量亮度。单做二值匹配会误放行笔画与背景只差一档的灰字。
pub(super) fn score(crop: &[u8], offset: usize) -> TextScore {
    assert_eq!(crop.len(), AREA);
    let original = reference();
    let mut decoded = crop.to_vec();
    decoded.rotate_right(offset % HEIGHT * WIDTH);
    let (mut dark, mut ink, mut hits) = (0u32, 0u32, 0u32);
    let (mut foreground, mut background) = (0u32, 0u32);
    let mut weakest_line_f1 = 100.0_f64;
    let f1 = |hits: u32, amount: u32| 200.0 * f64::from(hits) / f64::from(amount);
    for row in 0..HEIGHT / LINE {
        let previous = (hits, dark + ink);
        let span = row * WIDTH * LINE..(row + 1) * WIDTH * LINE;
        for (&wanted, &seen) in original[span.clone()].iter().zip(&decoded[span]) {
            if wanted < 128 {
                dark += 1;
                hits += u32::from(seen < 128);
                foreground += u32::from(seen);
            } else {
                background += u32::from(seen);
            }
            ink += u32::from(seen < 128);
        }
        weakest_line_f1 = weakest_line_f1.min(f1(hits - previous.0, dark + ink - previous.1));
    }
    TextScore {
        f1: f1(hits, dark + ink),
        weakest_line_f1,
        contrast: f64::from(background) / f64::from(AREA as u32 - dark)
            - f64::from(foreground) / f64::from(dark),
        confused: confused_glyphs(original, &decoded),
    }
}
