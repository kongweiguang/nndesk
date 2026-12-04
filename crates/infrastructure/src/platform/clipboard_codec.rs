//! 剪贴板图文编解码、`>4MiB` 大图自适应压缩与无损分块重组、以及 BLAKE3 1000ms 防回环状态机。
//!
//! 设计要点：
//! - 常规控制帧受限于 `MAX_CLIPBOARD_CONTROL_BYTES (3.8 MiB < 4 MiB)`，4K 桌面截图通过
//!   `encode_rgba_to_png_fitting_budget` 先尝试 `CompressionType::Best + FilterType::Adaptive` 无损高压缩，
//!   仍超限时渐进等比缩放，终结过去 >4MiB 大图直接报错丢剪贴板的缺陷；
//! - 同时提供无损分块协议 `ClipboardImageChunk` + `ClipboardChunkAssembler`（最高支持 `32 MiB` 原图分块传输与 BLAKE3 校验）。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    io::Cursor,
    time::{Duration, Instant},
};

use image::{
    DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits, RgbaImage,
    codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder},
    imageops::FilterType as ResizeFilter,
};
use nndesk_application::ports::system::ClipboardPayload;
use serde::{Deserialize, Serialize};

use crate::error::InfraError;

/// 单条 Plane 0 控制帧内剪贴板载荷上限（4 MiB）。
pub const MAX_CLIPBOARD_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
/// 为 `ControlMessage` 外层长度与枚举头预留余量后的单包 PNG 安全预算（约 3.85 MiB）。
pub const SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES: usize = 3_850 * 1024;
/// 分块模式下允许的最大无损剪贴板 PNG 总字节数（32 MiB）。
pub const MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// 默认单块剪贴板大图分片大小（1 MiB）。
pub const DEFAULT_CLIPBOARD_IMAGE_CHUNK_BYTES: usize = 1024 * 1024;

const MAX_CLIPBOARD_IMAGE_EDGE: u32 = 8192;
const MAX_CLIPBOARD_IMAGE_PIXELS: usize = 33_554_432;
const TEXT_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:text:v1:";
const IMAGE_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:rgba:v1:";

/// 剪贴板远端写入后的默认回环抑制保护窗口（毫秒）。
pub const CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS: u64 = 1_000;
/// 剪贴板远端写入后的默认回环抑制保护时长（1000ms）。
pub const CLIPBOARD_LOOP_SUPPRESSION_WINDOW: Duration =
    Duration::from_millis(CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS);

/// 剪贴板读取防回环状态机判定结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardReadDecision {
    SuppressRemoteEcho,
    SuppressUnchangedLocal,
    Emit,
}

/// 纯逻辑剪贴板回环抑制状态机。
#[derive(Clone, Debug)]
pub struct ClipboardLoopSuppressor {
    suppression_window: Duration,
    last_remote_written_digest: Option<blake3::Hash>,
    last_remote_write_at: Option<Instant>,
    last_observed_local_digest: Option<blake3::Hash>,
}

impl Default for ClipboardLoopSuppressor {
    fn default() -> Self {
        Self::new(CLIPBOARD_LOOP_SUPPRESSION_WINDOW)
    }
}

impl ClipboardLoopSuppressor {
    /// 以指定抑制窗口构造防回环状态机。
    pub fn new(suppression_window: Duration) -> Self {
        Self {
            suppression_window,
            last_remote_written_digest: None,
            last_remote_write_at: None,
            last_observed_local_digest: None,
        }
    }

    /// 登记一次成功的远端剪贴板写入指纹及其发生时刻。
    pub fn record_remote_write(&mut self, digest: blake3::Hash, now: Instant) {
        self.last_remote_written_digest = Some(digest);
        self.last_remote_write_at = Some(now);
        self.last_observed_local_digest = Some(digest);
    }

    /// 判断给定时刻 `now` 是否仍处于最近一次远端写入后的保护窗口内。
    pub fn is_within_suppression_window(&self, now: Instant) -> bool {
        self.last_remote_write_at.is_some_and(|written_at| {
            now.saturating_duration_since(written_at) < self.suppression_window
        })
    }

    /// 返回当前生效的远端写入抑制指纹。
    pub fn last_suppressed_digest(&self) -> Option<blake3::Hash> {
        self.last_remote_written_digest
    }

