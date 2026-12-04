//! 跨回调相位连续的有状态线性重采样与声道混音器（`StatefulResampler`）。
//!
//! 根因设计说明：
//! 旧版无状态 `resample_and_remix_f32` 在每次 5~10ms 回调内独立对 `dst_frames` 取整重算步长，
//! 且末尾采用 `.min(src_frames - 1)` 截断并在下次回调清零相位，导致 `44.1kHz -> 48kHz`
//! 每秒约 100 次回调边界产生周期性相位跳变（100Hz 谐波底噪）。
//! 本模块通过 `f64` 精确比率步长、跨块保留小数相位余数与上一块末帧历史样本，使任意切块序列的输出
//! 与整段连续重采样保持数学等价。
//!
//! @author kongweiguang

/// 跨回调有状态线性重采样与声道混音器。
#[derive(Clone, Debug)]
pub struct StatefulResampler {
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    /// 精确源/目标采样率步长 `src_rate / dst_rate`，恒定不随回调块大小抖动。
    step: f64,
    /// 下一个待输出目标帧在当前输入块局部坐标系中的浮点源帧位置；
    /// 当 `has_prev == true` 时允许处于 `(-1.0, 0.0)`，表示在 `prev_frame` 与本块第 0 帧之间插值。
    local_pos: f64,
    /// 上一次回调块最后一帧已按 `dst_channels` 混音的样本（对应当前块局部坐标 `-1`）。
    prev_frame: Vec<f32>,
    has_prev: bool,
}

impl StatefulResampler {
    /// 创建指定源格式到目标格式的有状态重采样器。
    pub fn new(src_rate: u32, src_channels: usize, dst_rate: u32, dst_channels: usize) -> Self {
        let safe_src_rate = src_rate.max(1);
        let safe_dst_rate = dst_rate.max(1);
        let safe_dst_ch = dst_channels.max(1);
        Self {
            src_rate,
            src_channels,
            dst_rate,
            dst_channels,
            step: f64::from(safe_src_rate) / f64::from(safe_dst_rate),
            local_pos: 0.0,
            prev_frame: vec![0.0; safe_dst_ch],
            has_prev: false,
        }
    }

    /// 返回当前配置的源采样率与声道数。
    pub const fn source_format(&self) -> (u32, usize) {
        (self.src_rate, self.src_channels)
    }

    /// 返回当前配置的目标采样率与声道数。
    pub const fn target_format(&self) -> (u32, usize) {
        (self.dst_rate, self.dst_channels)
    }

    /// 当设备采样率或声道数在热重绑后发生变化时原地更新配置并重置历史状态；格式未变时保留连续相位。
    pub fn ensure_format(
        &mut self,
        src_rate: u32,
        src_channels: usize,
        dst_rate: u32,
        dst_channels: usize,
    ) {
        if self.src_rate != src_rate
            || self.src_channels != src_channels
            || self.dst_rate != dst_rate
            || self.dst_channels != dst_channels
        {
            *self = Self::new(src_rate, src_channels, dst_rate, dst_channels);
        }
    }

    /// 清空历史末尾样本与相位累加器（用于流中断重连或显式 flush）。
    pub fn reset(&mut self) {
        self.local_pos = 0.0;
        self.prev_frame.fill(0.0);
        self.has_prev = false;
    }

    /// 处理一批交错 `f32` 输入样本，将重采样与混音结果写入 `out`（先清空 `out`），并更新跨块连续状态。
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if input.is_empty()
            || self.src_channels == 0
            || self.dst_channels == 0
            || self.src_rate == 0
            || self.dst_rate == 0
        {
            return;
        }
        let src_frames = input.len() / self.src_channels;
        if src_frames == 0 {
            return;
        }

        // 同采样率快路径：无需插值，零相位损耗直通或纯声道混音。
        if self.src_rate == self.dst_rate {
            if self.src_channels == self.dst_channels {
                out.extend_from_slice(&input[..src_frames * self.src_channels]);
            } else {
                out.reserve(src_frames * self.dst_channels);
                for frame_idx in 0..src_frames {
                    for ch in 0..self.dst_channels {
                        out.push(remix_channel_sample(
                            input,
                            frame_idx,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        ));
                    }
                }
            }
            let last = src_frames - 1;
            for ch in 0..self.dst_channels {
                self.prev_frame[ch] =
                    remix_channel_sample(input, last, self.src_channels, self.dst_channels, ch);
            }
            self.local_pos = 0.0;
            self.has_prev = true;
            return;
        }

