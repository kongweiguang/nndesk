//! macOS VideoToolbox 编解码跨平台纯策略模块（无平台 `cfg` 门控，可在三端全量单测）：
//! 封装低延迟速率控制启用矩阵（仅 H.264 且 `<= 2560x1600`，彻底消除 Apple Silicon 4K HEVC ~24ms 瓶颈）、
//! H.264 Level 5.2 宏块率帧率封顶、`0.5s` 窗口 `1.35x` 突发余量 `DataRateLimits`、
//! SDR BT.709 / HDR10 BT.2020-PQ VUI 色彩映射、`-12903` 休眠恢复状态机，并重导出 144Hz 抽帧、JIT 与光标缩放纯函数。
//!
//! @author kongweiguang

#[path = "mac_vt_pacing.rs"]
mod mac_vt_pacing;

use std::time::{Duration, Instant};

use nndesk_domain::{ColorDepth, VideoCodecKind};

pub use mac_vt_pacing::{
    FRACTIONAL_PACER_JITTER_TOLERANCE_US, FractionalFramePacer, JitEncodeScheduler,
    JitSubmitDecision, METAL_AREA_SCALE_MAX_GRID_TAPS, MacZeroCopySubmitAction, VT_JIT_MAX_HOLD_US,
    VT_JIT_SECOND_FRAME_LEAD_US, VT_SVC_SAMPLE_MAX_US, compute_metal_area_grid_taps,
    decide_mac_zero_copy_submit, needs_fractional_capture_pacing, resolve_downscale_dimensions,
    resolve_effective_frame_dimensions, scale_cursor_info_for_frame, scale_cursor_position,
    should_use_metal_area_downscaler,
};

/// H.264 Level 5.2 规范最大宏块处理速率（ITU-T H.264 Table A-1 `MaxMBPS`）。
pub const H264_LEVEL_5_2_MAX_MBPS: u64 = 2_073_600;

/// 允许开启 VideoToolbox `EnableLowLatencyRateControl` 的最大像素总数（`2560 * 1600 = 4,096,000`）。
pub const VT_LOW_LATENCY_MAX_PIXELS: u64 = 2560 * 1600;

/// 标准实时模式下 `kVTCompressionPropertyKey_DataRateLimits` 的滑动时间窗口（`0.5` 秒）。
pub const VT_DATA_RATE_WINDOW_SECONDS: f64 = 0.5;

/// 标准实时模式下 `DataRateLimits` 相对平均码率的突发倍率百分数（`135%` = `1.35x`）。
pub const VT_DATA_RATE_BURST_PERCENT: i64 = 135;

/// macOS 休眠/唤醒或 GPU 重置时 VideoToolbox 返回的会话失效错误码（`kVTInvalidSessionErr`）。
pub const VT_INVALID_SESSION_ERR: i32 = -12903;

/// VideoToolbox 的 kVTPropertyNotSupportedErr。不支持读取属性与属性明确返回 false 含义不同。
pub const VT_PROPERTY_NOT_SUPPORTED_ERR: i32 = -12900;

/// 只有强制硬编创建成功且准备完成的会话，才能在系统不支持查询时依赖创建契约。
/// EnableHardware 只是偏好，显式 false、空值、其他错误和准备失败均不得宣称硬编。
pub fn vt_session_uses_hardware(
    required: bool,
    prepared: bool,
    property_status: i32,
    reported: Option<bool>,
) -> bool {
    prepared
        && match (property_status, reported) {
            (0, Some(active)) => active,
            (VT_PROPERTY_NOT_SUPPORTED_ERR, None) => required,
            _ => false,
        }
}

/// 解码异常时向上游请求 IDR 的最小节流间隔，避免丢包抖动期引发 IDR 风暴。
pub const VT_IDR_THROTTLE_WINDOW: Duration = Duration::from_millis(250);

/// 连续解码失败达到该阈值后强制重建 `VTDecompressionSession`。
pub const VT_RECREATE_ERROR_THRESHOLD: u32 = 3;

/// 决定是否尝试开启 VideoToolbox `EnableLowLatencyRateControl`：
///
/// 根因修复（Apple Silicon 4K HEVC 提速 2.4x）：
/// - Apple Silicon 上对 HEVC（或 `> 2560x1600` 的 4K H.264）开启 `EnableLowLatencyRateControl` 会退化到单帧 ~24ms；
/// - 改为**仅对 H.264 且正有效像素总数 `width * height <= 2560 * 1600`** 开启低延迟速率控制；
/// - HEVC 全分辨率改走标准实时异步流水（`RealTime = true`、`AllowFrameReordering = false`、
///   `PrioritizeEncodingSpeedOverQuality = true`、`"ThroughputMode" = 5`），4K HEVC 单帧耗时直降至 ~10ms。
pub const fn should_try_low_latency(codec: VideoCodecKind, width: u32, height: u32) -> bool {
    if !matches!(codec, VideoCodecKind::H264) || width == 0 || height == 0 {
        return false;
    }
    let pixels = (width as u64).saturating_mul(height as u64);
    pixels <= VT_LOW_LATENCY_MAX_PIXELS
}