    /// 处理空剪贴板读取（1000ms 保护期内保留抑制指纹抗瞬时空读抖动）。
    pub fn on_empty_read(&mut self, now: Instant) {
        if self.is_within_suppression_window(now) {
            return;
        }
        self.last_remote_written_digest = None;
        self.last_remote_write_at = None;
        self.last_observed_local_digest = None;
    }

    /// 评估一次读取到的规范指纹应被抑制还是放行。
    pub fn evaluate_read(
        &mut self,
        digest: blake3::Hash,
        deduplicate_local: bool,
        now: Instant,
    ) -> ClipboardReadDecision {
        if self.last_remote_written_digest == Some(digest) {
            return ClipboardReadDecision::SuppressRemoteEcho;
        }
        self.last_remote_written_digest = None;
        self.last_remote_write_at = None;
        if deduplicate_local && self.last_observed_local_digest == Some(digest) {
            return ClipboardReadDecision::SuppressUnchangedLocal;
        }
        self.last_observed_local_digest = Some(digest);
        let _ = now;
        ClipboardReadDecision::Emit
    }
}

/// 将任意平台的文本换行符统一规范为 Unix `LF` (`\n`)。
pub fn normalize_clipboard_line_endings(text: &str) -> String {
    if !text.as_bytes().contains(&b'\r') {
        return text.to_owned();
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(ch);
        }
    }
    normalized
}

/// 对剪贴板载荷执行跨平台规范化。
pub fn normalize_clipboard_payload(payload: ClipboardPayload) -> ClipboardPayload {
    match payload {
        ClipboardPayload::Text(text) => {
            ClipboardPayload::Text(normalize_clipboard_line_endings(&text))
        }
        ClipboardPayload::ImagePng(png) => ClipboardPayload::ImagePng(png),
    }
}

/// 计算剪贴板载荷的规范 `blake3` 内容摘要。
pub fn canonical_clipboard_digest(payload: &ClipboardPayload) -> Result<blake3::Hash, InfraError> {
    let mut hasher = blake3::Hasher::new();
    match payload {
        ClipboardPayload::Text(text) => {
            if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                return Err(InfraError::Clipboard {
                    reason: "剪贴板文本超过最大允许长度".to_owned(),
                });
            }
            let normalized = normalize_clipboard_line_endings(text);
            hasher.update(TEXT_DIGEST_DOMAIN);
            hasher.update(normalized.as_bytes());
        }
        ClipboardPayload::ImagePng(png) => {
            let (width, height, rgba) = decode_png_to_rgba(png)?;
            hasher.update(IMAGE_DIGEST_DOMAIN);
            hasher.update(&width.to_le_bytes());
            hasher.update(&height.to_le_bytes());
            hasher.update(&rgba);
        }
    }
    Ok(hasher.finalize())
}

/// 将 RGBA8 像素缓冲区编码为标准 PNG 字节流。
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, InfraError> {
    encode_rgba_with_compression(
        width,
        height,
        rgba,
        CompressionType::Default,
        PngFilterType::Adaptive,
    )
}

