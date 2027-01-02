//! 自适应抗抖动缓冲公开类型、解码策略 Trait 与内联流重启探针定义。
//!
//! @author kongweiguang

use nndesk_session_core::AppError;

use super::super::opus_codec::MAX_OPUS_PACKET_BYTES;

/// 默认起播预缓冲/最小延迟基准（20 ms）。
pub const DEFAULT_PREBUFFER_MS: usize = 20;
/// 默认最高允许缓冲水位（60 ms，保留兼容常量）。
pub const DEFAULT_MAX_BUFFER_MS: usize = 60;
/// 默认超限裁剪回落目标水位（35 ms，保留兼容常量）。
pub const DEFAULT_TRIM_TARGET_MS: usize = 35;
/// 自适应初始目标延迟（40 ms，覆盖 30ms 突发到达与声卡回调抖动）。
pub const DEFAULT_INITIAL_TARGET_MS: usize = 40;
/// 自适应最大目标延迟（150 ms）。
pub const DEFAULT_MAX_TARGET_MS: usize = 150;
/// 自适应最小目标延迟基准（20 ms，再叠加硬件回调量子余量）。
pub const DEFAULT_MIN_TARGET_MS: usize = 20;
/// 强制防爆音线性交叉淡入淡出窗口时长（5 ms = 48kHz 下严格 240 samples/ch）。
pub const DECLICK_CROSSFADE_MS: usize = 5;
/// 突发空窗期最多连续生成的 PLC 帧数（3 × 10ms = 30ms）。
pub const MAX_CONSECUTIVE_PLC: usize = 3;

/// 供 `AdaptiveJitterBuffer` 驱动的音频帧解码策略接口（支持真 Opus FEC/PLC 及测试解码器）。
pub trait JitterPacketDecoder {
    /// 在修改序号、到达锚点或播放时间轴之前校验线缆 `frame_ms` 与载荷实际时长一致。
    fn validate_packet_duration(&self, _payload: &[u8], _frame_ms: u8) -> Result<(), AppError> {
        Ok(())
    }

    /// 解码正常到达的一包载荷，将交错 `f32` 样本写入 `out`。
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError>;

    /// 尝试使用紧邻下一包携带的带内 FEC 信息恢复当前丢失包。
    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError>;

    /// 调用解码器原生丢包隐藏（PLC）合成平滑过渡波形写入 `out`。
    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError>;

    /// 重置解码器历史状态。
    fn reset(&mut self) {}
}

/// 待确认的流重启候选包（内联缓冲避免短回跳触发堆分配）。
pub(super) struct RestartProbe {
    pub(super) raw_seq: u32,
    pub(super) frame_ms: u8,
    inline_len: usize,
    inline_data: [u8; MAX_OPUS_PACKET_BYTES],
    overflow: Option<Vec<u8>>,
    pub(super) arrival_us: u64,
    pub(super) allow_legacy_confirmation: bool,
}

impl RestartProbe {
    /// 构造重启候选包，常规 Opus 包零分配拷入内联数组。
    pub(super) fn new(
        raw_seq: u32,
        frame_ms: u8,
        payload: &[u8],
        arrival_us: u64,
        allow_legacy_confirmation: bool,
    ) -> Self {
        let mut inline_data = [0u8; MAX_OPUS_PACKET_BYTES];
        let (inline_len, overflow) = if payload.len() <= MAX_OPUS_PACKET_BYTES {
            inline_data[..payload.len()].copy_from_slice(payload);
            (payload.len(), None)
        } else {
            (0, Some(payload.to_vec()))
        };
        Self {
            raw_seq,
            frame_ms,
            inline_len,
            inline_data,
            overflow,
            arrival_us,
            allow_legacy_confirmation,
        }
    }

    /// 返回候选载荷视图。
    pub(super) fn payload(&self) -> &[u8] {
        match &self.overflow {
            Some(v) => v.as_slice(),
            None => &self.inline_data[..self.inline_len],
        }
    }
}

/// 抖动缓冲运行统计指标（供诊断日志、原子发布与确定性测试断言）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JitterBufferStats {
    pub received_packets: u64,
    pub reordered_packets: u64,
    pub late_dropped_packets: u64,
    pub fec_recovered_frames: u64,
    pub plc_concealed_frames: u64,
    pub underrun_events: u64,
    pub overrun_trim_events: u64,
    pub sequence_resets: u64,
    pub sustained_underrun_events: u64,
    pub decode_errors: u64,
}
