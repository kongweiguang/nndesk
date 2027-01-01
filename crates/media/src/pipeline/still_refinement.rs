//! 静止 400ms 无损 RGB24 Fast PNG 静态补帧（Wave B `FEAT_STILL_REFINEMENT`）状态机与安全编解码。
//!
//! 设计原因与约束：
//! - 仅在双端同时协商 `FEAT_STILL_REFINEMENT`、未处于真 `Yuv444` / `Bit10Hdr`、
//!   直连 P2P 且 `RTT <= 100ms`、丢包 `< 1%`、无发送背压且目标码率 `>= 2 Mbps` 时激活；
//! - 每次动转静锁存仅触发 1 次（静置满 `400ms`），VRAM 管线额外叠加 `1.2s` 最小冷却防止抖动；
//! - 载荷格式为 `[0x01][Fast PNG RGB24]`，单帧硬上限 `1.5 MiB`（写入途中即早停）；
//! - 解码端设置严格像素尺寸与分配内存上限，彻底防御恶意 PNG 解压炸弹。
//!
//! @author kongweiguang

use std::{
    io::{self, Cursor, Write},
    sync::Arc,
    time::{Duration, Instant},
};

use image::{
    ColorType, ImageDecoder, ImageEncoder, Limits,
    codecs::png::{CompressionType, FilterType, PngDecoder, PngEncoder},
};
use nndesk_application::{AppError, ports::media::CapturedFrame};
use nndesk_domain::{ChromaSubsampling, ColorDepth};
use nndesk_protocol::{LOSSLESS_STILL_SUBFORMAT_RGB24_PNG, MAX_LOSSLESS_STILL_BYTES};

/// 动转静后触发无损 RGB24 Fast PNG 补帧的最小连续静止时长。
pub const STILL_REFINEMENT_IDLE_DELAY: Duration = Duration::from_millis(400);
/// VRAM 管线两次按需读回/抓屏补帧之间的最小冷却间隔。
pub const STILL_REFINEMENT_VRAM_COOLDOWN: Duration = Duration::from_millis(1_200);
/// 允许补帧的最大链路 RTT（毫秒）。
pub const STILL_REFINEMENT_MAX_RTT_MS: u32 = 100;
/// 允许补帧的丢包率排斥阈值（`>= 1%` 时旁路）。
pub const STILL_REFINEMENT_MAX_LOSS_PCT: f32 = 1.0;
/// 允许补帧的最低当前目标码率（kbps，`>= 2 Mbps`）。
pub const STILL_REFINEMENT_MIN_BITRATE_KBPS: u32 = 2_000;
/// 无损静帧载荷硬上限（含首字节子格式标签，1.5 MiB）。
pub const STILL_REFINEMENT_MAX_BYTES: usize = MAX_LOSSLESS_STILL_BYTES;
/// 解码与编码允许的单边最大像素尺寸（防解压炸弹与超大缓冲分配）。
pub const STILL_REFINEMENT_MAX_DIMENSION: u32 = 8_192;
/// 解码端允许的最大 RGBA/BGRA 展开字节数（128 MiB）。
pub const STILL_REFINEMENT_MAX_DECODED_BYTES: u64 = 128 * 1024 * 1024;

/// 供被控端静止补帧旁路门控读取的实时链路健康快照。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StillRefinementLinkHealth {
    pub is_direct_p2p: bool,
    pub rtt_ms: u32,
    pub packet_loss_pct: f32,
    pub backpressured: bool,
    pub target_bitrate_kbps: u32,
}

impl StillRefinementLinkHealth {
    /// 判定当前链路是否满足 Wave B 一期无损补帧发送门槛。
    pub fn allows_refinement(&self) -> bool {
        self.is_direct_p2p
            && self.rtt_ms <= STILL_REFINEMENT_MAX_RTT_MS
            && self.packet_loss_pct.is_finite()
            && self.packet_loss_pct >= 0.0
            && self.packet_loss_pct < STILL_REFINEMENT_MAX_LOSS_PCT
            && !self.backpressured
            && self.target_bitrate_kbps >= STILL_REFINEMENT_MIN_BITRATE_KBPS
    }
}