/// 将可能超过 4 MiB 的高分辨率（如 4K）RGBA8 图像编码并自适应压缩至目标字节预算 `max_bytes` 以内：
/// 1. 先执行标准无损 PNG 编码；
/// 2. 若超限，改用 `CompressionType::Best + PngFilterType::Adaptive` 极限无损压缩；
/// 3. 若高噪点照片仍超限，按 `0.85` 步长渐进等比高质量缩放（最多 5 轮），确保远端剪贴板稳定可用。
pub fn encode_rgba_to_png_fitting_budget(
    width: u32,
    height: u32,
    rgba: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, InfraError> {
    let budget = max_bytes.max(16 * 1024);
    let fast_png = encode_rgba_to_png(width, height, rgba)?;
    if fast_png.len() <= budget {
        return Ok(fast_png);
    }

    let best_lossless = encode_rgba_with_compression(
        width,
        height,
        rgba,
        CompressionType::Best,
        PngFilterType::Adaptive,
    )?;
    if best_lossless.len() <= budget {
        return Ok(best_lossless);
    }

    let base_img =
        RgbaImage::from_raw(width, height, rgba.to_vec()).ok_or_else(|| InfraError::Clipboard {
            reason: "构造 RGBA 图像矩阵失败".to_owned(),
        })?;
    let mut dyn_img = DynamicImage::ImageRgba8(base_img);
    let mut cur_w = width;
    let mut cur_h = height;

    for _ in 0..6 {
        cur_w = ((u64::from(cur_w) * 82) / 100).max(64) as u32;
        cur_h = ((u64::from(cur_h) * 82) / 100).max(64) as u32;
        dyn_img = dyn_img.resize_exact(cur_w, cur_h, ResizeFilter::Triangle);
        let scaled_rgba = dyn_img.to_rgba8();
        let candidate = encode_rgba_with_compression(
            scaled_rgba.width(),
            scaled_rgba.height(),
            scaled_rgba.as_raw(),
            CompressionType::Best,
            PngFilterType::Adaptive,
        )?;
        if candidate.len() <= budget {
            return Ok(candidate);
        }
    }

    Err(InfraError::Clipboard {
        reason: format!("剪贴板超大图经过多级压缩仍超出单包上限 {budget} 字节"),
    })
}

fn encode_rgba_with_compression(
    width: u32,
    height: u32,
    rgba: &[u8],
    compression: CompressionType,
    filter: PngFilterType,
) -> Result<Vec<u8>, InfraError> {
    validate_image_dimensions(width, height)?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| InfraError::Clipboard {
            reason: "剪贴板图像尺寸计算溢出".to_owned(),
        })?;
    if rgba.len() != expected {
        return Err(InfraError::Clipboard {
            reason: format!(
                "RGBA 缓冲区长度不匹配：期望 {expected} 字节，实际 {} 字节",
                rgba.len()
            ),
        });
    }

    let mut out = Cursor::new(Vec::new());
    let encoder = PngEncoder::new_with_quality(&mut out, compression, filter);
    encoder
        .write_image(rgba, width, height, ExtendedColorType::Rgba8)
        .map_err(|err| InfraError::Clipboard {
            reason: format!("编码剪贴板 PNG 图像失败：{err}"),
        })?;
    Ok(out.into_inner())
}

/// 将 PNG 字节流解码为 `(width, height, rgba8)`，解码前注入 `Limits` 防御解压炸弹。
pub fn decode_png_to_rgba(png: &[u8]) -> Result<(u32, u32, Vec<u8>), InfraError> {
    if png.is_empty() || png.len() > MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES {
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板 PNG 长度非法（{} 字节，允许 1..={MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES}）",
                png.len()
            ),
        });
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_CLIPBOARD_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_CLIPBOARD_IMAGE_EDGE);
    limits.max_alloc = Some((MAX_CLIPBOARD_IMAGE_PIXELS as u64) * 4);

    let mut header_reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    header_reader.limits(limits.clone());
    let (width, height) = header_reader
        .into_dimensions()
        .map_err(|err| InfraError::Clipboard {
            reason: format!("读取剪贴板 PNG 头部尺寸失败：{err}"),
        })?;
    validate_image_dimensions(width, height)?;

    let mut decoder = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    decoder.limits(limits);
    let decoded = decoder.decode().map_err(|err| InfraError::Clipboard {
        reason: format!("解码剪贴板 PNG 图像失败：{err}"),
    })?;
    let actual_w = decoded.width();
    let actual_h = decoded.height();
    validate_image_dimensions(actual_w, actual_h)?;
    Ok((actual_w, actual_h, decoded.into_rgba8().into_raw()))
}

fn validate_image_dimensions(width: u32, height: u32) -> Result<(), InfraError> {
    if width == 0 || height == 0 {
        return Err(InfraError::Clipboard {
            reason: "剪贴板图像宽高不能为 0".to_owned(),
        });
    }
    if width > MAX_CLIPBOARD_IMAGE_EDGE || height > MAX_CLIPBOARD_IMAGE_EDGE {
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板图像尺寸 {width}x{height} 超过单边上限 {MAX_CLIPBOARD_IMAGE_EDGE}"
            ),
        });
    }
    let total_pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| InfraError::Clipboard {
            reason: "剪贴板图像像素总数溢出".to_owned(),
        })?;
    if total_pixels > MAX_CLIPBOARD_IMAGE_PIXELS {
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板图像总像素数 {total_pixels} 超过安全上限 {MAX_CLIPBOARD_IMAGE_PIXELS}"
            ),
        });
    }
    Ok(())
}

/// `>4MiB` 无损大图剪贴板分片包描述。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClipboardImageChunk {
    pub transfer_id: u64,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub total_bytes: u32,
    pub expected_blake3: [u8; 32],
    pub data: Vec<u8>,
}