/// 判断在 `VTCompressionSessionEncodeFrame` 提交后是否需要立即调用 `VTCompressionSessionCompleteFrames` 逐帧冲刷：
/// - H.264 在未启用 `EnableLowLatencyRateControl`（如 4K H.264 或低延迟创建回退）时，需逐帧 Complete 消除内部 ~3 帧滞留；
/// - HEVC 在 `RealTime + AllowFrameReordering = false` 下天然无 3 帧缓冲，保持异步流水（`in_flight <= 2`）以发挥最高吞吐。
pub const fn should_flush_each_frame(codec: VideoCodecKind, low_latency_active: bool) -> bool {
    !low_latency_active && matches!(codec, VideoCodecKind::H264)
}

/// 按 H.264 Level 5.2 最大宏块速率（`MaxMBPS = 2_073_600`）对 `ExpectedFrameRate` 封顶：
/// 避免 4K120 / 5K60 场景下向 VideoToolbox 传入超出 Level 5.2 上限的帧率导致会话拒配或掉帧；
/// HEVC 及非法尺寸（宽或高为 0）保持原始目标帧率不变。
pub const fn cap_expected_fps(codec: VideoCodecKind, width: u32, height: u32, fps: u16) -> u16 {
    if !matches!(codec, VideoCodecKind::H264) || width == 0 || height == 0 || fps == 0 {
        return fps;
    }
    let mb_w = (width as u64).div_ceil(16);
    let mb_h = (height as u64).div_ceil(16);
    let mb_per_frame = mb_w.saturating_mul(mb_h);
    if mb_per_frame == 0 {
        return fps;
    }
    let level_limit = H264_LEVEL_5_2_MAX_MBPS / mb_per_frame;
    let clamped_limit = if level_limit == 0 {
        1
    } else if level_limit > u16::MAX as u64 {
        u16::MAX
    } else {
        level_limit as u16
    };
    if fps < clamped_limit {
        fps
    } else {
        clamped_limit
    }
}

/// 判断是否应为编码会话配置滑动字节窗口 `kVTCompressionPropertyKey_DataRateLimits`：
/// 低延迟模式下禁用 `DataRateLimits`；标准实时模式下启用 `0.5s` 窗口 `1.35x` 突发上限抑制单帧尖峰同时杜绝滚屏丢帧。
pub const fn should_apply_data_rate_limits(low_latency: bool) -> bool {
    !low_latency
}

/// VideoToolbox `DataRateLimits` 二元参数 `[window_bytes, window_seconds]`。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VtDataRateLimit {
    /// 窗口期内允许输出的最大字节数（至少为 `1`）。
    pub window_bytes: i64,
    /// 滑动统计时间窗口秒数（标准配置为 `0.5` 秒）。
    pub window_seconds: f64,
}

/// 计算 `0.5s` 窗口、`1.35x` 突发余量的 `DataRateLimits` 参数：
///
/// 根因修复：旧实现采用 `1.0s / 1.0x` 零突发余量硬上限，导致高纹理代码滚动或突变帧触顶即被 VT 丢弃并报
/// `kVTEncodeInfo_FrameDropped`；升级为 `0.5s` 窗口 `1.35x`（`kbps * 1000 * 135 / 1600` 字节）后，
/// 既给局部突发留出 35% 瞬时裕度根除误丢帧，又在半秒尺度收紧单帧 IDR 洪峰。
pub const fn compute_data_rate_limit(bitrate_kbps: u32) -> VtDataRateLimit {
    let window_bytes = ((bitrate_kbps as i64) * 1000 * VT_DATA_RATE_BURST_PERCENT) / 1600;
    VtDataRateLimit {
        window_bytes: if window_bytes <= 0 { 1 } else { window_bytes },
        window_seconds: VT_DATA_RATE_WINDOW_SECONDS,
    }
}

