//! 将打分样本与实际显示时间对应，留出可人工复核的原像素，不包含真实桌面。
//! @author kongweiguang

use super::{MOTION, MOVING_F1, RESUME, Recording, STOP, Update, chart, offset};
use std::{fs, path::Path};

impl Recording {
    /// 保留滚动和恢复中最差的一张、静止时最后一张。优先保留发生字形混淆或对比度不足的样本。
    pub(super) fn save_samples(&self, dir: &Path, updates: &[Update], resume_us: Option<u64>) {
        let samples: Vec<_> = updates
            .iter()
            .filter_map(|u| u.quality.map(|score| (u, score)))
            .zip(self.pixels.as_chunks::<{ chart::AREA }>().0.iter())
            .collect();
        let scores: Vec<_> = samples
            .iter()
            .map(|((u, score), _)| (u.at_us, u.source_us, score))
            .collect();
        fs::write(
            dir.join("scores.json"),
            serde_json::to_vec(&scores).unwrap(),
        )
        .unwrap();
        let start = RESUME + resume_us.unwrap_or_default();
        for (name, range) in [
            ("moving", STOP - MOTION..STOP),
            ("resting", STOP..RESUME),
            ("resumed", start..start + MOTION),
        ] {
            let mut window = samples
                .iter()
                .filter(|((u, _), _)| range.contains(&u.at_us));
            let sample = if name == "resting" {
                window.next_back()
            } else {
                window.min_by(|((_, a), _), ((_, b), _)| {
                    a.clear(MOVING_F1)
                        .cmp(&b.clear(MOVING_F1))
                        .then(a.weakest_line_f1.total_cmp(&b.weakest_line_f1))
                })
            };
            if let Some(((update, _), crop)) = sample {
                let mut image = crop.to_vec();
                image.rotate_right(offset(update.source_us) * chart::WIDTH);
                image::save_buffer(
                    dir.join(format!("{name}.png")),
                    &image,
                    chart::WIDTH as u32,
                    chart::HEIGHT as u32,
                    image::ColorType::L8,
                )
                .unwrap();
            }
        }
    }
}