/// 将任意 `<= 32 MiB` 的大图 PNG 字节流切分为固定上限分片列表，附带全量 BLAKE3 完整性摘要。
pub fn split_clipboard_image_chunks(
    transfer_id: u64,
    png_bytes: &[u8],
    chunk_size: usize,
) -> Result<Vec<ClipboardImageChunk>, InfraError> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES {
        return Err(InfraError::Clipboard {
            reason: format!(
                "待分块剪贴板图像长度非法（{} 字节，上限 {MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES}）",
                png_bytes.len()
            ),
        });
    }
    let step = chunk_size.clamp(4096, SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES);
    let expected_blake3 = *blake3::hash(png_bytes).as_bytes();
    let total_bytes = png_bytes.len() as u32;
    let raw_slices: Vec<&[u8]> = png_bytes.chunks(step).collect();
    let total_chunks = raw_slices.len() as u32;

    Ok(raw_slices
        .into_iter()
        .enumerate()
        .map(|(idx, slice)| ClipboardImageChunk {
            transfer_id,
            chunk_index: idx as u32,
            total_chunks,
            total_bytes,
            expected_blake3,
            data: slice.to_vec(),
        })
        .collect())
}

/// 接收端剪贴板大图分块重组器：支持乱序到达去重、总字节边界门禁与全量 BLAKE3 校验。
#[derive(Default)]
pub struct ClipboardChunkAssembler {
    active_transfer_id: Option<u64>,
    total_chunks: u32,
    total_bytes: u32,
    expected_blake3: [u8; 32],
    parts: BTreeMap<u32, Vec<u8>>,
    accumulated_bytes: usize,
}

impl ClipboardChunkAssembler {
    /// 构造空的分块重组器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 推入一块分片；尚未收齐时返回 `Ok(None)`，全部收齐并通过 BLAKE3 校验后返回完整 PNG 字节流。
    pub fn push_chunk(
        &mut self,
        chunk: ClipboardImageChunk,
    ) -> Result<Option<Vec<u8>>, InfraError> {
        if chunk.total_chunks == 0
            || chunk.chunk_index >= chunk.total_chunks
            || chunk.total_bytes == 0
            || (chunk.total_bytes as usize) > MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES
        {
            return Err(InfraError::Clipboard {
                reason: "剪贴板图像分片头部元数据越界".to_owned(),
            });
        }

        if self.active_transfer_id != Some(chunk.transfer_id) {
            self.active_transfer_id = Some(chunk.transfer_id);
            self.total_chunks = chunk.total_chunks;
            self.total_bytes = chunk.total_bytes;
            self.expected_blake3 = chunk.expected_blake3;
            self.parts.clear();
            self.accumulated_bytes = 0;
        } else if self.total_chunks != chunk.total_chunks
            || self.total_bytes != chunk.total_bytes
            || self.expected_blake3 != chunk.expected_blake3
        {
            return Err(InfraError::Clipboard {
                reason: "同一 transfer_id 的剪贴板分片元数据前后不一致".to_owned(),
            });
        }

        if let std::collections::btree_map::Entry::Vacant(slot) =
            self.parts.entry(chunk.chunk_index)
        {
            let next_total = self.accumulated_bytes.saturating_add(chunk.data.len());
            if next_total > chunk.total_bytes as usize {
                self.parts.clear();
                self.active_transfer_id = None;
                return Err(InfraError::Clipboard {
                    reason: "剪贴板图像分片累计字节超出声明总长度".to_owned(),
                });
            }
            self.accumulated_bytes = next_total;
            slot.insert(chunk.data);
        }

        if self.parts.len() < self.total_chunks as usize {
            return Ok(None);
        }

        let mut assembled = Vec::with_capacity(self.total_bytes as usize);
        for part in self.parts.values() {
            assembled.extend_from_slice(part);
        }
        self.parts.clear();
        self.active_transfer_id = None;
        self.accumulated_bytes = 0;

        if assembled.len() != self.total_bytes as usize {
            return Err(InfraError::Clipboard {
                reason: "重组后的剪贴板图像字节数与声明总长度不一致".to_owned(),
            });
        }
        if blake3::hash(&assembled).as_bytes() != &self.expected_blake3 {
            return Err(InfraError::Clipboard {
                reason: "重组后的剪贴板图像 BLAKE3 完整性校验失败".to_owned(),
            });
        }
        Ok(Some(assembled))
    }
}