/// 返回含 `1.35x` 突发余量的等效每秒字节上限（与 `compute_data_rate_limit` 的 `0.5s` 窗口速率严格一致，至少为 `1`）。
pub const fn data_rate_limit_bytes_per_sec(bitrate_kbps: u32) -> i64 {
    let bps = ((bitrate_kbps as i64) * 1000 * VT_DATA_RATE_BURST_PERCENT) / 800;
    if bps <= 0 { 1 } else { bps }
}

/// 同一硬编会话内大幅降码率后，仅在驱动报告跳帧时缩短限速窗口，保留现有参考帧。
/// 观察期按送编帧数推进。重建会话后时间戳可以连续，旧限速历史不能继承。
#[derive(Debug, Default)]
pub struct VtRateWindow {
    last_submitted_fps: Option<u16>,
    remaining_us: u32,
    shortened: bool,
}

impl VtRateWindow {
    const WINDOW_US: u32 = (VT_DATA_RATE_WINDOW_SECONDS * 1_000_000.0) as u32;
    // 4K60 密集滚屏实测，约 7 帧的窗口兼顾参考帧大小与连续跳帧时长。
    const TRANSITION_US: u32 = 115_000;

    /// 仅当第一帧就必须整屏刷新时才考虑预建会话，后续刷新沿用现有参考链。
    pub fn is_first_frame_after_cut(&self) -> bool {
        self.remaining_us == Self::WINDOW_US
    }

    /// 仅对启用 DataRateLimits 的会话调用。有效码率至少减半才开始观察，普通探测不重置计时。
    /// 观察期用帧数估算，切换帧率时不能沿用旧节奏。此时保留常规预算，避免恢复窗口时再次跳帧。
    /// 初始化或软件回退传入 None。大幅升档也立即解除保护。
    pub fn reconfigure(
        &mut self,
        codec: VideoCodecKind,
        previous: Option<u32>,
        target: u32,
        fps: u16,
    ) -> VtDataRateLimit {
        use super::clamp_encoder_bitrate_kbps;

        let target = clamp_encoder_bitrate_kbps(target);
        let previous = previous.map(clamp_encoder_bitrate_kbps);
        if self.last_submitted_fps != Some(fps.max(1))
            || codec != VideoCodecKind::Hevc
            || previous.is_none_or(|p| target >= p.saturating_mul(2))
        {
            self.remaining_us = 0;
            self.shortened = false;
        } else if previous.is_some_and(|p| target <= p / 2) {
            self.remaining_us = Self::WINDOW_US;
            self.shortened = false;
        }
        if self.shortened {
            Self::short_limit(target)
        } else {
            compute_data_rate_limit(target)
        }
    }

    /// 只对本次降档后提交的帧响应一次。没有跳帧就不改变窗口或额外写入任何 VT 属性。
    pub fn after_drop(&mut self, kbps: u32) -> Option<VtDataRateLimit> {
        if self.remaining_us == 0 || self.is_first_frame_after_cut() || self.shortened {
            return None;
        }
        self.shortened = true;
        Some(Self::short_limit(super::clamp_encoder_bitrate_kbps(kbps)))
    }

    /// 同比例缩小时间和字节数，保留原来每秒 1.35 倍的突发预算。
    fn short_limit(kbps: u32) -> VtDataRateLimit {
        let normal = compute_data_rate_limit(kbps);
        VtDataRateLimit {
            window_bytes: (normal.window_bytes * i64::from(Self::TRANSITION_US)
                / i64::from(Self::WINDOW_US))
            .max(1),
            window_seconds: f64::from(Self::TRANSITION_US) / 1_000_000.0,
        }
    }

    /// 每个已获准提交的帧只调用一次。仅在确实缩短过窗口时通知调用方按最新码率恢复。
    pub fn restore_before_frame(&mut self, fps: u16) -> bool {
        self.last_submitted_fps = Some(fps.max(1));
        if self.remaining_us == 0 {
            return std::mem::take(&mut self.shortened);
        }
        let frame_us = 1_000_000u32.div_ceil(u32::from(fps.max(1)));
        self.remaining_us = self.remaining_us.saturating_sub(frame_us);
        false
    }
}

/// VideoToolbox VUI 色域基色枚举（对应 `kCVImageBufferColorPrimaries_*`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VtColorPrimaries {
    ItuR709,
    SmpteC,
    ItuR2020,
}

/// VideoToolbox VUI 传递函数枚举（对应 `kCVImageBufferTransferFunction_*`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VtTransferFunction {
    ItuR709,
    SmpteSt2084Pq,
}

/// VideoToolbox VUI YCbCr 转换矩阵枚举（对应 `kCVImageBufferYCbCrMatrix_*`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VtYCbCrMatrix {
    ItuR709,
    ItuR601,
    ItuR2020,
}

