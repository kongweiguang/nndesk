//! 用同一场次、同一段实际交付的画面验收滚屏、停读和恢复。测量只在集成测试内启用。
//! @author kongweiguang

mod chart;
mod checks;
mod evidence;
mod live;

pub(super) use live::{Scene, Trial};

use serde::Serialize;

const MOVING_F1: f64 = 80.0;
const RESTING_F1: f64 = 90.0;
const SECOND: u64 = 1_000_000;
const MOTION: u64 = 6 * SECOND;
const STOP: u64 = 10 * SECOND;
const RESUME: u64 = STOP + 3 * SECOND;

#[derive(Clone, Copy, Serialize)]
enum Profile {
    Office,
    Fast,
}

#[derive(Clone, Copy, Serialize)]
struct TextScore {
    f1: f64,
    weakest_line_f1: f64,
    contrast: f64,
    confused: usize,
}

impl TextScore {
    /// 除了笔画形状，还要有前景对比度，且所有易混字符都比其他候选字更接近原字。
    fn clear(self, min_f1: f64) -> bool {
        self.f1 >= min_f1
            && self.weakest_line_f1 >= min_f1
            && self.contrast >= 100.0
            && self.confused == 0
    }
}

#[derive(Clone, Copy)]
struct Update {
    at_us: u64,
    source_us: u64,
    quality: Option<TextScore>,
}

#[derive(Serialize)]
struct Motion {
    fps: f64,
    slowest_second: usize,
    p95_us: u64,
    longest_us: u64,
    age_p95_us: u64,
    samples: usize,
    missing_half_seconds: usize,
    min_f1: Option<f64>,
    weakest_line_f1: Option<f64>,
    mean_f1: Option<f64>,
    min_contrast: Option<f64>,
    confused: usize,
    legible: bool,
    fluent: bool,
}

impl Motion {
    /// 两项必须独立达标，不允许通过加权令一项掩盖另一项。
    fn passed(&self) -> bool {
        self.fluent && self.legible
    }
}

/// 任何一帧刚滑出窗口时都可能是最慢的一秒。按微秒扫描这些边界，不让整秒切分漏掉低帧段。
fn minimum_in_second(times: &[u64], start: u64) -> usize {
    std::iter::once(start)
        .chain(times.iter().map(|t| t + 1))
        .take_while(|left| left + SECOND <= start + MOTION)
        .map(|left| {
            times.partition_point(|&t| t < left + SECOND) - times.partition_point(|&t| t < left)
        })
        .min()
        .unwrap_or_default()
}

/// 使用最近秩，样本必须非空。避免用插值缩短实际发生过的长间隔。
fn p95(data: &mut [u64]) -> u64 {
    data.sort_unstable();
    data[(data.len() * 95).div_ceil(100) - 1]
}

/// 每个半秒都须有文字样本。按可见时间划窗，只统计严格前进的源画面，计入窗口两端的等待。
fn assess_motion(updates: &[Update], start: u64, profile: Profile) -> Motion {
    let mut times = Vec::new();
    let mut ages = Vec::new();
    let mut scores = Vec::new();
    let mut bins = [false; (MOTION / 500_000) as usize];
    let mut last_source = updates
        .iter()
        .take_while(|u| u.at_us < start)
        .map(|u| u.source_us)
        .max();
    for u in updates
        .iter()
        .filter(|u| (start..start + MOTION).contains(&u.at_us))
    {
        let fresh = last_source.is_none_or(|prev| u.source_us > prev);
        if fresh {
            times.push(u.at_us);
            ages.push(u.at_us.saturating_sub(u.source_us));
            last_source = Some(u.source_us);
        }
        if let Some(score) = u.quality {
            bins[((u.at_us - start) / 500_000) as usize] |= fresh;
            scores.push(score);
        }
    }
    let ordered = times.is_sorted();
    let slowest_second = if ordered {
        minimum_in_second(&times, start)
    } else {
        0
    };
    let mut gaps: Vec<_> = std::iter::once(start)
        .chain(times.iter().copied())
        .zip(times.iter().copied().chain([start + MOTION]))
        .map(|(a, b)| b.saturating_sub(a))
        .collect();
    let p95_us = p95(&mut gaps);
    let longest_us = *gaps.last().expect("至少包含整个窗口的等待");
    let age_p95_us = if ages.is_empty() {
        MOTION
    } else {
        p95(&mut ages)
    };
    let fps = times.len() as f64 * SECOND as f64 / MOTION as f64;
    // 办公档目标 30 fps，预留 5% 计时与调度余量。高带宽沿用 45～60 fps 的目标。
    let (required, gap_limit) = match profile {
        Profile::Office => (28.5, 50_000),
        Profile::Fast => (45.0, 33_334),
    };
    let fluent = fps >= required
        && slowest_second >= 20
        && p95_us <= gap_limit
        && longest_us < 100_000
        && age_p95_us <= 150_000;
    let missing_half_seconds = bins.iter().filter(|&&hit| !hit).count();
    let legible = missing_half_seconds == 0 && scores.iter().all(|s| s.clear(MOVING_F1));
    Motion {
        fps,
        slowest_second,
        p95_us,
        longest_us,
        age_p95_us,
        samples: scores.len(),
        missing_half_seconds,
        min_f1: scores.iter().map(|s| s.f1).reduce(f64::min),
        weakest_line_f1: scores.iter().map(|s| s.weakest_line_f1).reduce(f64::min),
        mean_f1: (!scores.is_empty())
            .then(|| scores.iter().map(|s| s.f1).sum::<f64>() / scores.len() as f64),
        min_contrast: scores.iter().map(|s| s.contrast).reduce(f64::min),
        confused: scores.iter().map(|s| s.confused).sum(),
        legible,
        fluent,
    }
}