/// 跨层无耦合的静止补帧链路健康探测回调。
#[derive(Clone)]
pub struct StillRefinementLinkProbe(Arc<dyn Fn() -> StillRefinementLinkHealth + Send + Sync>);

impl std::fmt::Debug for StillRefinementLinkProbe {
    /// 输出链路健康探测器的简短调试占位符。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StillRefinementLinkProbe(..)")
    }
}

impl StillRefinementLinkProbe {
    /// 由线程安全探测闭包构造链路健康探针。
    pub fn new(probe: impl Fn() -> StillRefinementLinkHealth + Send + Sync + 'static) -> Self {
        Self(Arc::new(probe))
    }

    /// 采样当前时刻的链路健康状态。
    pub fn sample(&self) -> StillRefinementLinkHealth {
        (self.0)()
    }
}

/// 判定当前配置与实时链路是否必须旁路无损静帧补帧。
pub fn should_bypass_still_refinement(
    enabled: bool,
    chroma: ChromaSubsampling,
    color_depth: ColorDepth,
    link_probe: Option<&StillRefinementLinkProbe>,
) -> bool {
    if !enabled {
        return true;
    }
    if chroma == ChromaSubsampling::Yuv444 || color_depth == ColorDepth::Bit10 {
        return true;
    }
    match link_probe {
        Some(probe) => !probe.sample().allows_refinement(),
        None => true,
    }
}

/// 每次动转静仅触发 1 次的 400ms 静止补帧锁存与冷却状态机。
#[derive(Clone, Debug)]
pub struct StillRefinementTracker {
    last_motion_at: Instant,
    fired_for_current_still: bool,
    last_fired_at: Option<Instant>,
    min_cooldown: Duration,
}

impl StillRefinementTracker {
    /// 创建指定最小冷却间隔的锁存器（CPU 传 `Duration::ZERO`，VRAM 传 `1.2s`）。
    pub fn new(min_cooldown: Duration, now: Instant) -> Self {
        Self {
            last_motion_at: now,
            fired_for_current_still: true,
            last_fired_at: None,
            min_cooldown,
        }
    }

    /// 收到新的真实运动帧（或初始快照）时复位静止计时并重新武装单次触发锁存。
    pub fn on_motion_frame(&mut self, now: Instant) {
        self.last_motion_at = now;
        self.fired_for_current_still = false;
    }

    /// 在切屏、失活或缓存清空时解除待触发锁存，等待下一帧真实画面重新武装。
    pub fn on_reset(&mut self, now: Instant) {
        self.last_motion_at = now;
        self.fired_for_current_still = true;
    }

    /// 判断当前静止拍是否已满足 `400ms` 静置与冷却门槛且尚未触发过。
    pub fn should_fire(&self, now: Instant) -> bool {
        if self.fired_for_current_still {
            return false;
        }
        if now.saturating_duration_since(self.last_motion_at) < STILL_REFINEMENT_IDLE_DELAY {
            return false;
        }
        self.last_fired_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= self.min_cooldown)
    }

    /// 标记本次动转静已尝试过补帧（即使因体积超限跳过也不重复在静止期耗 CPU）。
    pub fn mark_fired(&mut self, now: Instant) {
        self.fired_for_current_still = true;
        self.last_fired_at = Some(now);
    }
}

/// 带硬字节上限的写入器：一旦超过 `max_bytes` 立即返回 `WriteZero` 早停压缩，避免高噪壁纸白耗内存。
struct BoundedVecWriter {
    buf: Vec<u8>,
    max_bytes: usize,
}