/// 编码器写入比特流 VUI 的完整色彩配置三元组。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VtColorimetry {
    pub primaries: VtColorPrimaries,
    pub transfer: VtTransferFunction,
    pub matrix: VtYCbCrMatrix,
    pub is_hdr10: bool,
}

impl VtColorimetry {
    /// 标准桌面 SDR BT.709 配置（Rec.709 基色 / 传递函数 / 矩阵）。
    pub const fn sdr_bt709() -> Self {
        Self {
            primaries: VtColorPrimaries::ItuR709,
            transfer: VtTransferFunction::ItuR709,
            matrix: VtYCbCrMatrix::ItuR709,
            is_hdr10: false,
        }
    }

    /// 10-bit HDR10 BT.2020-PQ 配置（Rec.2020 基色与矩阵 + SMPTE ST.2084 PQ）。
    pub const fn hdr10_bt2020_pq() -> Self {
        Self {
            primaries: VtColorPrimaries::ItuR2020,
            transfer: VtTransferFunction::SmpteSt2084Pq,
            matrix: VtYCbCrMatrix::ItuR2020,
            is_hdr10: true,
        }
    }

    /// 兼容传统 BT.601 SDR 配置。
    pub const fn sdr_bt601() -> Self {
        Self {
            primaries: VtColorPrimaries::SmpteC,
            transfer: VtTransferFunction::ItuR709,
            matrix: VtYCbCrMatrix::ItuR601,
            is_hdr10: false,
        }
    }

    /// 广色域 BT.2020 SDR 配置（BT.2020 基色与矩阵 + BT.709 伽马传递）。
    pub const fn sdr_bt2020() -> Self {
        Self {
            primaries: VtColorPrimaries::ItuR2020,
            transfer: VtTransferFunction::ItuR709,
            matrix: VtYCbCrMatrix::ItuR2020,
            is_hdr10: false,
        }
    }
}

/// 按编码标准与色深选择 VideoToolbox VUI 色彩配置：
/// 仅 HEVC 10-bit 输出 HDR10 BT.2020-PQ（H.264 在 VideoToolbox 不支持 10-bit），其余统一使用 SDR BT.709。
pub const fn select_vt_colorimetry(
    codec: VideoCodecKind,
    color_depth: ColorDepth,
) -> VtColorimetry {
    match (codec, color_depth) {
        (VideoCodecKind::Hevc, ColorDepth::Bit10) => VtColorimetry::hdr10_bt2020_pq(),
        _ => VtColorimetry::sdr_bt709(),
    }
}

/// 解码异常恢复动作指令，供 `MacVtDecoder` 执行会话重建与关键帧请求。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VtDecodeRecoveryAction {
    /// 是否必须立即销毁并重建 `VTDecompressionSession`（命中 `-12903` 或连续错误超阈值）。
    pub should_recreate_session: bool,
    /// 本次是否通过了 250ms 节流窗口，可以向上游发送新的 IDR 请求。
    pub should_request_idr: bool,
}

/// 解码端 `kVTInvalidSessionErr (-12903)` 休眠恢复、连续错误重建与 250ms IDR 节流状态机。
#[derive(Clone, Debug)]
pub struct VtDecodeRecoveryState {
    awaiting_idr: bool,
    consecutive_errors: u32,
    last_idr_request: Option<Instant>,
    idr_throttle: Duration,
    recreate_threshold: u32,
    session_recreate_count: u64,
}

impl Default for VtDecodeRecoveryState {
    fn default() -> Self {
        Self::new()
    }
}

impl VtDecodeRecoveryState {
    /// 使用默认生产参数（250ms IDR 节流、连续 3 次解码失败触发重建）创建状态机。
    pub fn new() -> Self {
        Self::with_policy(VT_IDR_THROTTLE_WINDOW, VT_RECREATE_ERROR_THRESHOLD)
    }

    /// 按自定义节流窗口与重建阈值创建状态机（便于确定性边界单测）。
    pub fn with_policy(idr_throttle: Duration, recreate_threshold: u32) -> Self {
        Self {
            awaiting_idr: false,
            consecutive_errors: 0,
            last_idr_request: None,
            idr_throttle,
            recreate_threshold: recreate_threshold.max(1),
            session_recreate_count: 0,
        }
    }

    /// 返回当前是否正在丢弃非关键帧并等待下一个 IDR 恢复。
    pub fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// 返回当前连续解码错误计数。
    pub fn consecutive_errors(&self) -> u32 {
        self.consecutive_errors
    }