#[derive(Serialize)]
struct Idle {
    legible: bool,
    stable_us: Option<u64>,
    last: Option<TextScore>,
}

/// 停下时必须收到新位置的清楚画面。保留这张图即可，静止期不使用帧率下限。
fn assess_idle(updates: &[Update]) -> Idle {
    let mut stable_us = None;
    let mut last = None;
    for u in updates.iter().filter(|u| (STOP..RESUME).contains(&u.at_us)) {
        last = if u.source_us >= STOP { u.quality } else { None };
        if last.is_some_and(|q| q.clear(RESTING_F1)) {
            stable_us.get_or_insert(u.at_us - STOP);
        } else {
            stable_us = None;
        }
    }
    Idle {
        legible: stable_us.is_some_and(|us| us <= 500_000),
        stable_us,
        last,
    }
}

#[derive(Serialize)]
struct Report {
    profile: Profile,
    moving: Motion,
    resting: Idle,
    resume_us: Option<u64>,
    prompt: bool,
    resumed: Motion,
    passed: bool,
}

/// 按源端的滚动计划划分阶段。恢复从第一张新图开始，首图前的等待单独验收，不能跳过不利区间。
fn assess(updates: &[Update], profile: Profile) -> Report {
    let moving = assess_motion(updates, STOP - MOTION, profile);
    let resting = assess_idle(updates);
    let resumed_at = updates.iter().position(|u| u.source_us >= RESUME);
    let after = &updates[resumed_at.unwrap_or(updates.len())..];
    let first = after.first().map(|u| u.at_us);
    let resume_us = first.and_then(|at| at.checked_sub(RESUME));
    let resumed = assess_motion(after, first.unwrap_or(RESUME), profile);
    let prompt = resume_us.is_some_and(|us| us <= 150_000);
    let passed = moving.passed() && resting.legible && resumed.passed() && prompt;
    Report {
        profile,
        moving,
        resting,
        resume_us,
        prompt,
        resumed,
        passed,
    }
}

/// 两个控制端都用同一台机器的时钟。只允许本地测试；跨机单向延迟需要另外校时。
#[derive(serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Seen {
    at_us: u64,
    source_us: u64,
    direct: bool,
    sampled: bool,
}

#[derive(Default)]
pub(super) struct Recording {
    frames: Vec<Seen>,
    pixels: Vec<u8>,
}

/// 停读期间最后一张图的偏移始终为零，其他时刻每秒滚动两页。
fn offset(elapsed: u64) -> usize {
    if (STOP..RESUME).contains(&elapsed) {
        0
    } else {
        ((elapsed % SECOND) * 448 / SECOND) as usize % chart::HEIGHT
    }
}

impl Recording {
    /// 使用画面自身携带的采集时刻匹配源图。不能按接收时间估算偏移，也不允许漏读采样数据。
    fn align(
        &self,
        origin: u64,
        sources: &[u64],
        direct: bool,
    ) -> Result<Vec<Update>, &'static str> {
        if !sources.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err("源画面时间未严格前进");
        }
        let samples = self.frames.iter().filter(|f| f.sampled).count();
        if samples == 0 {
            return Err("没有文字取样");
        }
        if self.pixels.len() != samples * chart::AREA {
            return Err("时间线和文字采样数量不符");
        }
        let mut crops = self.pixels.as_chunks::<{ chart::AREA }>().0.iter();
        let mut updates = Vec::with_capacity(self.frames.len());
        let mut last = origin;
        for frame in &self.frames {
            if frame.at_us < last || frame.at_us < frame.source_us || frame.source_us < origin {
                return Err("显示时间或采集时间无效");
            }
            // host_runner::reencode_cached_frame 会为静帧细化和保活刷新时间戳。
            // 只允许在已提交停读画面后、恢复运动前，将其还原到同一张静帧。
            let source = match sources.binary_search(&frame.source_us) {
                Ok(i) => sources[i],
                Err(i)
                    if i > 0
                        && sources[i - 1] >= origin + STOP
                        && frame.source_us < origin + RESUME =>
                {
                    sources[i - 1]
                }
                Err(_) => return Err("未找到对应的合成源画面"),
            };
            last = frame.at_us;
            let at_us = frame.at_us - origin;
            if at_us >= STOP - MOTION && frame.direct != direct {
                return Err("实测路径与预期不符");
            }
            let source_us = source - origin;
            if (STOP..RESUME).contains(&source_us) && !frame.sampled {
                return Err("停读时有未经取样的画面");
            }
            let quality = frame.sampled.then(|| {
                let crop = crops.next().expect("已核对采样数");
                chart::score(crop, offset(source_us))
            });
            updates.push(Update {
                at_us,
                source_us,
                quality,
            });
        }
        Ok(updates)
    }
}