        let estimated_out_frames =
            ((src_frames as f64 / self.step).ceil() as usize).saturating_add(2);
        out.reserve(estimated_out_frames * self.dst_channels);

        if !self.has_prev {
            self.local_pos = 0.0;
        }

        let max_valid_pos = (src_frames - 1) as f64;
        let mut pos = self.local_pos;

        while pos <= max_valid_pos {
            if pos < 0.0 {
                // 跨回调边界插值：左端点为上一块末帧 `prev_frame`（坐标 -1.0），右端点为本块第 0 帧（坐标 0.0）。
                let frac = (pos + 1.0).clamp(0.0, 1.0) as f32;
                for ch in 0..self.dst_channels {
                    let s0 = self.prev_frame[ch];
                    let s1 =
                        remix_channel_sample(input, 0, self.src_channels, self.dst_channels, ch);
                    out.push(s0 + (s1 - s0) * frac);
                }
            } else {
                let idx0 = pos.floor() as usize;
                if idx0 >= src_frames - 1 {
                    for ch in 0..self.dst_channels {
                        out.push(remix_channel_sample(
                            input,
                            src_frames - 1,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        ));
                    }
                } else {
                    let idx1 = idx0 + 1;
                    let frac = (pos - (idx0 as f64)) as f32;
                    for ch in 0..self.dst_channels {
                        let s0 = remix_channel_sample(
                            input,
                            idx0,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        );
                        let s1 = remix_channel_sample(
                            input,
                            idx1,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        );
                        out.push(s0 + (s1 - s0) * frac);
                    }
                }
            }
            pos += self.step;
        }

        // 记录本块末帧并平移局部坐标至下一块坐标系（`pos - src_frames` 落在 `(-1.0, step)`）。
        let last_frame = src_frames - 1;
        for ch in 0..self.dst_channels {
            self.prev_frame[ch] =
                remix_channel_sample(input, last_frame, self.src_channels, self.dst_channels, ch);
        }
        self.local_pos = pos - (src_frames as f64);
        self.has_prev = true;
    }
}

/// 单次完整缓冲区的重采样与声道混音辅助函数（供离线帧转换与单块兼容测试调用；流式回调请使用 `StatefulResampler`）。
///
/// 约束说明：使用精确浮点比率并在首尾边界保持定长比例，保证单块 10ms `44.1kHz -> 48kHz` 转换产出精确 `480` 帧。
pub fn resample_and_remix_f32(
    input: &[f32],
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || src_channels == 0 || dst_channels == 0 || src_rate == 0 || dst_rate == 0
    {
        return;
    }
    let src_frames = input.len() / src_channels;
    if src_frames == 0 {
        return;
    }
    if src_rate == dst_rate && src_channels == dst_channels {
        out.extend_from_slice(&input[..src_frames * src_channels]);
        return;
    }

    let dst_frames =
        ((src_frames as u64 * u64::from(dst_rate)) / u64::from(src_rate)).max(1) as usize;
    out.reserve(dst_frames * dst_channels);
    let step = f64::from(src_rate) / f64::from(dst_rate);

    for df in 0..dst_frames {
        let pos = (df as f64) * step;
        let idx0 = (pos.floor() as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = (pos - (idx0 as f64)).clamp(0.0, 1.0) as f32;

        for ch in 0..dst_channels {
            let s0 = remix_channel_sample(input, idx0, src_channels, dst_channels, ch);
            let s1 = remix_channel_sample(input, idx1, src_channels, dst_channels, ch);
            out.push(s0 + (s1 - s0) * frac);
        }
    }
}

/// 按源声道与目标声道拓扑提取或混音单个样本：
/// - 单声道转多声道：复制到各声道；
/// - 双/多声道转单声道（如立体声麦克风下混至单声道 Opus/AEC3）：对前两声道做等权均值，防止单边拾音丢失；
/// - 多声道转双声道：保留前两主声道。
#[inline]
pub(crate) fn remix_channel_sample(
    input: &[f32],
    frame: usize,
    src_channels: usize,
    dst_channels: usize,
    dst_ch: usize,
) -> f32 {
    let base = frame * src_channels;
    if src_channels == 1 {
        input[base]
    } else if dst_channels == 1 {
        // 多声道下混单声道：对左右主声道求均值，避免仅左/仅右声道输入的声卡出现无声故障。
        0.5 * (input[base] + input[base + 1])
    } else if dst_ch < src_channels {
        input[base + dst_ch]
    } else {
        input[base]
    }
}
