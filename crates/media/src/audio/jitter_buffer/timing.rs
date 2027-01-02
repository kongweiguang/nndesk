//! 自适应抖动缓冲的 RFC 3550 EWMA 抖动估计、目标延迟调节与流时间轴辅助状态。
//!
//! @author kongweiguang

/// 持续稳定收缩所需的等待窗口（500 ms）。
const STABLE_SHRINK_US: u64 = 500_000;
/// 相邻收缩动作最小间隔（200 ms）。
const SHRINK_INTERVAL_US: u64 = 200_000;

/// 集中封装发送端序号时间轴、到达抖动估计与自适应目标延迟的纯状态机。
pub(super) struct JitterTimingState {
    pub(super) sample_rate: u32,
    pub(super) min_target_frames: usize,
    pub(super) initial_target_frames: usize,
    pub(super) max_target_frames: usize,
    pub(super) target_frames: usize,
    pub(super) frame_duration_us: u64,
    pub(super) anchor_raw_seq: Option<u32>,
    pub(super) anchor_unwrapped: i64,
    pub(super) stream_anchor_seq: i64,
    pub(super) anchor_arrival_us: u64,
    pub(super) anchor_playout_us: u64,
    pub(super) jitter_us: f64,
    last_jitter_arrival_us: Option<u64>,
    last_jitter_seq: Option<i64>,
    min_transit_us: i64,
    peak_transit_us: f64,
    pub(super) last_packet_arrival_us: u64,
    last_instability_us: u64,
    last_shrink_us: u64,
}

impl JitterTimingState {
    /// 构建初始时间轴状态。
    pub(super) fn new(
        sample_rate: u32,
        min_target_frames: usize,
        initial_target_frames: usize,
        max_target_frames: usize,
    ) -> Self {
        Self {
            sample_rate,
            min_target_frames,
            initial_target_frames,
            max_target_frames,
            target_frames: initial_target_frames,
            frame_duration_us: 10_000,
            anchor_raw_seq: None,
            anchor_unwrapped: 0,
            stream_anchor_seq: 0,
            anchor_arrival_us: 0,
            anchor_playout_us: 0,
            jitter_us: 0.0,
            last_jitter_arrival_us: None,
            last_jitter_seq: None,
            min_transit_us: i64::MAX,
            peak_transit_us: 0.0,
            last_packet_arrival_us: 0,
            last_instability_us: 0,
            last_shrink_us: 0,
        }
    }

    /// 重置为指定首包到达时刻的新流时间轴。
    pub(super) fn reset_stream(&mut self, raw_seq: u32, arrival_us: u64) -> i64 {
        let unwrapped = i64::from(raw_seq);
        self.anchor_raw_seq = Some(raw_seq);
        self.anchor_unwrapped = unwrapped;
        self.stream_anchor_seq = unwrapped;
        self.anchor_arrival_us = arrival_us;
        self.target_frames = self.initial_target_frames;
        self.recompute_anchor_playout();
        self.jitter_us = 0.0;
        self.last_jitter_arrival_us = None;
        self.last_jitter_seq = None;
        self.min_transit_us = i64::MAX;
        self.peak_transit_us = 0.0;
        self.last_packet_arrival_us = arrival_us;
        self.last_instability_us = arrival_us;
        self.last_shrink_us = arrival_us;
        self.frame_duration_us = 10_000;
        unwrapped
    }

    /// 依据当前目标延迟重算流锚点起播时间。
    pub(super) fn recompute_anchor_playout(&mut self) {
        if self.anchor_raw_seq.is_some() {
            let target_us =
                (self.target_frames as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate);
            self.anchor_playout_us = self.anchor_arrival_us.saturating_add(target_us);
        }
    }

    /// 计算指定展开序号的播放截止时间戳。
    pub(super) fn packet_deadline_us(&self, seq: i64) -> u64 {
        let delta = seq.saturating_sub(self.stream_anchor_seq).max(0) as u64;
        self.anchor_playout_us
            .saturating_add(delta.saturating_mul(self.frame_duration_us))
    }

    /// 按 RFC 3550 EWMA 到达抖动与峰值延迟自适应扩张/缓慢收缩目标缓冲水位。
    pub(super) fn update_jitter_and_target(
        &mut self,
        unwrapped: i64,
        arrival_us: u64,
        now_us: u64,
    ) {
        let seq_delta = unwrapped.saturating_sub(self.stream_anchor_seq).max(0);
        let transit_us = (arrival_us as i64)
            .saturating_sub(seq_delta.saturating_mul(self.frame_duration_us as i64));
        if self.min_transit_us == i64::MAX || transit_us < self.min_transit_us {
            self.min_transit_us = transit_us;
        }
        let delay_us = (transit_us - self.min_transit_us).max(0) as f64;
        self.peak_transit_us = (self.peak_transit_us - 1_000.0).max(0.0).max(delay_us);
        if let (Some(prev_arr), Some(prev_seq)) =
            (self.last_jitter_arrival_us, self.last_jitter_seq)
            && unwrapped > prev_seq
        {
            let d = (arrival_us.saturating_sub(prev_arr) as f64
                - ((unwrapped - prev_seq) as f64) * (self.frame_duration_us as f64))
                .abs();
            self.jitter_us += (d - self.jitter_us) / 16.0;
        }
        if self.last_jitter_seq.is_none_or(|prev| unwrapped > prev) {
            self.last_jitter_seq = Some(unwrapped);
            self.last_jitter_arrival_us = Some(arrival_us);
        }
        let margin_us = (2.0 * self.jitter_us).max(self.peak_transit_us);
        let margin_frames =
            ((margin_us * f64::from(self.sample_rate)) / 1_000_000.0).ceil() as usize;
        let desired = (self.min_target_frames + margin_frames)
            .clamp(self.min_target_frames, self.max_target_frames);
        let old_target = self.target_frames;
        if desired > self.target_frames {
            self.target_frames = desired;
            self.last_instability_us = now_us;
        } else if self.target_frames > desired
            && now_us.saturating_sub(self.last_instability_us) >= STABLE_SHRINK_US
            && now_us.saturating_sub(self.last_shrink_us) >= SHRINK_INTERVAL_US
        {
            let step = ((self.sample_rate as usize) / 1000).max(1);
            self.target_frames = self.target_frames.saturating_sub(step).max(desired);
            self.last_shrink_us = now_us;
        }
        if self.target_frames != old_target {
            self.recompute_anchor_playout();
        }
    }

    /// 记录一次迟到/欠载/PLC 不稳定事件并即时抬高目标延迟。
    pub(super) fn note_instability(&mut self, now_us: u64, extra_ms: usize) {
        self.last_instability_us = now_us;
        let extra_frames = (self.sample_rate as usize * extra_ms) / 1000;
        let raised = self
            .target_frames
            .saturating_add(extra_frames)
            .min(self.max_target_frames);
        if raised > self.target_frames {
            self.target_frames = raised;
            self.recompute_anchor_playout();
        }
    }
}