impl Write for BoundedVecWriter {
    /// 写入切片前检查剩余上限，超限即早停返回错误。
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let next_len = self.buf.len().saturating_add(data.len());
        if next_len > self.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "lossless still exceeded size cap",
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    /// 内存缓冲无需额外刷盘操作。
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 将 `Bgra8` / `Nv12` / `I420` 采集帧编码为 `[0x01][Fast PNG RGB24]` 载荷；超限或异常返回 `None`。
pub fn encode_frame_to_lossless_still_png(frame: &CapturedFrame) -> Option<Vec<u8>> {
    let width = frame.width;
    let height = frame.height;
    if width == 0
        || height == 0
        || width > STILL_REFINEMENT_MAX_DIMENSION
        || height > STILL_REFINEMENT_MAX_DIMENSION
    {
        return None;
    }
    let rgb = crate::pipeline::still_refinement_platform::convert_frame_to_rgb24(frame)?;
    let mut writer = BoundedVecWriter {
        buf: Vec::with_capacity((64 * 1024).min(STILL_REFINEMENT_MAX_BYTES)),
        max_bytes: STILL_REFINEMENT_MAX_BYTES,
    };
    writer.buf.push(LOSSLESS_STILL_SUBFORMAT_RGB24_PNG);
    let encoder = PngEncoder::new_with_quality(&mut writer, CompressionType::Fast, FilterType::Sub);
    encoder
        .write_image(&rgb, width, height, ColorType::Rgb8.into())
        .ok()?;
    (writer.buf.len() <= STILL_REFINEMENT_MAX_BYTES).then_some(writer.buf)
}

/// 将 `[0x01][RGB24 Fast PNG]` 载荷安全解码为紧凑 `Bgra8` 像素缓冲（含尺寸与内存上限防解压炸弹）。
pub fn decode_lossless_still_to_bgra(payload: &[u8]) -> Result<(u32, u32, Vec<u8>), AppError> {
    if payload.len() < 2 {
        return Err(AppError::Media("无损静帧载荷长度不足".to_owned()));
    }
    if payload.len() > STILL_REFINEMENT_MAX_BYTES {
        return Err(AppError::Media("无损静帧载荷超过 1.5 MiB 上限".to_owned()));
    }
    if payload[0] != LOSSLESS_STILL_SUBFORMAT_RGB24_PNG {
        return Err(AppError::Media(format!(
            "不支持的无损静帧子格式标签：0x{:02x}",
            payload[0]
        )));
    }
    let mut decoder = PngDecoder::new(Cursor::new(&payload[1..]))
        .map_err(|err| AppError::Media(format!("解析无损静帧 PNG 头失败：{err}")))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(STILL_REFINEMENT_MAX_DIMENSION);
    limits.max_image_height = Some(STILL_REFINEMENT_MAX_DIMENSION);
    limits.max_alloc = Some(STILL_REFINEMENT_MAX_DECODED_BYTES);
    decoder
        .set_limits(limits)
        .map_err(|err| AppError::Media(format!("设置 PNG 解码内存上限失败：{err}")))?;

    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || width > STILL_REFINEMENT_MAX_DIMENSION
        || height > STILL_REFINEMENT_MAX_DIMENSION
    {
        return Err(AppError::Media(format!(
            "无损静帧 PNG 尺寸越界：{width}x{height}"
        )));
    }
    let bgra_len = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| AppError::Media("无损静帧 PNG 像素面积溢出".to_owned()))?;
    if bgra_len > STILL_REFINEMENT_MAX_DECODED_BYTES {
        return Err(AppError::Media(
            "无损静帧 PNG 解码内存超出安全上限".to_owned(),
        ));
    }
    if decoder.color_type() != ColorType::Rgb8 {
        return Err(AppError::Media(format!(
            "无损静帧 PNG 颜色类型非法：{:?}",
            decoder.color_type()
        )));
    }
    let total_rgb = decoder.total_bytes();
    let expected_rgb = u64::from(width) * u64::from(height) * 3;
    if total_rgb != expected_rgb || total_rgb > STILL_REFINEMENT_MAX_DECODED_BYTES {
        return Err(AppError::Media(
            "无损静帧 PNG 展开字节数与尺寸不符".to_owned(),
        ));
    }
    let mut rgb = vec![0u8; total_rgb as usize];
    decoder
        .read_image(&mut rgb)
        .map_err(|err| AppError::Media(format!("解码无损静帧 PNG 像素失败：{err}")))?;

    let mut bgra = vec![0u8; bgra_len as usize];
    for (src, dst) in rgb
        .as_chunks::<3>()
        .0
        .iter()
        .zip(bgra.as_chunks_mut::<4>().0)
    {
        *dst = [src[2], src[1], src[0], 255];
    }
    Ok((width, height, bgra))
}