    /// 返回自创建/重置以来累计触发的会话重建次数。
    pub fn session_recreate_count(&self) -> u64 {
        self.session_recreate_count
    }

    /// 在 250ms 节流窗口控制下决定本次是否允许发送 IDR 请求。
    pub fn try_request_idr(&mut self, now: Instant) -> bool {
        let allowed = match self.last_idr_request {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= self.idr_throttle,
        };
        if allowed {
            self.last_idr_request = Some(now);
        }
        allowed
    }

    /// 在将一帧送入解码器前检查是否应接收该帧：
    /// 若处于等待 IDR 恢复态，则仅放行 IDR 并退出等待态；非 IDR 帧直接跳过并按 250ms 节流请求 IDR。
    /// 返回 `(accept_frame, should_request_idr)`。
    pub fn gate_incoming_frame(&mut self, is_idr: bool, now: Instant) -> (bool, bool) {
        if !self.awaiting_idr {
            return (true, false);
        }
        if is_idr {
            self.awaiting_idr = false;
            self.consecutive_errors = 0;
            return (true, false);
        }
        (false, self.try_request_idr(now))
    }

    /// 记录一次 VideoToolbox 解码返回非零 `OSStatus`：
    /// - 立即进入 `awaiting_idr` 态避免后续 P 帧花屏；
    /// - 若错误码为 `kVTInvalidSessionErr (-12903)` 或连续错误达到阈值，指示立即重建解码会话并清零错误计数；
    /// - 同时按 250ms 节流窗口决定是否向上游请求 IDR。
    pub fn on_decode_error(&mut self, os_status: i32, now: Instant) -> VtDecodeRecoveryAction {
        self.awaiting_idr = true;
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);

        let should_recreate_session = os_status == VT_INVALID_SESSION_ERR
            || self.consecutive_errors >= self.recreate_threshold;
        if should_recreate_session {
            self.consecutive_errors = 0;
            self.session_recreate_count = self.session_recreate_count.saturating_add(1);
        }

        let should_request_idr = self.try_request_idr(now);
        VtDecodeRecoveryAction {
            should_recreate_session,
            should_request_idr,
        }
    }

    /// 记录一次成功解码，清零连续错误计数。
    pub fn on_decode_success(&mut self) {
        self.consecutive_errors = 0;
    }

    /// 清空恢复状态机（用于 `flush()`、切屏或断线重连后）。
    pub fn reset(&mut self) {
        self.awaiting_idr = false;
        self.consecutive_errors = 0;
        self.last_idr_request = None;
    }
}

/// VideoToolbox 单帧在途编码序号门控与超时重建状态机：
/// 为每次提交分配单调非零 `encode_seq`，1s 回调超时后立刻清零在途期望并置位重建标记，
/// 彻底防止迟到旧帧回调污染状态或误唤醒下一帧 `encode()`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VtEncodeSeqGate {
    next_seq: usize,
    in_flight_seq: Option<usize>,
    needs_session_rebuild: bool,
}

impl VtEncodeSeqGate {
    /// 创建初始编码序号门控器。
    pub const fn new() -> Self {
        Self {
            next_seq: 0,
            in_flight_seq: None,
            needs_session_rebuild: false,
        }
    }

    /// 为新提交的一帧分配单调非零 `encode_seq` 并登记为当前唯一在途期望序号。
    pub fn begin_frame(&mut self) -> usize {
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        self.in_flight_seq = Some(self.next_seq);
        self.next_seq
    }

    /// 校验输出回调携带的 `callback_seq` 是否精确匹配当前在途帧：
    /// 命中时消费该在途状态并返回 `true`；迟到旧帧或无在途帧时返回 `false` 静默丢弃。
    pub fn accept_callback(&mut self, callback_seq: usize) -> bool {
        if callback_seq == 0 || self.in_flight_seq != Some(callback_seq) {
            return false;
        }
        self.in_flight_seq = None;
        true
    }

    /// 编码等待超时时调用：作废当前在途期望序号并标记必须重建编码会话。
    pub fn on_timeout(&mut self) {
        self.in_flight_seq = None;
        self.needs_session_rebuild = true;
    }

    /// 查询会话是否因超时失效而必须在下次编码前重建。
    pub const fn needs_session_rebuild(&self) -> bool {
        self.needs_session_rebuild
    }

    /// 会话重建完成后调用：清空在途期望并复位重建标记，同时保留 `next_seq` 单调递增不回退。
    pub fn mark_session_rebuilt(&mut self) {
        self.in_flight_seq = None;
        self.needs_session_rebuild = false;
    }
}
